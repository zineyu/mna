use serde::Serialize;
use serde_json::Value;

use crate::env::{EnvHealth, OutputStream};
use crate::message::{ToolCall, ToolResult};
use crate::metrics::SessionMetrics;
use crate::session::SessionStatus;

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum RuntimeEvent {
    TurnStarted,
    ModelRequestStarted {
        attempt: usize,
    },
    ModelRetrying {
        attempt: usize,
        delay_ms: u64,
        reason: String,
    },
    AssistantTextDelta(String),
    AssistantReasoningDelta(String),
    AssistantMessage {
        content: String,
        reasoning: Option<String>,
        tool_calls: Vec<ToolCall>,
    },
    ToolCallStarted {
        call_id: String,
        tool_name: String,
        arguments: Value,
    },
    ToolOutputDelta {
        call_id: String,
        stream: OutputStream,
        chunk: String,
    },
    ToolCallFinished {
        call_id: String,
        tool_name: String,
        result: ToolResult,
    },
    EnvHealthChanged(EnvHealth),
    MetricsUpdated(SessionMetrics),
    Warning(String),
    TurnFinished {
        status: SessionStatus,
        summary: String,
    },
}
