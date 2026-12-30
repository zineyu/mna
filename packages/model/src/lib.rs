pub mod config;
pub mod deterministic;
pub mod genai_client;
pub mod types;

use anyhow::{anyhow, Result};
use genai::adapter::AdapterKind;

pub use config::ModelConfig;
pub use deterministic::{DeterministicModel, DeterministicModelConfig, DeterministicStep};
pub use genai_client::GenAiModel;
pub use types::{
    compute_cost, is_retryable_status, Message, Model, ModelResponse, ModelStats, Role, ToolCall,
    ToolDefinition,
};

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
