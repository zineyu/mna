use serde::{Deserialize, Serialize};

use crate::prompts;

fn default_action_regex() -> String {
    r"```bash\s*\n(.*?)\n```".to_string()
}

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

fn default_fold_min_chars() -> usize {
    600
}

fn default_fold_preview_chars() -> usize {
    200
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ActionMode {
    #[default]
    Auto,
    Tools,
    Text,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentConfig {
    #[serde(default)]
    pub system_template: String,
    #[serde(default)]
    pub instance_template: String,
    #[serde(default)]
    pub action_observation_template: String,
    #[serde(default)]
    pub format_error_template: String,
    #[serde(default)]
    pub timeout_template: String,
    #[serde(default)]
    pub env_error_template: String,
    #[serde(default = "default_action_regex")]
    pub action_regex: String,
    #[serde(default)]
    pub action_mode: ActionMode,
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
    #[serde(default = "default_fold_min_chars")]
    pub fold_min_chars: usize,
    #[serde(default = "default_fold_preview_chars")]
    pub fold_preview_chars: usize,
}

impl Default for AgentConfig {
    fn default() -> Self {
        Self {
            system_template: prompts::DEFAULT_SYSTEM_TEMPLATE.to_string(),
            instance_template: prompts::DEFAULT_INSTANCE_TEMPLATE.to_string(),
            action_observation_template: prompts::DEFAULT_ACTION_OBSERVATION_TEMPLATE.to_string(),
            format_error_template: prompts::DEFAULT_FORMAT_ERROR_TEMPLATE.to_string(),
            timeout_template: prompts::DEFAULT_TIMEOUT_TEMPLATE.to_string(),
            env_error_template: prompts::DEFAULT_ENV_ERROR_TEMPLATE.to_string(),
            action_regex: default_action_regex(),
            action_mode: ActionMode::Auto,
            step_limit: default_step_limit(),
            cost_limit: default_cost_limit(),
            wall_time_limit_seconds: 0.0,
            max_output_chars: default_max_output_chars(),
            keep_recent_observations: default_keep_recent_observations(),
            fold_min_chars: default_fold_min_chars(),
            fold_preview_chars: default_fold_preview_chars(),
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
