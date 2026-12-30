use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FlakeSource {
    Agent,
    Project,
}

impl FlakeSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Agent => "dedicated agent flake",
            Self::Project => "project flake",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutputStream {
    Stdout,
    Stderr,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum EnvHealth {
    Healthy,
    Materializing,
    Degraded {
        source: FlakeSource,
        flake_path: String,
        error: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct EnvSnapshot {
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
