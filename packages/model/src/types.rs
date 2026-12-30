use async_trait::async_trait;
use mini_nix_agent_core::{CancellationToken, Message, TokenUsage, ToolCall, ToolDefinition};
use tokio::sync::mpsc::UnboundedSender;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelDescriptor {
    pub provider: String,
    pub model_name: String,
}

pub struct ModelRequest<'a> {
    pub messages: &'a [Message],
    pub tools: &'a [ToolDefinition],
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModelDelta {
    RequestStarted {
        attempt: usize,
    },
    Retrying {
        attempt: usize,
        delay_ms: u64,
        reason: String,
    },
    Text(String),
    Reasoning(String),
}

#[derive(Debug, Clone)]
pub struct ModelResponse {
    pub content: String,
    pub reasoning: Option<String>,
    pub thought_signatures: Vec<String>,
    pub tool_calls: Vec<ToolCall>,
    pub usage: TokenUsage,
}

#[derive(Debug, thiserror::Error)]
pub enum ModelError {
    #[error("model request cancelled")]
    Cancelled,
    #[error("model request failed: {0}")]
    Request(String),
}

#[async_trait]
pub trait Model: Send + Sync {
    fn descriptor(&self) -> &ModelDescriptor;

    async fn generate(
        &self,
        request: &ModelRequest<'_>,
        delta_tx: Option<&UnboundedSender<ModelDelta>>,
        cancel: CancellationToken,
    ) -> Result<ModelResponse, ModelError>;
}

pub fn is_retryable_status(status: u16) -> bool {
    matches!(status, 408 | 429 | 500 | 502 | 503 | 504)
}
