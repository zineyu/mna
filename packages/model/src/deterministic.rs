use anyhow::{anyhow, Result};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map};

use crate::{Message, Model, ModelResponse, ModelStats};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeterministicModelConfig {
    pub model_name: String,
    pub outputs: Vec<String>,
    pub cost_per_call: f64,
}

impl Default for DeterministicModelConfig {
    fn default() -> Self {
        Self {
            model_name: "deterministic".to_string(),
            outputs: Vec::new(),
            cost_per_call: 0.0,
        }
    }
}

pub struct DeterministicModel {
    pub config: DeterministicModelConfig,
    pub n_calls: usize,
    pub cost: f64,
    pub recorded_messages: Vec<Vec<Message>>,
}

impl DeterministicModel {
    pub fn new(config: DeterministicModelConfig) -> Self {
        Self {
            config,
            n_calls: 0,
            cost: 0.0,
            recorded_messages: Vec::new(),
        }
    }

    pub fn from_outputs(outputs: Vec<String>, cost_per_call: f64) -> Self {
        Self::new(DeterministicModelConfig {
            model_name: "deterministic".to_string(),
            outputs,
            cost_per_call,
        })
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
            provider: "deterministic".to_string(),
            model_name: self.config.model_name.clone(),
            n_calls: self.n_calls,
            prompt_tokens: 0,
            completion_tokens: 0,
            cost: self.cost,
        }
    }
}
