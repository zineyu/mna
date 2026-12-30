use std::sync::Arc;

use async_trait::async_trait;
use mini_nix_agent_core::{
    CancellationToken, EnvHealth, RuntimeEvent, SessionStatus, ToolDefinition, ToolResult,
};
use mini_nix_agent_env::{Environment, ExecError, ExecOptions, OutputChunkCallback};
use serde_json::{json, Value};
use tokio::sync::mpsc::UnboundedSender;

use crate::context::truncate_output;
use crate::prompts;

pub struct ToolContext {
    pub call_id: String,
    pub env: Arc<dyn Environment>,
    pub max_output_chars: usize,
    pub remaining_wall_time_secs: Option<u64>,
    pub events: Option<UnboundedSender<RuntimeEvent>>,
    pub cancel: CancellationToken,
}

impl ToolContext {
    pub fn emit(&self, event: RuntimeEvent) {
        if let Some(tx) = &self.events {
            let _ = tx.send(event);
        }
    }
}

pub enum ToolExecution {
    Output(ToolResult),
    Finish {
        status: SessionStatus,
        summary: String,
        result: ToolResult,
    },
    Cancelled,
    Fatal(anyhow::Error),
}

#[async_trait]
pub trait Tool: Send + Sync {
    fn definition(&self) -> ToolDefinition;
    async fn execute(&self, ctx: &ToolContext, arguments: Value) -> ToolExecution;
}

#[derive(Clone, Default)]
pub struct ToolRegistry {
    tools: Vec<Arc<dyn Tool>>,
}

impl ToolRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_builtins() -> Self {
        let mut reg = Self::new();
        reg.register(Arc::new(BashTool));
        reg.register(Arc::new(SubmitTool));
        reg
    }

    pub fn register(&mut self, tool: Arc<dyn Tool>) {
        let name = tool.definition().name;
        if let Some(slot) = self.tools.iter_mut().find(|t| t.definition().name == name) {
            *slot = tool;
        } else {
            self.tools.push(tool);
        }
    }

    pub fn definitions(&self) -> Vec<ToolDefinition> {
        self.tools.iter().map(|t| t.definition()).collect()
    }

    pub fn get(&self, name: &str) -> Option<&Arc<dyn Tool>> {
        self.tools.iter().find(|t| t.definition().name == name)
    }

    pub fn names(&self) -> Vec<String> {
        self.tools.iter().map(|t| t.definition().name).collect()
    }
}

pub struct BashTool;

#[async_trait]
impl Tool for BashTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "bash".to_string(),
            description: "Execute a single non-interactive bash command inside the merged Nix flake shell environment.".to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "command": {
                        "type": "string",
                        "description": "The bash command to execute."
                    }
                },
                "required": ["command"]
            }),
        }
    }

    async fn execute(&self, ctx: &ToolContext, arguments: Value) -> ToolExecution {
        let command = match arguments.get("command").and_then(Value::as_str) {
            Some(cmd) if !cmd.trim().is_empty() => cmd.to_string(),
            _ => {
                return ToolExecution::Output(ToolResult::error(
                    "Invalid arguments for `bash`: missing non-empty string field `command`.",
                ));
            }
        };

        let events = ctx.events.clone();
        let call_id = ctx.call_id.clone();
        let chunk_cb: OutputChunkCallback = Arc::new(move |stream, chunk| {
            if let Some(tx) = &events {
                let _ = tx.send(RuntimeEvent::ToolOutputDelta {
                    call_id: call_id.clone(),
                    stream,
                    chunk: chunk.to_string(),
                });
            }
        });

        let timeout = ctx
            .remaining_wall_time_secs
            .map(|rem| rem.min(ctx.env.default_timeout_secs()).max(1));

        let opts = ExecOptions {
            cwd: None,
            timeout,
            on_chunk: Some(chunk_cb),
            cancel: Some(ctx.cancel.clone()),
        };

        match ctx.env.execute_streaming(&command, opts).await {
            Ok(out) => {
                let combined = out.combined_output();
                let body = truncate_output(&combined, ctx.max_output_chars);
                ToolExecution::Output(ToolResult::bash(
                    body,
                    out.returncode,
                    out.env_warning,
                    out.truncated_stdout_bytes,
                    out.truncated_stderr_bytes,
                ))
            }
            Err(ExecError::Timeout {
                command,
                timeout_secs,
                partial_output,
            }) => {
                let partial = truncate_output(&partial_output, ctx.max_output_chars);
                ToolExecution::Output(ToolResult::error(prompts::render_timeout_error(
                    &command,
                    timeout_secs,
                    &partial,
                )))
            }
            Err(ExecError::Cancelled { .. }) => ToolExecution::Cancelled,
            Err(ExecError::EnvBuildFailed {
                source,
                flake_path,
                error,
                lkg_available: true,
            }) => {
                ctx.emit(RuntimeEvent::EnvHealthChanged(EnvHealth::Degraded {
                    source,
                    flake_path: flake_path.clone(),
                    error: error.clone(),
                }));
                ToolExecution::Output(ToolResult::error(prompts::render_env_build_error(
                    source,
                    &flake_path,
                    &error,
                )))
            }
            Err(err) => ToolExecution::Fatal(err.into()),
        }
    }
}

pub struct SubmitTool;

#[async_trait]
impl Tool for SubmitTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "submit".to_string(),
            description: "Finish the task once all changes are complete and verified, returning a concise summary.".to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "summary": {
                        "type": "string",
                        "description": "Concise summary of changes made and verification performed."
                    }
                },
                "required": ["summary"]
            }),
        }
    }

    async fn execute(&self, _ctx: &ToolContext, arguments: Value) -> ToolExecution {
        let summary = arguments
            .get("summary")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        ToolExecution::Finish {
            status: SessionStatus::Submitted,
            summary,
            result: ToolResult::submit("Task submission accepted."),
        }
    }
}
