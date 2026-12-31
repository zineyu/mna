use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use mna_core::{CancellationToken, EnvHealth, EnvSnapshot, FlakeSource};

use crate::cache::{
    atomic_write_file, clean_cache_dir, compute_agent_fingerprint, compute_merged_fingerprint,
    compute_project_fingerprint, load_cached_json, load_cached_project_json, prune_cache_dir,
    read_file_capped, CachedProjectEnv, EnvCacheState, HealthState, MaterializedShell,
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
use crate::host_env::{
    default_keep_env, default_scrub_patterns, filter_host_env, platform_info, HostEnv,
};
use crate::process::{run_process_group, ExecError, ExecOptions, ExecOutput, ProcessOptions};
use crate::Environment;

const MAX_DEV_ENV_BYTES: usize = 16 * 1024 * 1024;
const DEFAULT_MAX_OUTPUT_BYTES: usize = 256 * 1024;
const DEFAULT_ENV_BUILD_TIMEOUT_SECS: u64 = 300;
const DEFAULT_CACHE_MAX_ENTRIES: usize = 8;

pub const WRAPPER_SCRIPT: &str = r#"__mna_dev_env="$1"
__mna_cmd="$2"
__mna_hook_log="$3"
__mna_shell="$4"
__mna_pure="$5"
__mna_cleanup() {
  [ -n "${NIX_BUILD_TOP:-}" ] && rm -rf -- "$NIX_BUILD_TOP" 2>/dev/null || true
}
trap __mna_cleanup EXIT
set +e
export __MNA_PURE="$__mna_pure"
. "$__mna_dev_env" >"$__mna_hook_log" 2>&1
__mna_src_rc=$?
if [ "$__mna_src_rc" -ne 0 ]; then
  cat "$__mna_hook_log" >&2
  exit "$__mna_src_rc"
fi
if [ -n "${__MNA_TOOLS_BIN:-}" ]; then
  export PATH="$__MNA_TOOLS_BIN${PATH:+:$PATH}"
fi
if [ "$__mna_shell" = "bash" ] || [ "$(basename "$__mna_shell")" = "bash" ]; then
  (
    __mna_run_cmd="$__mna_cmd"
    unset __mna_dev_env __mna_cmd __mna_hook_log __mna_shell __mna_pure __mna_src_rc __MNA_PURE __MNA_TOOLS_BIN
    unset -f __mna_cleanup
    set --
    eval -- "$__mna_run_cmd"
  )
  __mna_cmd_rc=$?
else
  unset __MNA_PURE __MNA_TOOLS_BIN
  "$__mna_shell" -c "$__mna_cmd"
  __mna_cmd_rc=$?
fi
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
    pub pure: bool,
    pub keep_env: Vec<String>,
    pub scrub_env_patterns: Vec<String>,
    pub host_env: Option<HostEnv>,
    pub watch_files: Vec<String>,
    pub cache_max_entries: usize,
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
            pure: false,
            keep_env: default_keep_env(),
            scrub_env_patterns: default_scrub_patterns(),
            host_env: None,
            watch_files: Vec::new(),
            cache_max_entries: DEFAULT_CACHE_MAX_ENTRIES,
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
    host_env: HostEnv,
    state: Arc<tokio::sync::RwLock<EnvCacheState>>,
    build_lock: Arc<tokio::sync::Mutex<()>>,
    cached_snapshot: Arc<std::sync::RwLock<Option<EnvSnapshot>>>,
}

struct PrintDevEnvTarget<'a> {
    exec_cwd: &'a Path,
    expr: &'a str,
    label: &'a str,
    source: FlakeSource,
    flake_path: &'a str,
}

struct BuildFailure {
    merged_fp: String,
    source: FlakeSource,
    flake_path: String,
    error: String,
}

struct FingerprintedShell {
    resolved: ResolvedNixShell,
    agent_fp: String,
    project_fp: String,
    merged_fp: String,
    cache_dir: PathBuf,
}

impl NixEnvironment {
    pub fn new(config: NixEnvironmentConfig) -> Self {
        let host_env = config
            .host_env
            .clone()
            .unwrap_or_else(HostEnv::from_process);
        Self {
            config,
            host_env,
            state: Arc::new(tokio::sync::RwLock::new(EnvCacheState::default())),
            build_lock: Arc::new(tokio::sync::Mutex::new(())),
            cached_snapshot: Arc::new(std::sync::RwLock::new(None)),
        }
    }

    pub async fn materialize_count(&self) -> usize {
        self.state.read().await.materialize_count
    }

    pub async fn project_materialize_count(&self) -> usize {
        self.state.read().await.project_materialize_count
    }

    pub async fn agent_materialize_count(&self) -> usize {
        self.state.read().await.agent_materialize_count
    }

    pub async fn health(&self) -> EnvHealth {
        self.state.read().await.to_env_health()
    }

    pub fn clean_cache(&self, cwd: Option<&str>) -> std::io::Result<usize> {
        let resolved = self.resolve_shell(cwd);
        let agent_dir = self
            .config
            .agent_dir
            .clone()
            .unwrap_or_else(default_agent_dir);
        let cache_dir = project_cache_dir(&agent_dir, &resolved.project_root);
        clean_cache_dir(&cache_dir)
    }

    pub fn resolve_cwd(&self, cwd: Option<&str>) -> PathBuf {
        let base = cwd
            .filter(|s| !s.is_empty())
            .or_else(|| (!self.config.cwd.is_empty()).then_some(self.config.cwd.as_str()));
        match base {
            Some(dir) => canonicalize_lossy(Path::new(dir)),
            None => std::env::current_dir()
                .map_or_else(|_| PathBuf::from("."), |p| canonicalize_lossy(&p)),
        }
    }

    fn resolve_project_flake_target(
        &self,
        exec_cwd: &Path,
        project_root: &Path,
    ) -> (Option<String>, Option<PathBuf>, Option<String>) {
        if self.config.disable_flake {
            return (None, None, None);
        }

        if let Some(raw) = self.config.flake.as_deref().filter(|s| !s.is_empty()) {
            let (base, attr) = match raw.split_once('#') {
                Some((b, a)) => (b, Some(a.to_string())),
                None => (raw, self.config.devshell.clone()),
            };
            if !base.contains(':') {
                let candidate = Path::new(base);
                let joined = if candidate.is_absolute() {
                    candidate.to_path_buf()
                } else {
                    exec_cwd.join(candidate)
                };
                if joined.exists() {
                    let dir = canonicalize_lossy(&joined);
                    let uri = resolve_local_flake_uri(&dir);
                    return (Some(uri), Some(dir), attr);
                }
            }
            return (Some(base.to_string()), None, attr);
        }

        if project_root.join("flake.nix").is_file() {
            let uri = resolve_local_flake_uri(project_root);
            return (
                Some(uri),
                Some(project_root.to_path_buf()),
                self.config.devshell.clone(),
            );
        }

        (None, None, None)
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
            None => project_flake_path(&project_root),
        };
        let agent_flake_uri = flake_dir_uri(&agent_flake_nix);
        let (project_flake_uri, project_flake_dir, devshell_attr) =
            self.resolve_project_flake_target(&exec_cwd, &project_root);

        ResolvedNixShell {
            exec_cwd,
            project_root,
            is_git_project,
            agent_flake_nix,
            agent_flake_uri,
            project_flake_uri,
            project_flake_dir,
            devshell_attr,
        }
    }

    /// Resolve paths and ensure the dedicated per-project `flake.nix` exists.
    pub fn ensure_and_resolve(&self, cwd: Option<&str>) -> std::io::Result<ResolvedNixShell> {
        let mut resolved = self.resolve_shell(cwd);
        ensure_project_flake_file(&resolved.agent_flake_nix, &resolved.project_root, false)?;
        resolved.agent_flake_nix = canonicalize_lossy(&resolved.agent_flake_nix);
        resolved.agent_flake_uri = flake_dir_uri(&resolved.agent_flake_nix);
        if cwd.is_none() {
            let snap = self.build_snapshot(&resolved);
            if let Ok(mut guard) = self.cached_snapshot.write() {
                *guard = Some(snap);
            }
        }
        Ok(resolved)
    }

    fn build_snapshot(&self, resolved: &ResolvedNixShell) -> EnvSnapshot {
        let (system, release, machine) = platform_info();
        EnvSnapshot {
            cwd: resolved.exec_cwd.display().to_string(),
            project_root: resolved.project_root.display().to_string(),
            is_git_project: resolved.is_git_project,
            agent_flake_nix: resolved.agent_flake_nix.display().to_string(),
            project_flake_uri: resolved
                .project_flake_uri
                .clone()
                .unwrap_or_else(|| "none".to_string()),
            devshell_attr: resolved
                .devshell_attr
                .clone()
                .unwrap_or_else(|| "default".to_string()),
            nix_pure: self.config.pure,
            env_type: "nix".to_string(),
            system,
            release,
            machine,
        }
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
        compute_project_fingerprint(
            resolved,
            &self.config.nix_bin,
            &self.config.extra_nix_flags,
            &self.config.watch_files,
        )
    }

    pub fn compute_fingerprint(&self, resolved: &ResolvedNixShell) -> String {
        let agent_fp = self.compute_agent_fingerprint(resolved);
        let project_fp = self.compute_project_fingerprint(resolved);
        compute_merged_fingerprint(&project_fp, &agent_fp)
    }

    async fn resolve_and_fingerprint(
        &self,
        cwd: Option<&str>,
    ) -> std::io::Result<FingerprintedShell> {
        let this = self.clone();
        let cwd_owned = cwd.map(ToString::to_string);
        tokio::task::spawn_blocking(move || {
            let resolved = this.ensure_and_resolve(cwd_owned.as_deref())?;
            let agent_fp = this.compute_agent_fingerprint(&resolved);
            let project_fp = this.compute_project_fingerprint(&resolved);
            let merged_fp = compute_merged_fingerprint(&project_fp, &agent_fp);
            let agent_dir = this
                .config
                .agent_dir
                .clone()
                .unwrap_or_else(default_agent_dir);
            let cache_dir = project_cache_dir(&agent_dir, &resolved.project_root);
            Ok(FingerprintedShell {
                resolved,
                agent_fp,
                project_fp,
                merged_fp,
                cache_dir,
            })
        })
        .await
        .map_err(std::io::Error::other)?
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
        target: PrintDevEnvTarget<'_>,
        cancel: Option<CancellationToken>,
    ) -> Result<DevEnvJson, ExecError> {
        let prepared = self.prepare_json_command(target.expr, self.host_env.as_map());
        let out = match run_process_group(
            &prepared.argv,
            target.label,
            ProcessOptions {
                cwd: target.exec_cwd,
                env: &prepared.env,
                timeout_secs: self.config.env_build_timeout,
                max_output_bytes: MAX_DEV_ENV_BYTES,
                on_chunk: None,
                cancel,
            },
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
                    format!("{} timed out after {timeout_secs} seconds", target.label)
                } else {
                    format!(
                        "{} timed out after {timeout_secs} seconds:\n{partial_output}",
                        target.label
                    )
                };
                return Err(ExecError::EnvBuildFailed {
                    source: target.source,
                    flake_path: target.flake_path.to_string(),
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
                    "{} exited with status {} and empty output",
                    target.label, out.returncode
                )
            };
            return Err(ExecError::EnvBuildFailed {
                source: target.source,
                flake_path: target.flake_path.to_string(),
                error,
                lkg_available: false,
            });
        }

        serde_json::from_str::<DevEnvJson>(&out.stdout).map_err(|e| ExecError::EnvBuildFailed {
            source: target.source,
            flake_path: target.flake_path.to_string(),
            error: format!("failed to parse {} JSON output: {e}", target.label),
            lkg_available: false,
        })
    }

    async fn load_or_materialize_agent(
        &self,
        fp_shell: &FingerprintedShell,
        cancel: Option<CancellationToken>,
    ) -> Result<DevEnvJson, ExecError> {
        {
            let guard = self.state.read().await;
            if let Some((fp, env)) = &guard.agent_cache {
                if fp == &fp_shell.agent_fp && validate_dev_env_json_store_paths(env) {
                    return Ok(env.clone());
                }
            }
        }
        let disk_path = fp_shell
            .cache_dir
            .join(format!("agent-{}.json", fp_shell.agent_fp));
        if let Some(cached) = load_cached_json(&disk_path) {
            let mut guard = self.state.write().await;
            guard.agent_cache = Some((fp_shell.agent_fp.clone(), cached.clone()));
            return Ok(cached);
        }

        let expr = build_flake_shell_expr(&fp_shell.resolved.agent_flake_uri, None, None);
        let flake_path = fp_shell.resolved.agent_flake_nix.display().to_string();
        let parsed = self
            .run_print_dev_env_json(
                PrintDevEnvTarget {
                    exec_cwd: &fp_shell.resolved.exec_cwd,
                    expr: &expr,
                    label: "nix print-dev-env (agent)",
                    source: FlakeSource::Agent,
                    flake_path: &flake_path,
                },
                cancel,
            )
            .await?;
        if let Ok(raw) = serde_json::to_vec(&parsed) {
            let _ = atomic_write_file(&disk_path, &raw);
        }
        let mut guard = self.state.write().await;
        guard.agent_materialize_count += 1;
        guard.agent_cache = Some((fp_shell.agent_fp.clone(), parsed.clone()));
        Ok(parsed)
    }

    async fn load_or_materialize_project(
        &self,
        fp_shell: &FingerprintedShell,
        cancel: Option<CancellationToken>,
    ) -> Result<Option<DevEnvJson>, ExecError> {
        let Some(proj_uri) = fp_shell.resolved.project_flake_uri.as_deref() else {
            return Ok(None);
        };

        {
            let guard = self.state.read().await;
            if let Some((fp, env_opt)) = &guard.project_cache {
                if fp == &fp_shell.project_fp {
                    match env_opt {
                        Some(env) if validate_dev_env_json_store_paths(env) => {
                            return Ok(Some(env.clone()));
                        }
                        None => return Ok(None),
                        _ => {}
                    }
                }
            }
        }

        let disk_path = fp_shell
            .cache_dir
            .join(format!("project-{}.json", fp_shell.project_fp));
        if let Some(cached) = load_cached_project_json(&disk_path) {
            let env_opt = match cached {
                CachedProjectEnv::Absent => None,
                CachedProjectEnv::Present(env) => Some(env),
            };
            let mut guard = self.state.write().await;
            guard.project_cache = Some((fp_shell.project_fp.clone(), env_opt.clone()));
            return Ok(env_opt);
        }

        let expr = build_flake_shell_expr(
            proj_uri,
            fp_shell.resolved.devshell_attr.as_deref(),
            Some(NO_DEVSHELL_SENTINEL),
        );
        let flake_path = fp_shell.resolved.project_flake_dir.as_ref().map_or_else(
            || proj_uri.to_string(),
            |d| d.join("flake.nix").display().to_string(),
        );
        match self
            .run_print_dev_env_json(
                PrintDevEnvTarget {
                    exec_cwd: &fp_shell.resolved.exec_cwd,
                    expr: &expr,
                    label: "nix print-dev-env (project)",
                    source: FlakeSource::Project,
                    flake_path: &flake_path,
                },
                cancel,
            )
            .await
        {
            Ok(parsed) => {
                if let Ok(raw) = serde_json::to_vec(&Some(&parsed)) {
                    let _ = atomic_write_file(&disk_path, &raw);
                }
                let mut guard = self.state.write().await;
                guard.project_materialize_count += 1;
                guard.project_cache = Some((fp_shell.project_fp.clone(), Some(parsed.clone())));
                Ok(Some(parsed))
            }
            Err(ExecError::EnvBuildFailed { error, .. })
                if error.contains(NO_DEVSHELL_SENTINEL) =>
            {
                if let Ok(raw) = serde_json::to_vec(&Option::<DevEnvJson>::None) {
                    let _ = atomic_write_file(&disk_path, &raw);
                }
                let mut guard = self.state.write().await;
                guard.project_cache = Some((fp_shell.project_fp.clone(), None));
                Ok(None)
            }
            Err(other) => Err(other),
        }
    }

    async fn try_materialize_bootstrap(
        &self,
        resolved: &ResolvedNixShell,
        cache_dir: &Path,
        cancel: Option<CancellationToken>,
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
            project_flake_dir: None,
            devshell_attr: None,
        };
        let fp = format!(
            "bootstrap-{}",
            fingerprint_128_hex(&[DEFAULT_FLAKE_NIX.as_bytes()])
        );
        let expr = build_flake_shell_expr(&bootstrap_uri, None, None);
        let flake_path = bootstrap_flake.display().to_string();
        let env = self
            .run_print_dev_env_json(
                PrintDevEnvTarget {
                    exec_cwd: &bootstrap_resolved.exec_cwd,
                    expr: &expr,
                    label: "nix print-dev-env (bootstrap)",
                    source: FlakeSource::Agent,
                    flake_path: &flake_path,
                },
                cancel,
            )
            .await
            .ok()?;
        let script = render_dev_env_script(&env);
        let dev_env_script = cache_dir.join(format!("dev-env-{fp}.sh"));
        atomic_write_file(&dev_env_script, script.as_bytes()).ok()?;
        let bash_bin = extract_bash_bin(&env, self.host_env.as_map());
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
        fp_shell: &FingerprintedShell,
        failure: BuildFailure,
        cancel: Option<CancellationToken>,
    ) -> ExecError {
        let need_bootstrap = {
            let guard = self.state.read().await;
            guard.lkg.is_none() && guard.bootstrap_lkg.is_none()
        };
        let bootstrap = if need_bootstrap {
            self.try_materialize_bootstrap(&fp_shell.resolved, &fp_shell.cache_dir, cancel)
                .await
        } else {
            None
        };

        let mut guard = self.state.write().await;
        if guard.bootstrap_lkg.is_none() {
            guard.bootstrap_lkg = bootstrap;
        }
        let lkg_available = guard.lkg.is_some() || guard.bootstrap_lkg.is_some();
        guard.health = HealthState::Degraded {
            failed_fp: failure.merged_fp,
            source: failure.source,
            flake_path: failure.flake_path.clone(),
            error: failure.error.clone(),
        };
        ExecError::EnvBuildFailed {
            source: failure.source,
            flake_path: failure.flake_path,
            error: failure.error,
            lkg_available,
        }
    }

    /// Materialize the merged Nix devShell by independently evaluating and JSON-caching
    /// project and agent flakes, then merging their environments in Rust.
    pub async fn materialize(&self, cwd: Option<&str>) -> Result<MaterializedShell, ExecError> {
        let fp_shell = self.resolve_and_fingerprint(cwd).await?;
        self.materialize_fingerprinted(&fp_shell, None).await
    }

    async fn check_lkg_fast_path(&self, merged_fp: &str) -> Option<MaterializedShell> {
        let lkg = {
            let guard = self.state.read().await;
            guard
                .lkg
                .as_ref()
                .filter(|lkg| {
                    lkg.fingerprint == merged_fp
                        && lkg.dev_env_script.is_file()
                        && lkg.bash_bin.is_file()
                })
                .cloned()?
        };
        let mut guard = self.state.write().await;
        if !matches!(guard.health, HealthState::Healthy) {
            guard.health = HealthState::Healthy;
        }
        Some(lkg)
    }

    async fn materialize_fingerprinted(
        &self,
        fp_shell: &FingerprintedShell,
        cancel: Option<CancellationToken>,
    ) -> Result<MaterializedShell, ExecError> {
        if let Some(lkg) = self.check_lkg_fast_path(&fp_shell.merged_fp).await {
            return Ok(lkg);
        }

        let _build_guard = self.build_lock.lock().await;
        if let Some(lkg) = self.check_lkg_fast_path(&fp_shell.merged_fp).await {
            return Ok(lkg);
        }

        let agent_env = match self
            .load_or_materialize_agent(fp_shell, cancel.clone())
            .await
        {
            Ok(env) => env,
            Err(ExecError::EnvBuildFailed {
                source,
                flake_path,
                error,
                ..
            }) => {
                return Err(self
                    .record_build_failure(
                        fp_shell,
                        BuildFailure {
                            merged_fp: fp_shell.merged_fp.clone(),
                            source,
                            flake_path,
                            error,
                        },
                        cancel,
                    )
                    .await);
            }
            Err(other) => return Err(other),
        };

        let project_env = match self
            .load_or_materialize_project(fp_shell, cancel.clone())
            .await
        {
            Ok(env_opt) => env_opt,
            Err(ExecError::EnvBuildFailed {
                source,
                flake_path,
                error,
                ..
            }) => {
                return Err(self
                    .record_build_failure(
                        fp_shell,
                        BuildFailure {
                            merged_fp: fp_shell.merged_fp.clone(),
                            source,
                            flake_path,
                            error,
                        },
                        cancel,
                    )
                    .await);
            }
            Err(other) => return Err(other),
        };

        let merged_env = merge_dev_envs(project_env.as_ref(), &agent_env);
        let script = render_dev_env_script(&merged_env);
        let dev_env_script = fp_shell
            .cache_dir
            .join(format!("dev-env-{}.sh", fp_shell.merged_fp));
        atomic_write_file(&dev_env_script, script.as_bytes())?;
        let bash_bin = extract_bash_bin(&merged_env, self.host_env.as_map());

        let agent_disk = fp_shell
            .cache_dir
            .join(format!("agent-{}.json", fp_shell.agent_fp));
        let proj_disk = fp_shell
            .cache_dir
            .join(format!("project-{}.json", fp_shell.project_fp));
        prune_cache_dir(
            &fp_shell.cache_dir,
            self.config.cache_max_entries,
            &[&dev_env_script, &agent_disk, &proj_disk],
        );

        let mat = MaterializedShell {
            fingerprint: fp_shell.merged_fp.clone(),
            dev_env_script,
            bash_bin,
            merge_expr: describe_merge_strategy(&fp_shell.resolved),
            resolved: fp_shell.resolved.clone(),
        };

        let mut guard = self.state.write().await;
        guard.materialize_count += 1;
        guard.lkg = Some(mat.clone());
        guard.health = HealthState::Healthy;
        Ok(mat)
    }

    async fn run_in_materialized_shell(
        &self,
        mat: &MaterializedShell,
        exec_cwd: &Path,
        command: &str,
        env_warning: Option<String>,
        opts: ExecOptions<'_>,
    ) -> Result<ExecOutput, ExecError> {
        let mut exec_env = self.host_env.filter(
            &self.config.keep_env,
            &self.config.scrub_env_patterns,
            self.config.pure,
        );
        if let Some(extra) = opts.extra_env {
            for (k, v) in extra {
                exec_env.insert(k.clone(), v.clone());
            }
        }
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
            ProcessOptions {
                cwd: exec_cwd,
                env: &exec_env,
                timeout_secs: opts.timeout.unwrap_or(self.config.timeout),
                max_output_bytes: self.config.max_output_bytes,
                on_chunk: opts.on_chunk,
                cancel: opts.cancel,
            },
        )
        .await?;

        out.hook_output = read_file_capped(&hook_log_path, self.config.max_output_bytes);
        out.env_warning = env_warning;
        Ok(out)
    }
}

#[async_trait]
impl Environment for NixEnvironment {
    async fn execute_streaming(
        &self,
        command: &str,
        opts: ExecOptions<'_>,
    ) -> Result<ExecOutput, ExecError> {
        let fp_shell = self.resolve_and_fingerprint(opts.cwd).await?;

        let degraded = {
            let guard = self.state.read().await;
            match &guard.health {
                HealthState::Degraded {
                    failed_fp,
                    source,
                    flake_path,
                    error,
                } if failed_fp == &fp_shell.merged_fp => {
                    let shell = guard.lkg.clone().or_else(|| guard.bootstrap_lkg.clone());
                    Some((shell, *source, flake_path.clone(), error.clone()))
                }
                _ => None,
            }
        };

        if let Some((maybe_shell, source, flake_path, last_err)) = degraded {
            if let Some(shell) = maybe_shell {
                let warning = format!(
                    "The {} ({}) failed to evaluate; running in last-known-good fallback shell until fixed. Last error:\n{}",
                    source.as_str(),
                    flake_path,
                    last_err
                );
                return self
                    .run_in_materialized_shell(
                        &shell,
                        &fp_shell.resolved.exec_cwd,
                        command,
                        Some(warning),
                        opts,
                    )
                    .await;
            }
            return Err(ExecError::EnvBuildFailed {
                source,
                flake_path,
                error: last_err,
                lkg_available: false,
            });
        }

        let mat = self
            .materialize_fingerprinted(&fp_shell, opts.cancel.clone())
            .await?;
        self.run_in_materialized_shell(&mat, &fp_shell.resolved.exec_cwd, command, None, opts)
            .await
    }

    fn env_snapshot(&self) -> EnvSnapshot {
        if let Ok(guard) = self.cached_snapshot.read() {
            if let Some(snap) = guard.as_ref() {
                return snap.clone();
            }
        }
        let resolved = self.resolve_shell(None);
        let snap = self.build_snapshot(&resolved);
        if let Ok(mut guard) = self.cached_snapshot.write() {
            *guard = Some(snap.clone());
        }
        snap
    }

    fn default_timeout_secs(&self) -> u64 {
        self.config.timeout
    }
}
