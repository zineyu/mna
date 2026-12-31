use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::metrics::TokenUsage;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolDefinition {
    pub name: String,
    pub description: String,
    pub parameters: Value,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thought_signatures: Option<Vec<String>>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ToolMetadata {
    #[serde(alias = "bash")]
    Shell {
        exit_code: i32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        env_warning: Option<String>,
        #[serde(default)]
        truncated_stdout_bytes: usize,
        #[serde(default)]
        truncated_stderr_bytes: usize,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        submitted: bool,
    },
    Generic {
        #[serde(default)]
        data: Value,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolResult {
    pub output: String,
    #[serde(default)]
    pub is_error: bool,
    pub metadata: ToolMetadata,
}

impl ToolResult {
    pub fn shell(
        output: impl Into<String>,
        exit_code: i32,
        env_warning: Option<String>,
        truncated_stdout_bytes: usize,
        truncated_stderr_bytes: usize,
    ) -> Self {
        Self {
            output: output.into(),
            is_error: exit_code != 0,
            metadata: ToolMetadata::Shell {
                exit_code,
                env_warning,
                truncated_stdout_bytes,
                truncated_stderr_bytes,
                submitted: false,
            },
        }
    }

    pub fn shell_submitted(
        output: impl Into<String>,
        exit_code: i32,
        env_warning: Option<String>,
        truncated_stdout_bytes: usize,
        truncated_stderr_bytes: usize,
    ) -> Self {
        Self {
            output: output.into(),
            is_error: exit_code != 0,
            metadata: ToolMetadata::Shell {
                exit_code,
                env_warning,
                truncated_stdout_bytes,
                truncated_stderr_bytes,
                submitted: true,
            },
        }
    }

    pub fn ok(output: impl Into<String>) -> Self {
        Self {
            output: output.into(),
            is_error: false,
            metadata: ToolMetadata::Generic { data: Value::Null },
        }
    }

    pub fn error(output: impl Into<String>) -> Self {
        Self {
            output: output.into(),
            is_error: true,
            metadata: ToolMetadata::Generic { data: Value::Null },
        }
    }

    pub fn format_for_llm(&self) -> String {
        match &self.metadata {
            ToolMetadata::Shell {
                exit_code,
                env_warning,
                ..
            } => {
                let body = if let Some(warn) = env_warning {
                    format!("[Environment Warning]\n{warn}\n\n{}", self.output)
                } else {
                    self.output.clone()
                };
                format!("<returncode>{exit_code}</returncode>\n<output>\n{body}\n</output>\n")
            }
            ToolMetadata::Generic { .. } => self.output.clone(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "role", rename_all = "snake_case")]
pub enum Message {
    System {
        content: String,
        timestamp: f64,
    },
    User {
        content: String,
        timestamp: f64,
    },
    Assistant {
        content: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reasoning: Option<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        thought_signatures: Vec<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        tool_calls: Vec<ToolCall>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        usage: Option<TokenUsage>,
        timestamp: f64,
    },
    Tool {
        call_id: String,
        tool_name: String,
        result: ToolResult,
        timestamp: f64,
    },
}

impl Message {
    pub fn system(content: impl Into<String>, timestamp: f64) -> Self {
        Self::System {
            content: content.into(),
            timestamp,
        }
    }

    pub fn user(content: impl Into<String>, timestamp: f64) -> Self {
        Self::User {
            content: content.into(),
            timestamp,
        }
    }

    pub fn assistant(
        content: impl Into<String>,
        reasoning: Option<String>,
        thought_signatures: Vec<String>,
        tool_calls: Vec<ToolCall>,
        usage: Option<TokenUsage>,
        timestamp: f64,
    ) -> Self {
        Self::Assistant {
            content: content.into(),
            reasoning,
            thought_signatures,
            tool_calls,
            usage,
            timestamp,
        }
    }

    pub fn tool(
        call_id: impl Into<String>,
        tool_name: impl Into<String>,
        result: ToolResult,
        timestamp: f64,
    ) -> Self {
        Self::Tool {
            call_id: call_id.into(),
            tool_name: tool_name.into(),
            result,
            timestamp,
        }
    }

    pub fn role_str(&self) -> &'static str {
        match self {
            Self::System { .. } => "system",
            Self::User { .. } => "user",
            Self::Assistant { .. } => "assistant",
            Self::Tool { .. } => "tool",
        }
    }

    pub fn timestamp(&self) -> f64 {
        match self {
            Self::System { timestamp, .. }
            | Self::User { timestamp, .. }
            | Self::Assistant { timestamp, .. }
            | Self::Tool { timestamp, .. } => *timestamp,
        }
    }
}
