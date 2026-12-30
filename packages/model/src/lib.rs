pub mod deterministic;
pub mod genai_model;

use anyhow::{anyhow, Result};
use async_trait::async_trait;
use genai::adapter::AdapterKind;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

pub use deterministic::{DeterministicModel, DeterministicModelConfig};
pub use genai_model::GenAiModel;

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

#[async_trait]
pub trait Model: Send {
    async fn query(&mut self, messages: &[Message]) -> Result<ModelResponse>;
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

pub fn is_retryable_status(status: u16) -> bool {
    matches!(status, 429 | 500 | 502 | 503 | 504)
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
    pub temperature: Option<f64>,
    #[serde(default)]
    pub top_p: Option<f64>,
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
}

impl Default for ModelConfig {
    fn default() -> Self {
        Self {
            provider: default_provider(),
            model_name: default_model_name(),
            temperature: None,
            top_p: None,
            max_tokens: None,
            timeout: default_timeout(),
            max_retries: default_max_retries(),
            input_cost_per_million: 0.0,
            output_cost_per_million: 0.0,
            base_url: None,
            api_key: None,
            api_key_env: None,
        }
    }
}

pub fn create_model(mut config: ModelConfig) -> Result<Box<dyn Model>> {
    if config.provider.trim().is_empty() {
        let adapter_kind = AdapterKind::from_model(&config.model_name).map_err(|e| {
            anyhow!(
                "failed to infer provider for model '{}': {e}",
                config.model_name
            )
        })?;
        config.provider = adapter_kind.as_lower_str().to_string();
        return Ok(Box::new(GenAiModel::new(config, adapter_kind)?));
    }

    let provider = config.provider.trim().to_lowercase();
    match provider.as_str() {
        "deterministic" => Ok(Box::new(DeterministicModel::from_outputs(vec![], 0.0))),
        "openai_compatible" | "openai-compatible" => {
            Ok(Box::new(GenAiModel::new(config, AdapterKind::OpenAI)?))
        }
        other => {
            let adapter_kind = AdapterKind::from_lower_str(other)
                .ok_or_else(|| anyhow!("unsupported model provider: {}", config.provider))?;
            Ok(Box::new(GenAiModel::new(config, adapter_kind)?))
        }
    }
}
