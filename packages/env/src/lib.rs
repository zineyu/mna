pub mod cache;
pub mod dev_env;
pub mod flake;
pub mod host_env;
pub mod nix;
pub mod process;

use async_trait::async_trait;

pub use mini_nix_agent_core::{
    CancellationToken, EnvHealth, EnvSnapshot, FlakeSource, OutputStream,
};

pub use cache::{
    clean_cache_dir, collect_flake_files, collect_project_flake_files, compute_agent_fingerprint,
    compute_merged_fingerprint, compute_project_fingerprint, MaterializedShell,
};
pub use dev_env::{
    extract_bash_bin, merge_dev_envs, render_dev_env_script, shell_single_quote,
    validate_dev_env_json_store_paths, DevEnvJson, DevEnvVar,
};
pub use flake::{
    build_flake_shell_expr, default_agent_dir, detect_project_root, detect_project_root_async,
    ensure_project_flake_file, fingerprint_128_hex, is_git_tracked, is_git_tracked_async,
    nix_string_literal, percent_encode_uri_path, project_cache_dir, project_flake_dir,
    project_flake_path, project_slug_and_hash, resolve_local_flake_uri_async, ResolvedNixShell,
    AGENT_FLAKE_DIR_NAME, DEFAULT_FLAKE_NIX,
};
pub use host_env::{
    default_keep_env, default_scrub_patterns, filter_host_env, glob_match, platform_info, HostEnv,
};
pub use nix::{NixEnvironment, NixEnvironmentConfig, PreparedCommand, WRAPPER_SCRIPT};
pub use process::{
    combine_output, run_process_group, BoundedByteBuffer, ExecError, ExecOptions, ExecOutput,
    OutputChunkCallback, ProcessOptions,
};

#[async_trait]
pub trait Environment: Send + Sync {
    async fn execute(
        &self,
        command: &str,
        cwd: Option<&str>,
        timeout: Option<u64>,
    ) -> Result<ExecOutput, ExecError> {
        self.execute_streaming(
            command,
            ExecOptions {
                cwd,
                timeout,
                ..Default::default()
            },
        )
        .await
    }

    async fn execute_streaming(
        &self,
        command: &str,
        opts: ExecOptions<'_>,
    ) -> Result<ExecOutput, ExecError>;

    fn env_snapshot(&self) -> EnvSnapshot;

    fn default_timeout_secs(&self) -> u64 {
        60
    }
}
