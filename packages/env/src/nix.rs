use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, OnceLock};

use async_trait::async_trait;

use crate::dev_env::{
    extract_bash_bin, merge_dev_envs, render_dev_env_script, validate_dev_env_json_store_paths,
    DevEnvJson,
};
use crate::process::{run_process_group, ExecError, ExecOutput, OutputChunkCallback};
use crate::project_shell::{
    canonicalize_lossy, default_agent_dir, detect_project_root, ensure_project_flake_file,
    fingerprint_128_hex, project_cache_dir, project_flake_path, DEFAULT_FLAKE_NIX,
};
use crate::sandbox::{resolve_sandbox, SandboxMode, SandboxSpec};
use crate::{EnvInfo, Environment};

const MAX_DEV_ENV_BYTES: usize = 16 * 1024 * 1024;
const DEFAULT_MAX_OUTPUT_BYTES: usize = 256 * 1024;
const DEFAULT_ENV_BUILD_TIMEOUT_SECS: u64 = 300;
const NO_DEVSHELL_SENTINEL: &str = "__MNA_NO_DEVSHELL__";

const WRAPPER_SCRIPT: &str = r#"__mna_dev_env="$1"
__mna_cmd="$2"
__mna_hook_log="$3"
__mna_shell="$4"
__mna_pure="$5"
__mna_cleanup() {
  [ -n "${NIX_BUILD_TOP:-}" ] && rm -rf -- "$NIX_BUILD_TOP" 2>/dev/null || true
}
trap __mna_cleanup EXIT
set +e
. "$__mna_dev_env" >"$__mna_hook_log" 2>&1
__mna_src_rc=$?
if [ "$__mna_src_rc" -ne 0 ]; then
  cat "$__mna_hook_log" >&2
  exit "$__mna_src_rc"
fi
if [ "$__mna_pure" = "1" ]; then
  export IN_NIX_SHELL=pure
fi
"$__mna_shell" -c "$__mna_cmd"
__mna_cmd_rc=$?
exit "$__mna_cmd_rc"
"#;

pub fn default_keep_env() -> Vec<String> {
    [
        "HOME",
        "USER",
        "TERM",
        "LANG",
        "LC_ALL",
        "TMPDIR",
        "SSL_CERT_FILE",
        "NIX_SSL_CERT_FILE",
    ]
    .into_iter()
    .map(ToString::to_string)
    .collect()
}

pub fn default_scrub_patterns() -> Vec<String> {
    ["*_API_KEY", "*_SECRET*", "*_TOKEN", "AWS_SECRET_ACCESS_KEY"]
        .into_iter()
        .map(ToString::to_string)
        .collect()
}

#[derive(Debug, Clone)]
pub struct NixEnvironmentConfig {
    pub cwd: String,
    pub agent_dir: Option<PathBuf>,
    pub agent_flake_file: Option<PathBuf>,
    pub flake: Option<String>,
    pub devshell: Option<String>,
    pub disable_flake: bool,
    pub nixpkgs_flake: String,
    pub pure: bool,
    pub sandbox: SandboxMode,
    pub sandbox_allow_network: bool,
    pub keep_env: Vec<String>,
    pub scrub_env_patterns: Vec<String>,
    pub shell_binary: String,
    pub nix_bin: String,
    pub extra_nix_flags: Vec<String>,
    pub quiet: bool,
    pub timeout: u64,
    pub env_build_timeout: u64,
    pub max_output_bytes: usize,
}

impl Default for NixEnvironmentConfig {
    fn default() -> Self {
        Self {
            cwd: String::new(),
            agent_dir: None,
            agent_flake_file: None,
            flake: None,
            devshell: None,
            disable_flake: false,
            nixpkgs_flake: "nixpkgs".to_string(),
            pure: false,
            sandbox: SandboxMode::None,
            sandbox_allow_network: true,
            keep_env: default_keep_env(),
            scrub_env_patterns: default_scrub_patterns(),
            shell_binary: "bash".to_string(),
            nix_bin: "nix".to_string(),
            extra_nix_flags: Vec::new(),
            quiet: true,
            timeout: 60,
            env_build_timeout: DEFAULT_ENV_BUILD_TIMEOUT_SECS,
            max_output_bytes: DEFAULT_MAX_OUTPUT_BYTES,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedNixShell {
    pub exec_cwd: PathBuf,
    pub project_root: PathBuf,
    pub is_git_project: bool,
    pub agent_flake_nix: PathBuf,
    pub agent_flake_uri: String,
    pub project_flake_uri: Option<String>,
    pub devshell_attr: Option<String>,
}

#[derive(Debug, Clone)]
pub struct PreparedCommand {
    pub argv: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub expr: String,
}

#[derive(Debug, Clone)]
pub struct MaterializedShell {
    pub fingerprint: String,
    pub dev_env_script: PathBuf,
    pub bash_bin: PathBuf,
    pub resolved: ResolvedNixShell,
    pub merge_expr: String,
}

#[derive(Debug, Default)]
struct EnvCacheState {
    project_cache: Option<(String, Option<DevEnvJson>)>,
    agent_cache: Option<(String, DevEnvJson)>,
    lkg: Option<MaterializedShell>,
    bootstrap_lkg: Option<MaterializedShell>,
    last_failed_fingerprint: Option<String>,
    last_failed_error: Option<String>,
    materialize_count: usize,
    project_materialize_count: usize,
    agent_materialize_count: usize,
}

/// Simple wildcard matcher supporting `*` and `?`.
pub fn glob_match(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0, 0);
    let mut star_idx: Option<usize> = None;
    let mut match_idx = 0;

    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star_idx = Some(pi);
            match_idx = ti;
            pi += 1;
        } else if let Some(si) = star_idx {
            pi = si + 1;
            match_idx += 1;
            ti = match_idx;
        } else {
            return false;
        }
    }

    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

/// Percent-encode a filesystem path for safe use in `path:` and `git+file://` URIs.
pub fn percent_encode_uri_path(path: &Path) -> String {
    let raw = path.to_string_lossy();
    let mut out = String::with_capacity(raw.len());
    for byte in raw.bytes() {
        let safe = byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~' | b'/');
        if safe {
            out.push(byte as char);
        } else {
            use std::fmt::Write;
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}

pub fn platform_info() -> (String, String, String) {
    let mut uname = std::mem::MaybeUninit::<libc::utsname>::zeroed();
    let rc = unsafe { libc::uname(uname.as_mut_ptr()) };
    if rc != 0 {
        return (
            std::env::consts::OS.to_string(),
            "unknown".to_string(),
            std::env::consts::ARCH.to_string(),
        );
    }
    let uname = unsafe { uname.assume_init() };
    let to_string = |buf: &[libc::c_char]| -> String {
        unsafe { std::ffi::CStr::from_ptr(buf.as_ptr()) }
            .to_string_lossy()
            .into_owned()
    };
    (
        to_string(&uname.sysname),
        to_string(&uname.release),
        to_string(&uname.machine),
    )
}

/// Format a Rust string as a safe Nix double-quoted string literal.
pub fn nix_string_literal(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    let mut chars = s.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '$' if chars.peek() == Some(&'{') => {
                out.push_str("\\${");
                chars.next();
            }
            other => out.push(other),
        }
    }
    out.push('"');
    out
}

/// Build a Nix expression that selects a single flake's devShell without pulling in
/// an extra `nixpkgs` evaluation.
pub fn build_flake_shell_expr(
    flake_uri: &str,
    devshell_attr: Option<&str>,
    missing_sentinel: Option<&str>,
) -> String {
    let uri_lit = nix_string_literal(flake_uri);
    let attr_expr = match devshell_attr.filter(|a| !a.is_empty()) {
        Some(attr) => nix_string_literal(attr),
        None => "null".to_string(),
    };
    let missing_lit = nix_string_literal(
        missing_sentinel.unwrap_or("Flake does not define devShells.${system}.default"),
    );

    format!(
        r#"let
  system = builtins.currentSystem;
  fl = builtins.getFlake {uri_lit};
  ds = fl.devShells.${{system}} or {{}};
  attr = {attr_expr};
  shell =
    if attr != null && builtins.hasAttr attr ds then ds.${{attr}}
    else if builtins.hasAttr "default" ds then ds.default
    else if fl ? devShell && builtins.hasAttr system fl.devShell then fl.devShell.${{system}}
    else null;
in
  if shell == null then throw {missing_lit} else shell"#
    )
}

fn describe_merge_strategy(resolved: &ResolvedNixShell) -> String {
    let agent_expr = build_flake_shell_expr(&resolved.agent_flake_uri, None, None);
    match resolved.project_flake_uri.as_deref() {
        Some(proj_uri) => {
            let proj_expr = build_flake_shell_expr(
                proj_uri,
                resolved.devshell_attr.as_deref(),
                Some(NO_DEVSHELL_SENTINEL),
            );
            format!(
                "# Merge strategy: nix print-dev-env --json (per-flake cached)\n\
                 # Project flake:\n{proj_expr}\n\n\
                 # Agent flake:\n{agent_expr}"
            )
        }
        None => format!(
            "# Merge strategy: nix print-dev-env --json (standalone agent flake)\n{agent_expr}"
        ),
    }
}

fn atomic_write_file(dest: &Path, content: &[u8]) -> std::io::Result<()> {
    let parent = dest.parent().unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)?;
    let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
    use std::io::Write;
    tmp.write_all(content)?;
    tmp.flush()?;
    tmp.persist(dest).map_err(|e| e.error)?;
    Ok(())
}

fn read_file_capped(path: &Path, max_bytes: usize) -> String {
    let Ok(bytes) = std::fs::read(path) else {
        return String::new();
    };
    if max_bytes == 0 || bytes.len() <= max_bytes {
        String::from_utf8_lossy(&bytes).into_owned()
    } else {
        let mut buf = crate::process::BoundedByteBuffer::new(max_bytes);
        buf.push(&bytes);
        buf.finish().0
    }
}

#[derive(Debug, Clone)]
pub struct NixEnvironment {
    pub config: NixEnvironmentConfig,
    cache: Arc<tokio::sync::Mutex<EnvCacheState>>,
    cached_info: Arc<OnceLock<EnvInfo>>,
}

impl NixEnvironment {
    pub fn new(config: NixEnvironmentConfig) -> Self {
        Self {
            config,
            cache: Arc::new(tokio::sync::Mutex::new(EnvCacheState::default())),
            cached_info: Arc::new(OnceLock::new()),
        }
    }

    pub async fn materialize_count(&self) -> usize {
        self.cache.lock().await.materialize_count
    }

    pub async fn project_materialize_count(&self) -> usize {
        self.cache.lock().await.project_materialize_count
    }

    pub async fn agent_materialize_count(&self) -> usize {
        self.cache.lock().await.agent_materialize_count
    }

    pub fn resolve_cwd(&self, cwd: Option<&str>) -> PathBuf {
        let base = cwd
            .filter(|s| !s.is_empty())
            .or_else(|| (!self.config.cwd.is_empty()).then_some(self.config.cwd.as_str()));
        match base {
            Some(dir) => canonicalize_lossy(Path::new(dir)),
            None => std::env::current_dir()
                .map(|p| canonicalize_lossy(&p))
                .unwrap_or_else(|_| PathBuf::from(".")),
        }
    }

    fn is_git_tracked(dir: &Path, filename: &str) -> bool {
        Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["ls-files", "--error-unmatch", filename])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    }

    fn resolve_local_flake_uri(dir: &Path) -> String {
        let resolved = canonicalize_lossy(dir);
        let encoded = percent_encode_uri_path(&resolved);
        if Self::is_git_tracked(&resolved, "flake.nix") {
            format!("git+file://{encoded}")
        } else {
            format!("path:{encoded}")
        }
    }

    fn resolve_project_flake_target(
        &self,
        exec_cwd: &Path,
        project_root: &Path,
    ) -> (Option<String>, Option<String>) {
        if self.config.disable_flake {
            return (None, None);
        }

        if let Some(raw) = self.config.flake.as_deref().filter(|s| !s.is_empty()) {
            let (base, attr) = match raw.split_once('#') {
                Some((b, a)) => (b, Some(a.to_string())),
                None => (raw, self.config.devshell.clone()),
            };
            let uri = if base.contains(':') || base == self.config.nixpkgs_flake {
                base.to_string()
            } else {
                let candidate = Path::new(base);
                let joined = if candidate.is_absolute() {
                    candidate.to_path_buf()
                } else {
                    exec_cwd.join(candidate)
                };
                Self::resolve_local_flake_uri(&joined)
            };
            return (Some(uri), attr);
        }

        if project_root.join("flake.nix").is_file() {
            let uri = Self::resolve_local_flake_uri(project_root);
            return (Some(uri), self.config.devshell.clone());
        }

        (None, None)
    }

    fn flake_dir_uri(flake_nix: &Path) -> String {
        let dir = flake_nix.parent().unwrap_or_else(|| Path::new("."));
        let resolved = canonicalize_lossy(dir);
        format!("path:{}", percent_encode_uri_path(&resolved))
    }

    /// Resolve paths without writing to disk.
    pub fn resolve_shell(&self, cwd: Option<&str>) -> ResolvedNixShell {
        let exec_cwd = self.resolve_cwd(cwd);
        let (project_root, is_git_project) = detect_project_root(&exec_cwd);
        let agent_flake_nix = match &self.config.agent_flake_file {
            Some(path) => {
                let full = if path.is_absolute() {
                    path.clone()
                } else {
                    exec_cwd.join(path)
                };
                if full.is_dir() {
                    full.join("flake.nix")
                } else {
                    full
                }
            }
            None => {
                let agent_dir = self
                    .config
                    .agent_dir
                    .clone()
                    .unwrap_or_else(default_agent_dir);
                project_flake_path(&agent_dir, &project_root)
            }
        };
        let agent_flake_uri = Self::flake_dir_uri(&agent_flake_nix);
        let (project_flake_uri, devshell_attr) =
            self.resolve_project_flake_target(&exec_cwd, &project_root);

        ResolvedNixShell {
            exec_cwd,
            project_root,
            is_git_project,
            agent_flake_nix,
            agent_flake_uri,
            project_flake_uri,
            devshell_attr,
        }
    }

    /// Resolve paths and ensure the dedicated per-project `flake.nix` exists.
    pub fn ensure_and_resolve(&self, cwd: Option<&str>) -> std::io::Result<ResolvedNixShell> {
        let mut resolved = self.resolve_shell(cwd);
        ensure_project_flake_file(&resolved.agent_flake_nix, &resolved.project_root, false)?;
        resolved.agent_flake_nix = canonicalize_lossy(&resolved.agent_flake_nix);
        resolved.agent_flake_uri = Self::flake_dir_uri(&resolved.agent_flake_nix);
        Ok(resolved)
    }

    /// Filter host environment variables.
    /// Always scrubs keys matching `scrub_env_patterns` unless protected by `keep_env`.
    /// When `apply_pure` is true, keeps ONLY keys listed in `keep_env`.
    pub fn build_host_env(
        &self,
        host_env: &BTreeMap<String, String>,
        apply_pure: bool,
    ) -> BTreeMap<String, String> {
        let protected: BTreeSet<&str> = self.config.keep_env.iter().map(String::as_str).collect();
        let mut out = BTreeMap::new();
        for (key, value) in host_env {
            let is_protected = protected.contains(key.as_str());
            let scrubbed = !is_protected
                && self
                    .config
                    .scrub_env_patterns
                    .iter()
                    .any(|pattern| glob_match(pattern, key));
            if scrubbed {
                continue;
            }
            if apply_pure && !is_protected {
                continue;
            }
            out.insert(key.clone(), value.clone());
        }
        out
    }

    pub fn compute_agent_fingerprint(&self, resolved: &ResolvedNixShell) -> String {
        let mut owned_parts: Vec<Vec<u8>> = Vec::new();
        owned_parts.push(b"agent:v2".to_vec());
        owned_parts.push(
            resolved
                .agent_flake_nix
                .to_string_lossy()
                .as_bytes()
                .to_vec(),
        );
        if let Some(agent_dir) = resolved.agent_flake_nix.parent() {
            if let Ok(entries) = std::fs::read_dir(agent_dir) {
                let mut files: Vec<PathBuf> = entries
                    .filter_map(|e| e.ok().map(|entry| entry.path()))
                    .filter(|p| {
                        p.is_file()
                            && (p.extension().and_then(|e| e.to_str()) == Some("nix")
                                || p.file_name().and_then(|n| n.to_str()) == Some("flake.lock"))
                    })
                    .collect();
                files.sort();
                for path in files {
                    if let Some(name) = path.file_name() {
                        owned_parts.push(name.to_string_lossy().as_bytes().to_vec());
                    }
                    if let Ok(bytes) = std::fs::read(&path) {
                        owned_parts.push(bytes);
                    }
                }
            }
        }
        owned_parts.push(self.config.nix_bin.as_bytes().to_vec());
        for flag in &self.config.extra_nix_flags {
            owned_parts.push(flag.as_bytes().to_vec());
        }
        let refs: Vec<&[u8]> = owned_parts.iter().map(Vec::as_slice).collect();
        fingerprint_128_hex(&refs)
    }

    pub fn compute_project_fingerprint(&self, resolved: &ResolvedNixShell) -> String {
        let mut owned_parts: Vec<Vec<u8>> = Vec::new();
        owned_parts.push(b"project:v2".to_vec());
        owned_parts.push(
            resolved
                .project_flake_uri
                .as_deref()
                .unwrap_or("none")
                .as_bytes()
                .to_vec(),
        );
        if resolved.project_flake_uri.is_some() {
            let proj_flake = resolved.project_root.join("flake.nix");
            if proj_flake.is_file() {
                owned_parts.push(b"project:flake.nix".to_vec());
                if let Ok(bytes) = std::fs::read(&proj_flake) {
                    owned_parts.push(bytes);
                }
            }
            let proj_lock = resolved.project_root.join("flake.lock");
            if proj_lock.is_file() {
                owned_parts.push(b"project:flake.lock".to_vec());
                if let Ok(bytes) = std::fs::read(&proj_lock) {
                    owned_parts.push(bytes);
                }
            }
        }
        owned_parts.push(
            resolved
                .devshell_attr
                .as_deref()
                .unwrap_or("")
                .as_bytes()
                .to_vec(),
        );
        owned_parts.push(self.config.nix_bin.as_bytes().to_vec());
        for flag in &self.config.extra_nix_flags {
            owned_parts.push(flag.as_bytes().to_vec());
        }
        let refs: Vec<&[u8]> = owned_parts.iter().map(Vec::as_slice).collect();
        fingerprint_128_hex(&refs)
    }

    pub fn compute_fingerprint(&self, resolved: &ResolvedNixShell) -> String {
        let agent_fp = self.compute_agent_fingerprint(resolved);
        let project_fp = self.compute_project_fingerprint(resolved);
        fingerprint_128_hex(&[b"merged:v2", project_fp.as_bytes(), agent_fp.as_bytes()])
    }

    pub fn prepare_json_command(
        &self,
        expr: &str,
        host_env: &BTreeMap<String, String>,
    ) -> PreparedCommand {
        let env = self.build_host_env(host_env, false);
        let mut argv = vec![
            self.config.nix_bin.clone(),
            "print-dev-env".to_string(),
            "--json".to_string(),
            "--impure".to_string(),
        ];
        if self.config.quiet {
            argv.push("--quiet".to_string());
            argv.push("--no-warn-dirty".to_string());
        }
        argv.extend(self.config.extra_nix_flags.iter().cloned());
        argv.push("--expr".to_string());
        argv.push(expr.to_string());

        PreparedCommand {
            argv,
            env,
            expr: expr.to_string(),
        }
    }

    fn load_cached_json(path: &Path) -> Option<DevEnvJson> {
        let raw = std::fs::read_to_string(path).ok()?;
        let parsed: DevEnvJson = serde_json::from_str(&raw).ok()?;
        if !validate_dev_env_json_store_paths(&parsed) {
            return None;
        }
        Some(parsed)
    }

    async fn run_print_dev_env_json(
        &self,
        exec_cwd: &Path,
        expr: &str,
        label: &str,
        host_env: &BTreeMap<String, String>,
    ) -> Result<DevEnvJson, ExecError> {
        let prepared = self.prepare_json_command(expr, host_env);
        let out = match run_process_group(
            &prepared.argv,
            label,
            exec_cwd,
            &prepared.env,
            self.config.env_build_timeout,
            MAX_DEV_ENV_BYTES,
            None,
        )
        .await
        {
            Ok(out) => out,
            Err(ExecError::Timeout {
                timeout_secs,
                partial_output,
                ..
            }) => {
                let error = if partial_output.trim().is_empty() {
                    format!("{label} timed out after {timeout_secs} seconds")
                } else {
                    format!("{label} timed out after {timeout_secs} seconds:\n{partial_output}")
                };
                return Err(ExecError::EnvBuildFailed {
                    error,
                    lkg_available: false,
                });
            }
            Err(other) => return Err(other),
        };

        if out.returncode != 0 || out.stdout.trim().is_empty() {
            let error = if !out.stderr.trim().is_empty() {
                out.stderr.trim().to_string()
            } else if !out.stdout.trim().is_empty() {
                out.stdout.trim().to_string()
            } else {
                format!(
                    "{label} exited with status {} and empty output",
                    out.returncode
                )
            };
            return Err(ExecError::EnvBuildFailed {
                error,
                lkg_available: false,
            });
        }

        serde_json::from_str::<DevEnvJson>(&out.stdout).map_err(|e| ExecError::EnvBuildFailed {
            error: format!("failed to parse {label} JSON output: {e}"),
            lkg_available: false,
        })
    }

    async fn load_or_materialize_agent(
        &self,
        state: &mut EnvCacheState,
        resolved: &ResolvedNixShell,
        agent_fp: &str,
        cache_dir: &Path,
        host_env: &BTreeMap<String, String>,
    ) -> Result<DevEnvJson, ExecError> {
        if let Some((fp, env)) = &state.agent_cache {
            if fp == agent_fp && validate_dev_env_json_store_paths(env) {
                return Ok(env.clone());
            }
        }
        let disk_path = cache_dir.join(format!("agent-{agent_fp}.json"));
        if let Some(cached) = Self::load_cached_json(&disk_path) {
            state.agent_cache = Some((agent_fp.to_string(), cached.clone()));
            return Ok(cached);
        }

        let expr = build_flake_shell_expr(&resolved.agent_flake_uri, None, None);
        let parsed = self
            .run_print_dev_env_json(
                &resolved.exec_cwd,
                &expr,
                "nix print-dev-env (agent)",
                host_env,
            )
            .await?;
        if let Ok(raw) = serde_json::to_vec(&parsed) {
            let _ = atomic_write_file(&disk_path, &raw);
        }
        state.agent_materialize_count += 1;
        state.agent_cache = Some((agent_fp.to_string(), parsed.clone()));
        Ok(parsed)
    }

    async fn load_or_materialize_project(
        &self,
        state: &mut EnvCacheState,
        resolved: &ResolvedNixShell,
        project_fp: &str,
        cache_dir: &Path,
        host_env: &BTreeMap<String, String>,
    ) -> Result<Option<DevEnvJson>, ExecError> {
        let Some(proj_uri) = resolved.project_flake_uri.as_deref() else {
            return Ok(None);
        };

        if let Some((fp, env_opt)) = &state.project_cache {
            if fp == project_fp {
                match env_opt {
                    Some(env) if validate_dev_env_json_store_paths(env) => {
                        return Ok(Some(env.clone()));
                    }
                    None => return Ok(None),
                    _ => {}
                }
            }
        }

        let disk_path = cache_dir.join(format!("project-{project_fp}.json"));
        if let Some(cached) = Self::load_cached_json(&disk_path) {
            state.project_cache = Some((project_fp.to_string(), Some(cached.clone())));
            return Ok(Some(cached));
        }

        let expr = build_flake_shell_expr(
            proj_uri,
            resolved.devshell_attr.as_deref(),
            Some(NO_DEVSHELL_SENTINEL),
        );
        match self
            .run_print_dev_env_json(
                &resolved.exec_cwd,
                &expr,
                "nix print-dev-env (project)",
                host_env,
            )
            .await
        {
            Ok(parsed) => {
                if let Ok(raw) = serde_json::to_vec(&parsed) {
                    let _ = atomic_write_file(&disk_path, &raw);
                }
                state.project_materialize_count += 1;
                state.project_cache = Some((project_fp.to_string(), Some(parsed.clone())));
                Ok(Some(parsed))
            }
            Err(ExecError::EnvBuildFailed { error, .. })
                if error.contains(NO_DEVSHELL_SENTINEL) =>
            {
                state.project_cache = Some((project_fp.to_string(), None));
                Ok(None)
            }
            Err(other) => Err(other),
        }
    }

    async fn try_materialize_bootstrap(
        &self,
        resolved: &ResolvedNixShell,
        cache_dir: &Path,
        host_env: &BTreeMap<String, String>,
    ) -> Option<MaterializedShell> {
        let bootstrap_dir = cache_dir.join("bootstrap");
        let bootstrap_flake = bootstrap_dir.join("flake.nix");
        if std::fs::create_dir_all(&bootstrap_dir).is_err() {
            return None;
        }
        if std::fs::write(&bootstrap_flake, DEFAULT_FLAKE_NIX).is_err() {
            return None;
        }
        let bootstrap_uri = Self::flake_dir_uri(&bootstrap_flake);
        let bootstrap_resolved = ResolvedNixShell {
            exec_cwd: resolved.exec_cwd.clone(),
            project_root: resolved.project_root.clone(),
            is_git_project: resolved.is_git_project,
            agent_flake_nix: canonicalize_lossy(&bootstrap_flake),
            agent_flake_uri: bootstrap_uri.clone(),
            project_flake_uri: None,
            devshell_attr: None,
        };
        let fp = format!(
            "bootstrap-{}",
            fingerprint_128_hex(&[DEFAULT_FLAKE_NIX.as_bytes()])
        );
        let expr = build_flake_shell_expr(&bootstrap_uri, None, None);
        let env = self
            .run_print_dev_env_json(
                &bootstrap_resolved.exec_cwd,
                &expr,
                "nix print-dev-env (bootstrap)",
                host_env,
            )
            .await
            .ok()?;
        let script = render_dev_env_script(&env);
        let dev_env_script = cache_dir.join(format!("dev-env-{fp}.sh"));
        atomic_write_file(&dev_env_script, script.as_bytes()).ok()?;
        let bash_bin = extract_bash_bin(&env, host_env);
        Some(MaterializedShell {
            fingerprint: fp,
            dev_env_script,
            bash_bin,
            merge_expr: describe_merge_strategy(&bootstrap_resolved),
            resolved: bootstrap_resolved,
        })
    }

    /// Materialize the merged Nix devShell by independently evaluating and JSON-caching
    /// project and agent flakes, then merging their environments in Rust.
    pub async fn materialize(&self, cwd: Option<&str>) -> Result<MaterializedShell, ExecError> {
        let resolved = self.ensure_and_resolve(cwd)?;
        let agent_fp = self.compute_agent_fingerprint(&resolved);
        let project_fp = self.compute_project_fingerprint(&resolved);
        let merged_fp =
            fingerprint_128_hex(&[b"merged:v2", project_fp.as_bytes(), agent_fp.as_bytes()]);
        let cache_dir = project_cache_dir(&resolved.agent_flake_nix, &resolved.project_root);
        let host_env: BTreeMap<String, String> = std::env::vars().collect();

        let mut state = self.cache.lock().await;
        if let Some(lkg) = state
            .lkg
            .as_ref()
            .filter(|lkg| {
                lkg.fingerprint == merged_fp
                    && lkg.dev_env_script.is_file()
                    && lkg.bash_bin.is_file()
            })
            .cloned()
        {
            state.last_failed_fingerprint = None;
            state.last_failed_error = None;
            return Ok(lkg);
        }

        let agent_res = self
            .load_or_materialize_agent(&mut state, &resolved, &agent_fp, &cache_dir, &host_env)
            .await;
        let agent_env = match agent_res {
            Ok(env) => env,
            Err(ExecError::EnvBuildFailed { error, .. }) => {
                if state.lkg.is_none() && state.bootstrap_lkg.is_none() {
                    state.bootstrap_lkg = self
                        .try_materialize_bootstrap(&resolved, &cache_dir, &host_env)
                        .await;
                }
                let lkg_available = state.lkg.is_some() || state.bootstrap_lkg.is_some();
                state.last_failed_fingerprint = Some(merged_fp);
                state.last_failed_error = Some(error.clone());
                return Err(ExecError::EnvBuildFailed {
                    error,
                    lkg_available,
                });
            }
            Err(other) => return Err(other),
        };

        let project_res = self
            .load_or_materialize_project(&mut state, &resolved, &project_fp, &cache_dir, &host_env)
            .await;
        let project_env = match project_res {
            Ok(env_opt) => env_opt,
            Err(ExecError::EnvBuildFailed { error, .. }) => {
                if state.lkg.is_none() && state.bootstrap_lkg.is_none() {
                    state.bootstrap_lkg = self
                        .try_materialize_bootstrap(&resolved, &cache_dir, &host_env)
                        .await;
                }
                let lkg_available = state.lkg.is_some() || state.bootstrap_lkg.is_some();
                state.last_failed_fingerprint = Some(merged_fp);
                state.last_failed_error = Some(error.clone());
                return Err(ExecError::EnvBuildFailed {
                    error,
                    lkg_available,
                });
            }
            Err(other) => return Err(other),
        };

        let merged_env = merge_dev_envs(project_env.as_ref(), &agent_env);
        let script = render_dev_env_script(&merged_env);
        let dev_env_script = cache_dir.join(format!("dev-env-{merged_fp}.sh"));
        atomic_write_file(&dev_env_script, script.as_bytes())?;
        let bash_bin = extract_bash_bin(&merged_env, &host_env);

        let mat = MaterializedShell {
            fingerprint: merged_fp,
            dev_env_script,
            bash_bin,
            merge_expr: describe_merge_strategy(&resolved),
            resolved,
        };
        state.materialize_count += 1;
        state.lkg = Some(mat.clone());
        state.last_failed_fingerprint = None;
        state.last_failed_error = None;
        Ok(mat)
    }

    async fn run_in_materialized_shell(
        &self,
        mat: &MaterializedShell,
        exec_cwd: &Path,
        command: &str,
        timeout: Option<u64>,
        env_warning: Option<String>,
        on_chunk: Option<OutputChunkCallback>,
    ) -> Result<ExecOutput, ExecError> {
        let host_env: BTreeMap<String, String> = std::env::vars().collect();
        let exec_env = self.build_host_env(&host_env, self.config.pure);
        // Dedicated temp directory so sandboxing never exposes host /tmp.
        let hook_dir = tempfile::TempDir::new()?;
        let hook_log_path = hook_dir.path().join("hook.log");
        let pure_flag = if self.config.pure { "1" } else { "0" };

        let inner_argv = vec![
            mat.bash_bin.to_string_lossy().into_owned(),
            "-c".to_string(),
            WRAPPER_SCRIPT.to_string(),
            "--".to_string(),
            mat.dev_env_script.to_string_lossy().into_owned(),
            command.to_string(),
            hook_log_path.to_string_lossy().into_owned(),
            self.config.shell_binary.clone(),
            pure_flag.to_string(),
        ];

        let sandbox = resolve_sandbox(self.config.sandbox)?;
        let mut rw_paths = vec![hook_dir.path().to_path_buf()];
        if let Some(agent_dir) = mat.resolved.agent_flake_nix.parent() {
            rw_paths.push(agent_dir.to_path_buf());
        }
        let mut ro_paths = Vec::new();
        if let Some(cache_dir) = mat.dev_env_script.parent() {
            ro_paths.push(cache_dir.to_path_buf());
        }
        let spec = SandboxSpec {
            project_root: mat.resolved.project_root.clone(),
            exec_cwd: exec_cwd.to_path_buf(),
            rw_paths,
            ro_paths,
            allow_network: self.config.sandbox_allow_network,
        };
        let argv = sandbox.wrap_command(&inner_argv, &spec)?;

        let mut out = run_process_group(
            &argv,
            command,
            exec_cwd,
            &exec_env,
            timeout.unwrap_or(self.config.timeout),
            self.config.max_output_bytes,
            on_chunk,
        )
        .await?;

        out.hook_output = read_file_capped(&hook_log_path, self.config.max_output_bytes);
        out.env_warning = env_warning;
        Ok(out)
    }

    fn compute_env_info(&self) -> EnvInfo {
        let resolved = self
            .ensure_and_resolve(None)
            .unwrap_or_else(|_| self.resolve_shell(None));
        let (system, release, machine) = platform_info();
        EnvInfo {
            cwd: resolved.exec_cwd.display().to_string(),
            project_root: resolved.project_root.display().to_string(),
            is_git_project: resolved.is_git_project,
            agent_flake_nix: resolved.agent_flake_nix.display().to_string(),
            project_flake_uri: resolved
                .project_flake_uri
                .unwrap_or_else(|| "none".to_string()),
            devshell_attr: resolved
                .devshell_attr
                .unwrap_or_else(|| "default".to_string()),
            nix_pure: self.config.pure,
            sandbox: self.config.sandbox.as_str().to_string(),
            env_type: "nix".to_string(),
            system,
            release,
            machine,
        }
    }
}

#[async_trait]
impl Environment for NixEnvironment {
    async fn execute_streaming(
        &self,
        command: &str,
        cwd: Option<&str>,
        timeout: Option<u64>,
        on_chunk: Option<OutputChunkCallback>,
    ) -> Result<ExecOutput, ExecError> {
        let resolved = self.ensure_and_resolve(cwd)?;
        let fp = self.compute_fingerprint(&resolved);

        let fallback = {
            let state = self.cache.lock().await;
            if state.last_failed_fingerprint.as_deref() == Some(fp.as_str()) {
                let last_err = state
                    .last_failed_error
                    .clone()
                    .unwrap_or_else(|| "unknown nix evaluation error".to_string());
                let shell = state.lkg.clone().or_else(|| state.bootstrap_lkg.clone());
                Some((shell, last_err))
            } else {
                None
            }
        };

        if let Some((maybe_shell, last_err)) = fallback {
            if let Some(shell) = maybe_shell {
                let warning = format!(
                    "Dedicated flake.nix ({}) failed to evaluate; running in last-known-good fallback shell until fixed. Last error:\n{}",
                    resolved.agent_flake_nix.display(),
                    last_err
                );
                return self
                    .run_in_materialized_shell(
                        &shell,
                        &resolved.exec_cwd,
                        command,
                        timeout,
                        Some(warning),
                        on_chunk,
                    )
                    .await;
            }
            return Err(ExecError::EnvBuildFailed {
                error: last_err,
                lkg_available: false,
            });
        }

        let mat = self.materialize(cwd).await?;
        self.run_in_materialized_shell(&mat, &resolved.exec_cwd, command, timeout, None, on_chunk)
            .await
    }

    fn env_info(&self) -> EnvInfo {
        self.cached_info
            .get_or_init(|| self.compute_env_info())
            .clone()
    }
}
