pub mod nix;
pub mod process;
pub mod project_shell;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

pub use nix::{
    percent_encode_uri_path, MaterializedShell, NixEnvironment, NixEnvironmentConfig,
    PreparedCommand, ResolvedNixShell,
};
pub use process::{
    combine_output, run_process_group, BoundedByteBuffer, ExecError, ExecOutput,
    OutputChunkCallback, OutputStream,
};
pub use project_shell::{
    default_agent_dir, detect_project_root, ensure_project_flake_file, fingerprint_128_hex,
    project_cache_dir, project_flake_dir, project_flake_path, project_slug_and_hash,
    DEFAULT_FLAKE_NIX,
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
        self.execute_streaming(command, cwd, timeout, None).await
    }

    async fn execute_streaming(
        &self,
        command: &str,
        cwd: Option<&str>,
        timeout: Option<u64>,
        on_chunk: Option<OutputChunkCallback>,
    ) -> Result<ExecOutput, ExecError>;

    fn env_info(&self) -> EnvInfo;
}
