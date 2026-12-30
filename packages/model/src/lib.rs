pub mod anthropic;
pub mod deterministic;
pub mod openai;

use anyhow::{anyhow, Result};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

pub use anthropic::AnthropicModel;
pub use deterministic::DeterministicModel;
pub use openai::OpenAICompatibleModel;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Message {
    pub role: String,
    pub content: String,
    pub timestamp: f64,
    #[serde(flatten, default, skip_serializing_if = "Map::is_empty")]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Clone)]
pub struct ModelResponse {
    pub content: String,
    pub extra: Map<String, Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelStats {
    pub provider: String,
    pub model_name: String,
    pub n_calls: usize,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub cost: f64,
}

pub trait Model {
    fn query(&mut self, messages: &[Message]) -> Result<ModelResponse>;
    fn stats(&self) -> ModelStats;
}

pub fn compute_cost(
    prompt_tokens: u64,
    completion_tokens: u64,
    input_rate: f64,
    output_rate: f64,
) -> f64 {
    (prompt_tokens as f64 * input_rate + completion_tokens as f64 * output_rate) / 1_000_000.0
}

pub fn is_retryable_status(status: reqwest::StatusCode) -> bool {
    matches!(status.as_u16(), 429 | 500 | 502 | 503 | 504)
}

fn default_provider() -> String {
    "openai".to_string()
}

fn default_model_name() -> String {
    "gpt-4o".to_string()
}

fn default_timeout() -> u64 {
    120
}

fn default_max_retries() -> usize {
    3
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelConfig {
    #[serde(default = "default_provider")]
    pub provider: String,
    #[serde(default = "default_model_name")]
    pub model_name: String,
    #[serde(default)]
    pub temperature: f64,
    #[serde(default)]
    pub max_tokens: Option<u32>,
    #[serde(default = "default_timeout")]
    pub timeout: u64,
    #[serde(default = "default_max_retries")]
    pub max_retries: usize,
    #[serde(default)]
    pub input_cost_per_million: f64,
    #[serde(default)]
    pub output_cost_per_million: f64,
    #[serde(default)]
    pub base_url: Option<String>,
    #[serde(default)]
    pub api_key: Option<String>,
    #[serde(default)]
    pub api_key_env: Option<String>,
    #[serde(default)]
    pub outputs: Vec<String>,
    #[serde(default)]
    pub cost_per_call: f64,
    #[serde(default)]
    pub model_kwargs: Map<String, Value>,
}

impl Default for ModelConfig {
    fn default() -> Self {
        Self {
            provider: default_provider(),
            model_name: default_model_name(),
            temperature: 0.0,
            max_tokens: None,
            timeout: default_timeout(),
            max_retries: default_max_retries(),
            input_cost_per_million: 0.0,
            output_cost_per_million: 0.0,
            base_url: None,
            api_key: None,
            api_key_env: None,
            outputs: Vec::new(),
            cost_per_call: 0.0,
            model_kwargs: Map::new(),
        }
    }
}

pub fn create_model(mut config: ModelConfig) -> Result<Box<dyn Model>> {
    if config.provider.trim().is_empty() {
        config.provider = if config.model_name.to_lowercase().starts_with("claude") {
            "anthropic".to_string()
        } else {
            "openai".to_string()
        };
    }

    match config.provider.to_lowercase().as_str() {
        "openai" | "openai_compatible" | "openai-compatible" => {
            Ok(Box::new(OpenAICompatibleModel::new(config)?))
        }
        "anthropic" => Ok(Box::new(AnthropicModel::new(config)?)),
        "deterministic" => Ok(Box::new(DeterministicModel::new(config))),
        other => Err(anyhow!("unsupported model provider: {other}")),
    }
}
