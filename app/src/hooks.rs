use std::io::{self, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use owo_colors::OwoColorize;

use crate::agent::{AgentEvent, EventSink};
use crate::env::OutputStream;
use crate::trajectory::SqliteTrajectoryStore;

#[derive(Debug, Default)]
pub struct CliEventSink {
    streamed: AtomicBool,
}

impl EventSink for CliEventSink {
    fn on_event(&self, event: AgentEvent<'_>) {
        match event {
            AgentEvent::AssistantResponse(content) => {
                println!("{}", "--- Agent ---".cyan().bold());
                println!("{content}");
            }
            AgentEvent::CommandStart(cmd) => {
                self.streamed.store(false, Ordering::SeqCst);
                let first_line = cmd.lines().next().unwrap_or(cmd);
                println!("{}", format!("--- $ {first_line} ---").dimmed());
            }
            AgentEvent::OutputChunk { stream, chunk } => {
                self.streamed.store(true, Ordering::SeqCst);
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
            AgentEvent::CommandFinished(output) => {
                let did_stream = self.streamed.swap(false, Ordering::SeqCst);
                if let Some(warning) = &output.env_warning {
                    println!("{} {}", "Warning:".yellow().bold(), warning);
                }
                if !did_stream {
                    let combined = output.combined_output();
                    let body = combined.trim_end();
                    if body.is_empty() {
                        println!("{}", "<no output>".dimmed());
                    } else {
                        println!("{body}");
                    }
                }
                let footer = format!("--- Nix Shell (rc={}) ---", output.returncode);
                if output.returncode == 0 {
                    println!("{}", footer.green().bold());
                } else {
                    println!("{}", footer.red().bold());
                }
            }
            AgentEvent::EnvBuildFailed(err) => {
                println!("{}", "--- Nix Environment Build Failed ---".red().bold());
                println!("{err}");
            }
            AgentEvent::MessageRecorded { .. }
            | AgentEvent::ModelStatsUpdated(_)
            | AgentEvent::Finished { .. } => {}
        }
    }
}

pub struct SqliteTrajectorySink {
    store: Arc<Mutex<SqliteTrajectoryStore>>,
    session_id: String,
}

impl SqliteTrajectorySink {
    pub fn new(store: Arc<Mutex<SqliteTrajectoryStore>>, session_id: String) -> Self {
        Self { store, session_id }
    }
}

impl EventSink for SqliteTrajectorySink {
    fn on_event(&self, event: AgentEvent<'_>) {
        match event {
            AgentEvent::MessageRecorded { seq, message } => {
                if let Ok(store) = self.store.lock() {
                    if let Err(err) = store.append_message(&self.session_id, seq, message) {
                        eprintln!("warning: failed to persist message {seq}: {err:#}");
                    }
                }
            }
            AgentEvent::ModelStatsUpdated(stats) => {
                if let Ok(store) = self.store.lock() {
                    if let Err(err) = store.update_stats(&self.session_id, stats) {
                        eprintln!("warning: failed to persist model stats: {err:#}");
                    }
                }
            }
            _ => {}
        }
    }
}
