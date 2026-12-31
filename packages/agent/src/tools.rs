use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use mna_core::{
    CancellationToken, EnvHealth, RuntimeEvent, SessionStatus, ToolDefinition, ToolResult,
};
use mna_env::{Environment, ExecError, ExecOptions, OutputChunkCallback};
use mna_tools::{
    materialize_tool_bin_dir, read_submit_payload, resolve_tool_dispatcher, write_env_snapshot,
    CliToolRegistry, ENV_SNAPSHOT_FILE, ENV_SUBMIT_FILE, ENV_TOOLS_BIN_INTERNAL,
};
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
        reg.register(Arc::new(ShellTool::new()));
        reg
    }

    pub fn with_shell_dispatcher(exe: PathBuf) -> Self {
        let mut reg = Self::new();
        reg.register(Arc::new(ShellTool::with_dispatcher(exe)));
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

pub struct ShellTool {
    dispatcher_exe: Option<PathBuf>,
    cli_tools: Vec<&'static str>,
}

impl ShellTool {
    pub fn new() -> Self {
        Self {
            dispatcher_exe: resolve_tool_dispatcher(),
            cli_tools: CliToolRegistry::with_builtins().names(),
        }
    }

    pub fn with_dispatcher(exe: PathBuf) -> Self {
        Self {
            dispatcher_exe: Some(exe),
            cli_tools: CliToolRegistry::with_builtins().names(),
        }
    }

    fn prepare_control_env(
        &self,
        env: &dyn Environment,
    ) -> anyhow::Result<(tempfile::TempDir, PathBuf, BTreeMap<String, String>)> {
        let control_dir = tempfile::TempDir::new()?;
        let submit_file = control_dir.path().join("submit.json");
        let snapshot_file = control_dir.path().join("env_snapshot.json");
        write_env_snapshot(&snapshot_file, &env.env_snapshot())?;

        let mut extra_env = BTreeMap::new();
        extra_env.insert(
            ENV_SUBMIT_FILE.to_string(),
            submit_file.to_string_lossy().into_owned(),
        );
        extra_env.insert(
            ENV_SNAPSHOT_FILE.to_string(),
            snapshot_file.to_string_lossy().into_owned(),
        );

        if let Some(exe) = self.dispatcher_exe.as_deref().filter(|p| p.is_file()) {
            let bin_dir = control_dir.path().join("bin");
            materialize_tool_bin_dir(&bin_dir, exe, &self.cli_tools)?;
            extra_env.insert(
                ENV_TOOLS_BIN_INTERNAL.to_string(),
                bin_dir.to_string_lossy().into_owned(),
            );
        }

        Ok((control_dir, submit_file, extra_env))
    }
}

impl Default for ShellTool {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl Tool for ShellTool {
    fn definition(&self) -> ToolDefinition {
        let tool_list = self.cli_tools.join(", ");
        ToolDefinition {
            name: "shell".to_string(),
            description: format!(
                "Execute a single non-interactive command inside the merged Nix flake shell environment. \
                 All other agent tools ({tool_list}) are provided as Unix-style CLIs on PATH that support \
                 JSON input (stdin pipe or --json), JSON output (stdout), piping (|), and --help."
            ),
            parameters: json!({
                "type": "object",
                "properties": {
                    "command": {
                        "type": "string",
                        "description": "The shell command (or pipeline) to execute."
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
                    "Invalid arguments for `shell`: missing non-empty string field `command`.",
                ));
            }
        };

        let (_control_dir, submit_file, extra_env) =
            match self.prepare_control_env(ctx.env.as_ref()) {
                Ok(prepared) => prepared,
                Err(err) => return ToolExecution::Fatal(err),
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
            extra_env: Some(&extra_env),
        };

        match ctx.env.execute_streaming(&command, opts).await {
            Ok(out) => {
                let combined = out.combined_output();
                let body = truncate_output(&combined, ctx.max_output_chars);
                if out.returncode == 0 {
                    if let Ok(Some(payload)) = read_submit_payload(&submit_file) {
                        return ToolExecution::Finish {
                            status: payload.status,
                            summary: payload.summary,
                            result: ToolResult::shell_submitted(
                                body,
                                out.returncode,
                                out.env_warning,
                                out.truncated_stdout_bytes,
                                out.truncated_stderr_bytes,
                            ),
                        };
                    }
                }
                ToolExecution::Output(ToolResult::shell(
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
