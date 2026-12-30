use mini_nix_agent_core::CostRates;
use serde::{Deserialize, Serialize};

fn default_max_steps() -> usize {
    30
}

#[allow(clippy::unnecessary_wraps)]
fn default_max_cost_usd() -> Option<f64> {
    Some(3.0)
}

fn default_max_output_chars() -> usize {
    12_000
}

fn default_keep_recent_tool_results() -> usize {
    6
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TurnBudget {
    #[serde(default = "default_max_steps")]
    pub max_steps: usize,
    #[serde(default)]
    pub wall_time_limit_secs: Option<u64>,
}

impl Default for TurnBudget {
    fn default() -> Self {
        Self {
            max_steps: default_max_steps(),
            wall_time_limit_secs: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionBudget {
    #[serde(default = "default_max_cost_usd")]
    pub max_cost_usd: Option<f64>,
}

impl Default for SessionBudget {
    fn default() -> Self {
        Self {
            max_cost_usd: default_max_cost_usd(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContextConfig {
    #[serde(default = "default_max_output_chars")]
    pub max_output_chars: usize,
    #[serde(default)]
    pub max_context_tokens: Option<u64>,
    #[serde(default = "default_keep_recent_tool_results")]
    pub keep_recent_tool_results: usize,
}

impl Default for ContextConfig {
    fn default() -> Self {
        Self {
            max_output_chars: default_max_output_chars(),
            max_context_tokens: None,
            keep_recent_tool_results: default_keep_recent_tool_results(),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AgentConfig {
    #[serde(default)]
    pub turn_budget: TurnBudget,
    #[serde(default)]
    pub session_budget: SessionBudget,
    #[serde(default)]
    pub context: ContextConfig,
    #[serde(default)]
    pub cost_rates: Option<CostRates>,
}
