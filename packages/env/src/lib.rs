pub mod cache;
pub mod dev_env;
pub mod flake;
pub mod host_env;
pub mod nix;
pub mod process;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

pub use cache::{
    collect_flake_files, compute_agent_fingerprint, compute_merged_fingerprint,
    compute_project_fingerprint, MaterializedShell,
};
pub use dev_env::{
    extract_bash_bin, merge_dev_envs, render_dev_env_script, shell_single_quote,
    validate_dev_env_json_store_paths, DevEnvJson, DevEnvVar,
};
pub use flake::{
    build_flake_shell_expr, default_agent_dir, detect_project_root, ensure_project_flake_file,
    fingerprint_128_hex, nix_string_literal, percent_encode_uri_path, project_cache_dir,
    project_flake_dir, project_flake_path, project_slug_and_hash, ResolvedNixShell,
    AGENT_FLAKE_DIR_NAME, DEFAULT_FLAKE_NIX,
};
pub use host_env::{
    default_keep_env, default_scrub_patterns, filter_host_env, glob_match, platform_info,
};
pub use nix::{NixEnvironment, NixEnvironmentConfig, PreparedCommand, WRAPPER_SCRIPT};
pub use process::{
    combine_output, run_process_group, BoundedByteBuffer, ExecError, ExecOptions, ExecOutput,
    FlakeSource, OutputChunkCallback, OutputStream, ProcessOptions,
};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnvInfo {
    pub cwd: String,
    pub project_root: String,
    pub is_git_project: bool,
    pub agent_flake_nix: String,
    pub project_flake_uri: String,
    pub devshell_attr: String,
    pub nix_pure: bool,
    pub env_type: String,
    pub system: String,
    pub release: String,
    pub machine: String,
}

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

    fn env_info(&self) -> EnvInfo;
}
