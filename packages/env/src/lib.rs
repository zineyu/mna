pub mod nix;
pub mod process;
pub mod project_shell;

use serde_json::{Map, Value};

pub use nix::{NixEnvironment, NixEnvironmentConfig, PreparedCommand, ResolvedNixShell};
pub use process::{run_process_group, ExecError, ExecOutput};
pub use project_shell::{
    default_agent_dir, detect_project_root, ensure_project_flake_file, project_flake_dir,
    project_flake_path, project_slug_and_hash, DEFAULT_FLAKE_NIX,
};

pub trait Environment: Send + Sync {
    fn execute(
        &self,
        command: &str,
        cwd: Option<&str>,
        timeout: Option<u64>,
    ) -> Result<ExecOutput, ExecError>;

    fn template_vars(&self) -> Map<String, Value>;
}
