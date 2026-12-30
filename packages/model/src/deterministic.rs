use anyhow::{anyhow, Result};
use async_trait::async_trait;
use serde_json::{json, Map};

use crate::{Message, Model, ModelConfig, ModelResponse, ModelStats};

pub struct DeterministicModel {
    pub config: ModelConfig,
    pub n_calls: usize,
    pub cost: f64,
    pub recorded_messages: Vec<Vec<Message>>,
}

impl DeterministicModel {
    pub fn new(config: ModelConfig) -> Self {
        Self {
            config,
            n_calls: 0,
            cost: 0.0,
            recorded_messages: Vec::new(),
        }
    }
}

#[async_trait]
impl Model for DeterministicModel {
    async fn query(&mut self, messages: &[Message]) -> Result<ModelResponse> {
        let content = self
            .config
            .outputs
            .get(self.n_calls)
            .cloned()
            .ok_or_else(|| anyhow!("DeterministicModel ran out of scripted outputs"))?;
        self.recorded_messages.push(messages.to_vec());
        self.n_calls += 1;
        self.cost += self.config.cost_per_call;

        let mut extra = Map::new();
        extra.insert("cost".into(), json!(self.config.cost_per_call));
        extra.insert("model".into(), json!(self.config.model_name));
        Ok(ModelResponse { content, extra })
    }

    fn stats(&self) -> ModelStats {
        ModelStats {
            provider: self.config.provider.clone(),
            model_name: self.config.model_name.clone(),
            n_calls: self.n_calls,
            prompt_tokens: 0,
            completion_tokens: 0,
            cost: self.cost,
        }
    }
}
