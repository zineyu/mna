use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use async_trait::async_trait;

use crate::cache::{
    atomic_write_file, compute_agent_fingerprint, compute_merged_fingerprint,
    compute_project_fingerprint, load_cached_json, read_file_capped, EnvCacheState,
    MaterializedShell,
};
use crate::dev_env::{
    extract_bash_bin, merge_dev_envs, render_dev_env_script, validate_dev_env_json_store_paths,
    DevEnvJson,
};
use crate::flake::{
    build_flake_shell_expr, canonicalize_lossy, default_agent_dir, describe_merge_strategy,
    detect_project_root, ensure_project_flake_file, fingerprint_128_hex, flake_dir_uri,
    project_cache_dir, project_flake_path, resolve_local_flake_uri, ResolvedNixShell,
    DEFAULT_FLAKE_NIX, NO_DEVSHELL_SENTINEL,
};
use crate::host_env::{default_keep_env, default_scrub_patterns, filter_host_env, platform_info};
use crate::process::{run_process_group, ExecError, ExecOutput, OutputChunkCallback};
use crate::{EnvInfo, Environment};

const MAX_DEV_ENV_BYTES: usize = 16 * 1024 * 1024;
const DEFAULT_MAX_OUTPUT_BYTES: usize = 256 * 1024;
const DEFAULT_ENV_BUILD_TIMEOUT_SECS: u64 = 300;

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

#[derive(Debug, Clone)]
pub struct PreparedCommand {
    pub argv: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub expr: String,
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
                resolve_local_flake_uri(&joined)
            };
            return (Some(uri), attr);
        }

        if project_root.join("flake.nix").is_file() {
            let uri = resolve_local_flake_uri(project_root);
            return (Some(uri), self.config.devshell.clone());
        }

        (None, None)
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
        let agent_flake_uri = flake_dir_uri(&agent_flake_nix);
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
        resolved.agent_flake_uri = flake_dir_uri(&resolved.agent_flake_nix);
        Ok(resolved)
    }

    pub fn build_host_env(
        &self,
        host_env: &BTreeMap<String, String>,
        apply_pure: bool,
    ) -> BTreeMap<String, String> {
        filter_host_env(
            host_env,
            &self.config.keep_env,
            &self.config.scrub_env_patterns,
            apply_pure,
        )
    }

    pub fn compute_agent_fingerprint(&self, resolved: &ResolvedNixShell) -> String {
        compute_agent_fingerprint(resolved, &self.config.nix_bin, &self.config.extra_nix_flags)
    }

    pub fn compute_project_fingerprint(&self, resolved: &ResolvedNixShell) -> String {
        compute_project_fingerprint(resolved, &self.config.nix_bin, &self.config.extra_nix_flags)
    }

    pub fn compute_fingerprint(&self, resolved: &ResolvedNixShell) -> String {
        let agent_fp = self.compute_agent_fingerprint(resolved);
        let project_fp = self.compute_project_fingerprint(resolved);
        compute_merged_fingerprint(&project_fp, &agent_fp)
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
        if let Some(cached) = load_cached_json(&disk_path) {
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
        if let Some(cached) = load_cached_json(&disk_path) {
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
        let bootstrap_uri = flake_dir_uri(&bootstrap_flake);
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

    async fn record_build_failure(
        &self,
        state: &mut EnvCacheState,
        resolved: &ResolvedNixShell,
        cache_dir: &Path,
        host_env: &BTreeMap<String, String>,
        merged_fp: String,
        error: String,
    ) -> ExecError {
        if state.lkg.is_none() && state.bootstrap_lkg.is_none() {
            state.bootstrap_lkg = self
                .try_materialize_bootstrap(resolved, cache_dir, host_env)
                .await;
        }
        let lkg_available = state.lkg.is_some() || state.bootstrap_lkg.is_some();
        state.last_failed_fingerprint = Some(merged_fp);
        state.last_failed_error = Some(error.clone());
        ExecError::EnvBuildFailed {
            error,
            lkg_available,
        }
    }

    /// Materialize the merged Nix devShell by independently evaluating and JSON-caching
    /// project and agent flakes, then merging their environments in Rust.
    pub async fn materialize(&self, cwd: Option<&str>) -> Result<MaterializedShell, ExecError> {
        let resolved = self.ensure_and_resolve(cwd)?;
        let agent_fp = self.compute_agent_fingerprint(&resolved);
        let project_fp = self.compute_project_fingerprint(&resolved);
        let merged_fp = compute_merged_fingerprint(&project_fp, &agent_fp);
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

        let agent_env = match self
            .load_or_materialize_agent(&mut state, &resolved, &agent_fp, &cache_dir, &host_env)
            .await
        {
            Ok(env) => env,
            Err(ExecError::EnvBuildFailed { error, .. }) => {
                return Err(self
                    .record_build_failure(
                        &mut state, &resolved, &cache_dir, &host_env, merged_fp, error,
                    )
                    .await);
            }
            Err(other) => return Err(other),
        };

        let project_env = match self
            .load_or_materialize_project(&mut state, &resolved, &project_fp, &cache_dir, &host_env)
            .await
        {
            Ok(env_opt) => env_opt,
            Err(ExecError::EnvBuildFailed { error, .. }) => {
                return Err(self
                    .record_build_failure(
                        &mut state, &resolved, &cache_dir, &host_env, merged_fp, error,
                    )
                    .await);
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
        let hook_dir = tempfile::TempDir::new()?;
        let hook_log_path = hook_dir.path().join("hook.log");
        let pure_flag = if self.config.pure { "1" } else { "0" };

        let argv = vec![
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
