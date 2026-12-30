use std::io::{self, Write};

use owo_colors::OwoColorize;
use serde_json::Value;
use tokio::sync::mpsc::UnboundedReceiver;

use crate::core::{EnvHealth, OutputStream, RuntimeEvent, ToolMetadata};

pub struct CliEventRenderer {
    interactive: bool,
}

impl CliEventRenderer {
    pub fn new(interactive: bool) -> Self {
        Self { interactive }
    }

    pub async fn run(self, mut rx: UnboundedReceiver<RuntimeEvent>) {
        let mut assistant_streamed = false;
        let mut tool_streamed = false;

        while let Some(event) = rx.recv().await {
            if !self.interactive {
                continue;
            }
            handle_event(&event, &mut assistant_streamed, &mut tool_streamed);
        }
    }
}

#[allow(clippy::too_many_lines)]
fn handle_event(event: &RuntimeEvent, assistant_streamed: &mut bool, tool_streamed: &mut bool) {
    match event {
        RuntimeEvent::AssistantTextDelta(chunk) => {
            if !*assistant_streamed {
                println!("{}", "--- Agent ---".cyan().bold());
                *assistant_streamed = true;
            }
            let mut out = io::stdout().lock();
            let _ = out.write_all(chunk.as_bytes());
            let _ = out.flush();
        }
        RuntimeEvent::AssistantMessage { content, .. } => {
            let did_stream = std::mem::replace(assistant_streamed, false);
            if did_stream {
                println!();
            } else if !content.is_empty() {
                println!("{}", "--- Agent ---".cyan().bold());
                println!("{content}");
            }
        }
        RuntimeEvent::ModelRetrying {
            attempt,
            delay_ms,
            reason,
        } => {
            println!(
                "{}",
                format!("(retrying model request attempt {attempt} in {delay_ms}ms: {reason})")
                    .yellow()
            );
        }
        RuntimeEvent::ToolCallStarted {
            tool_name,
            arguments,
            ..
        } => {
            *tool_streamed = false;
            if tool_name == "bash" {
                let cmd = arguments
                    .get("command")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let first_line = cmd.lines().next().unwrap_or(cmd);
                println!("{}", format!("--- $ {first_line} ---").dimmed());
            } else {
                println!("{}", format!("--- tool: {tool_name} ---").dimmed());
            }
        }
        RuntimeEvent::ToolOutputDelta { stream, chunk, .. } => {
            *tool_streamed = true;
            match stream {
                OutputStream::Stdout => {
                    let mut out = io::stdout().lock();
                    let _ = out.write_all(chunk.as_bytes());
                    let _ = out.flush();
                }
                OutputStream::Stderr => {
                    let mut err = io::stderr().lock();
                    let _ = err.write_all(chunk.as_bytes());
                    let _ = err.flush();
                }
            }
        }
        RuntimeEvent::ToolCallFinished { result, .. } => {
            let did_stream = std::mem::replace(tool_streamed, false);
            if let ToolMetadata::Bash {
                exit_code,
                env_warning,
                ..
            } = &result.metadata
            {
                if let Some(warning) = env_warning {
                    println!("{} {}", "Warning:".yellow().bold(), warning);
                }
                if !did_stream {
                    let body = result.output.trim_end();
                    if body.is_empty() {
                        println!("{}", "<no output>".dimmed());
                    } else {
                        println!("{body}");
                    }
                }
                let footer = format!("--- Nix Shell (rc={exit_code}) ---");
                if *exit_code == 0 {
                    println!("{}", footer.green().bold());
                } else {
                    println!("{}", footer.red().bold());
                }
            } else if result.is_error && !result.output.is_empty() {
                println!("{} {}", "Error:".red().bold(), result.output);
            }
        }
        RuntimeEvent::EnvHealthChanged(EnvHealth::Degraded { error, .. }) => {
            println!("{}", "--- Nix Environment Build Failed ---".red().bold());
            println!("{error}");
        }
        RuntimeEvent::Warning(msg) => {
            println!("{} {}", "Warning:".yellow().bold(), msg);
        }
        RuntimeEvent::TurnStarted
        | RuntimeEvent::ModelRequestStarted { .. }
        | RuntimeEvent::AssistantReasoningDelta(_)
        | RuntimeEvent::EnvHealthChanged(EnvHealth::Healthy | EnvHealth::Materializing)
        | RuntimeEvent::MetricsUpdated(_)
        | RuntimeEvent::TurnFinished { .. } => {}
    }
}
