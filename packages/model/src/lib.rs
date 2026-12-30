pub mod config;
pub mod deterministic;
pub mod genai_client;
pub mod types;

use std::sync::Arc;

use anyhow::{anyhow, Result};
use genai::adapter::AdapterKind;

pub use config::ModelConfig;
pub use deterministic::{DeterministicModel, DeterministicStep};
pub use genai_client::GenAiModel;
pub use types::{
    is_retryable_status, Model, ModelDelta, ModelDescriptor, ModelError, ModelRequest,
    ModelResponse,
};

pub fn create_model(mut config: ModelConfig) -> Result<Arc<dyn Model>> {
    if config.provider.trim().is_empty() {
        let adapter_kind = AdapterKind::from_model(&config.model_name).map_err(|e| {
            anyhow!(
                "failed to infer provider for model '{}': {e}",
                config.model_name
            )
        })?;
        config.provider = adapter_kind.as_lower_str().to_string();
        return Ok(Arc::new(GenAiModel::new(config, adapter_kind)?));
    }

    let provider = config.provider.trim().to_lowercase();
    match provider.as_str() {
        "openai_compatible" | "openai-compatible" => {
            Ok(Arc::new(GenAiModel::new(config, AdapterKind::OpenAI)?))
        }
        other => {
            let adapter_kind = AdapterKind::from_lower_str(other)
                .ok_or_else(|| anyhow!("unsupported model provider: {}", config.provider))?;
            Ok(Arc::new(GenAiModel::new(config, adapter_kind)?))
        }
    }
}
