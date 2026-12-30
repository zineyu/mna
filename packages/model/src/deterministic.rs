use anyhow::{anyhow, Result};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::{Message, Model, ModelResponse, ModelStats, ToolCall, ToolDefinition};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeterministicStep {
    pub content: String,
    #[serde(default)]
    pub tool_calls: Vec<ToolCall>,
}

impl DeterministicStep {
    pub fn text(content: impl Into<String>) -> Self {
        Self {
            content: content.into(),
            tool_calls: Vec::new(),
        }
    }

    pub fn tool_call(id: impl Into<String>, name: impl Into<String>, arguments: Value) -> Self {
        Self {
            content: String::new(),
            tool_calls: vec![ToolCall {
                id: id.into(),
                name: name.into(),
                arguments,
                thought_signatures: None,
            }],
        }
    }

    pub fn tool_calls(content: impl Into<String>, tool_calls: Vec<ToolCall>) -> Self {
        Self {
            content: content.into(),
            tool_calls,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeterministicModelConfig {
    pub model_name: String,
    #[serde(default)]
    pub outputs: Vec<String>,
    #[serde(default)]
    pub steps: Vec<DeterministicStep>,
    #[serde(default)]
    pub cost_per_call: f64,
}

impl Default for DeterministicModelConfig {
    fn default() -> Self {
        Self {
            model_name: "deterministic".to_string(),
            outputs: Vec::new(),
            steps: Vec::new(),
            cost_per_call: 0.0,
        }
    }
}

pub struct DeterministicModel {
    pub config: DeterministicModelConfig,
    pub n_calls: usize,
    pub cost: f64,
    pub recorded_messages: Vec<Vec<Message>>,
    pub recorded_tools: Vec<Vec<ToolDefinition>>,
}

impl DeterministicModel {
    pub fn new(config: DeterministicModelConfig) -> Self {
        Self {
            config,
            n_calls: 0,
            cost: 0.0,
            recorded_messages: Vec::new(),
            recorded_tools: Vec::new(),
        }
    }

    pub fn from_outputs(outputs: Vec<String>, cost_per_call: f64) -> Self {
        Self::new(DeterministicModelConfig {
            model_name: "deterministic".to_string(),
            outputs,
            steps: Vec::new(),
            cost_per_call,
        })
    }

    pub fn from_steps(steps: Vec<DeterministicStep>, cost_per_call: f64) -> Self {
        Self::new(DeterministicModelConfig {
            model_name: "deterministic".to_string(),
            outputs: Vec::new(),
            steps,
            cost_per_call,
        })
    }
}

#[async_trait]
impl Model for DeterministicModel {
    async fn query(
        &mut self,
        messages: &[Message],
        tools: &[ToolDefinition],
    ) -> Result<ModelResponse> {
        let step = if !self.config.steps.is_empty() {
            self.config
                .steps
                .get(self.n_calls)
                .cloned()
                .ok_or_else(|| anyhow!("DeterministicModel ran out of scripted steps"))?
        } else {
            let content = self
                .config
                .outputs
                .get(self.n_calls)
                .cloned()
                .ok_or_else(|| anyhow!("DeterministicModel ran out of scripted outputs"))?;
            DeterministicStep::text(content)
        };
        self.recorded_messages.push(messages.to_vec());
        self.recorded_tools.push(tools.to_vec());
        self.n_calls += 1;
        self.cost += self.config.cost_per_call;

        let mut extra = Map::new();
        extra.insert("cost".into(), json!(self.config.cost_per_call));
        extra.insert("model".into(), json!(self.config.model_name));
        Ok(ModelResponse {
            content: step.content,
            tool_calls: step.tool_calls,
            reasoning_content: None,
            thought_signatures: Vec::new(),
            extra,
        })
    }

    fn stats(&self) -> ModelStats {
        ModelStats {
            provider: "deterministic".to_string(),
            model_name: self.config.model_name.clone(),
            n_calls: self.n_calls,
            prompt_tokens: 0,
            cached_tokens: 0,
            completion_tokens: 0,
            cost: self.cost,
        }
    }

    fn restore_stats(&mut self, stats: &ModelStats) {
        self.n_calls = stats.n_calls;
        self.cost = stats.cost;
    }
}
