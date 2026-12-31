use std::io::{self, Write};

use owo_colors::OwoColorize;
use serde_json::Value;
use tokio::sync::mpsc::UnboundedReceiver;

use crate::cli::OutputFormat;
use crate::core::{EnvHealth, OutputStream, RuntimeEvent, ToolMetadata};

pub struct CliEventRenderer {
    format: OutputFormat,
}

impl CliEventRenderer {
    pub fn new(format: OutputFormat) -> Self {
        Self { format }
    }

    pub async fn run(self, mut rx: UnboundedReceiver<RuntimeEvent>) {
        let mut assistant_streamed = false;
        let mut tool_streamed = false;

        while let Some(event) = rx.recv().await {
            if self.format == OutputFormat::Jsonl {
                if let Ok(line) = serde_json::to_string(&event) {
                    let mut out = io::stdout().lock();
                    let _ = writeln!(out, "{line}");
                    let _ = out.flush();
                }
                continue;
            }
            let color = self.format == OutputFormat::Pretty;
            handle_text_event(&event, color, &mut assistant_streamed, &mut tool_streamed);
        }
    }
}

fn emit_assistant(event: &RuntimeEvent, color: bool, assistant_streamed: &mut bool) -> bool {
    match event {
        RuntimeEvent::AssistantTextDelta(chunk) => {
            if !*assistant_streamed {
                if color {
                    println!("{}", "--- Agent ---".cyan().bold());
                } else {
                    println!("--- Agent ---");
                }
                *assistant_streamed = true;
            }
            let mut out = io::stdout().lock();
            let _ = out.write_all(chunk.as_bytes());
            let _ = out.flush();
            true
        }
        RuntimeEvent::AssistantMessage { content, .. } => {
            let did_stream = std::mem::replace(assistant_streamed, false);
            if did_stream {
                println!();
            } else if !content.is_empty() {
                if color {
                    println!("{}", "--- Agent ---".cyan().bold());
                } else {
                    println!("--- Agent ---");
                }
                println!("{content}");
            }
            true
        }
        _ => false,
    }
}

fn emit_tool(event: &RuntimeEvent, color: bool, tool_streamed: &mut bool) -> bool {
    match event {
        RuntimeEvent::ToolCallStarted {
            tool_name,
            arguments,
            ..
        } => {
            *tool_streamed = false;
            let header = if tool_name == "shell" || tool_name == "bash" {
                let cmd = arguments
                    .get("command")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let first_line = cmd.lines().next().unwrap_or(cmd);
                format!("--- $ {first_line} ---")
            } else {
                format!("--- tool: {tool_name} ---")
            };
            if color {
                println!("{}", header.dimmed());
            } else {
                println!("{header}");
            }
            true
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
            true
        }
        RuntimeEvent::ToolCallFinished { result, .. } => {
            let did_stream = std::mem::replace(tool_streamed, false);
            if let ToolMetadata::Shell {
                exit_code,
                env_warning,
                ..
            } = &result.metadata
            {
                if let Some(warning) = env_warning {
                    if color {
                        println!("{} {}", "Warning:".yellow().bold(), warning);
                    } else {
                        println!("Warning: {warning}");
                    }
                }
                if !did_stream {
                    let body = result.output.trim_end();
                    if body.is_empty() {
                        if color {
                            println!("{}", "<no output>".dimmed());
                        } else {
                            println!("<no output>");
                        }
                    } else {
                        println!("{body}");
                    }
                }
                let footer = format!("--- Nix Shell (rc={exit_code}) ---");
                if color {
                    if *exit_code == 0 {
                        println!("{}", footer.green().bold());
                    } else {
                        println!("{}", footer.red().bold());
                    }
                } else {
                    println!("{footer}");
                }
            } else if result.is_error && !result.output.is_empty() {
                if color {
                    println!("{} {}", "Error:".red().bold(), result.output);
                } else {
                    println!("Error: {}", result.output);
                }
            }
            true
        }
        _ => false,
    }
}

fn handle_text_event(
    event: &RuntimeEvent,
    color: bool,
    assistant_streamed: &mut bool,
    tool_streamed: &mut bool,
) {
    if emit_assistant(event, color, assistant_streamed) || emit_tool(event, color, tool_streamed) {
        return;
    }
    match event {
        RuntimeEvent::ModelRetrying {
            attempt,
            delay_ms,
            reason,
        } => {
            let msg =
                format!("(retrying model request attempt {attempt} in {delay_ms}ms: {reason})");
            if color {
                println!("{}", msg.yellow());
            } else {
                println!("{msg}");
            }
        }
        RuntimeEvent::EnvHealthChanged(EnvHealth::Degraded { error, .. }) => {
            if color {
                println!("{}", "--- Nix Environment Build Failed ---".red().bold());
            } else {
                println!("--- Nix Environment Build Failed ---");
            }
            println!("{error}");
        }
        RuntimeEvent::Warning(msg) => {
            if color {
                println!("{} {}", "Warning:".yellow().bold(), msg);
            } else {
                println!("Warning: {msg}");
            }
        }
        _ => {}
    }
}
