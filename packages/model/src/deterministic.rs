use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

use async_trait::async_trait;
use mini_nix_agent_core::{CancellationToken, Message, TokenUsage, ToolCall, ToolDefinition};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::mpsc::UnboundedSender;

use crate::{Model, ModelDelta, ModelDescriptor, ModelError, ModelRequest, ModelResponse};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DeterministicStep {
    pub content: String,
    #[serde(default)]
    pub reasoning: Option<String>,
    #[serde(default)]
    pub tool_calls: Vec<ToolCall>,
    #[serde(default)]
    pub usage: TokenUsage,
}

impl DeterministicStep {
    pub fn text(content: impl Into<String>) -> Self {
        Self {
            content: content.into(),
            ..Default::default()
        }
    }

    pub fn tool_call(id: impl Into<String>, name: impl Into<String>, arguments: Value) -> Self {
        Self {
            tool_calls: vec![ToolCall {
                id: id.into(),
                name: name.into(),
                arguments,
                thought_signatures: None,
            }],
            ..Default::default()
        }
    }

    pub fn tool_calls(content: impl Into<String>, tool_calls: Vec<ToolCall>) -> Self {
        Self {
            content: content.into(),
            tool_calls,
            ..Default::default()
        }
    }

    #[must_use]
    pub fn with_usage(mut self, usage: TokenUsage) -> Self {
        self.usage = usage;
        self
    }

    #[must_use]
    pub fn with_reasoning(mut self, reasoning: impl Into<String>) -> Self {
        self.reasoning = Some(reasoning.into());
        self
    }
}

pub struct DeterministicModel {
    descriptor: ModelDescriptor,
    steps: Vec<DeterministicStep>,
    call_idx: AtomicUsize,
    recorded_messages: Mutex<Vec<Vec<Message>>>,
    recorded_tools: Mutex<Vec<Vec<ToolDefinition>>>,
}

impl DeterministicModel {
    pub fn from_steps(steps: Vec<DeterministicStep>) -> Self {
        Self {
            descriptor: ModelDescriptor {
                provider: "deterministic".to_string(),
                model_name: "deterministic".to_string(),
            },
            steps,
            call_idx: AtomicUsize::new(0),
            recorded_messages: Mutex::new(Vec::new()),
            recorded_tools: Mutex::new(Vec::new()),
        }
    }

    pub fn from_outputs(outputs: Vec<String>) -> Self {
        Self::from_steps(outputs.into_iter().map(DeterministicStep::text).collect())
    }

    pub fn call_count(&self) -> usize {
        self.call_idx.load(Ordering::Relaxed)
    }

    pub fn recorded_messages(&self) -> Vec<Vec<Message>> {
        self.recorded_messages
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default()
    }

    pub fn recorded_tools(&self) -> Vec<Vec<ToolDefinition>> {
        self.recorded_tools
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default()
    }
}

#[async_trait]
impl Model for DeterministicModel {
    fn descriptor(&self) -> &ModelDescriptor {
        &self.descriptor
    }

    async fn generate(
        &self,
        request: &ModelRequest<'_>,
        delta_tx: Option<&UnboundedSender<ModelDelta>>,
        cancel: CancellationToken,
    ) -> Result<ModelResponse, ModelError> {
        if cancel.is_cancelled() {
            return Err(ModelError::Cancelled);
        }
        let idx = self.call_idx.fetch_add(1, Ordering::Relaxed);
        let step = self
            .steps
            .get(idx)
            .cloned()
            .ok_or_else(|| ModelError::Request("DeterministicModel ran out of steps".into()))?;

        if let Ok(mut msgs) = self.recorded_messages.lock() {
            msgs.push(request.messages.to_vec());
        }
        if let Ok(mut tools) = self.recorded_tools.lock() {
            tools.push(request.tools.to_vec());
        }

        if let Some(tx) = delta_tx {
            let _ = tx.send(ModelDelta::RequestStarted { attempt: 1 });
            if let Some(reasoning) = &step.reasoning {
                let _ = tx.send(ModelDelta::Reasoning(reasoning.clone()));
            }
            if !step.content.is_empty() {
                let _ = tx.send(ModelDelta::Text(step.content.clone()));
            }
        }

        Ok(ModelResponse {
            content: step.content,
            reasoning: step.reasoning,
            thought_signatures: Vec::new(),
            tool_calls: step.tool_calls,
            usage: step.usage,
        })
    }
}
