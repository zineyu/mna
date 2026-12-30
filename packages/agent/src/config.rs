use serde::{Deserialize, Serialize};

fn default_step_limit() -> usize {
    30
}

fn default_cost_limit() -> f64 {
    3.0
}

fn default_max_output_chars() -> usize {
    12_000
}

fn default_keep_recent_observations() -> usize {
    6
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentConfig {
    #[serde(default = "default_step_limit")]
    pub step_limit: usize,
    #[serde(default = "default_cost_limit")]
    pub cost_limit: f64,
    #[serde(default)]
    pub wall_time_limit_seconds: f64,
    #[serde(default = "default_max_output_chars")]
    pub max_output_chars: usize,
    #[serde(default = "default_keep_recent_observations")]
    pub keep_recent_observations: usize,
}

impl Default for AgentConfig {
    fn default() -> Self {
        Self {
            step_limit: default_step_limit(),
            cost_limit: default_cost_limit(),
            wall_time_limit_seconds: 0.0,
            max_output_chars: default_max_output_chars(),
            keep_recent_observations: default_keep_recent_observations(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ExitStatus {
    Submitted,
    LimitsExceeded,
    UserExited,
    Error,
}

impl ExitStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Submitted => "Submitted",
            Self::LimitsExceeded => "LimitsExceeded",
            Self::UserExited => "UserExited",
            Self::Error => "Error",
        }
    }
}

#[derive(Debug, Clone)]
pub struct AgentRunResult {
    pub exit_status: ExitStatus,
    pub result: String,
}

pub enum StepError {
    NonTerminating(String),
    Terminating(ExitStatus, String),
    Fatal(anyhow::Error),
}
