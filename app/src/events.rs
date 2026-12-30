use std::io::{self, Write};
use std::sync::{Arc, Mutex};

use owo_colors::OwoColorize;
use tokio::sync::mpsc::UnboundedReceiver;

use crate::agent::AgentEvent;
use crate::env::OutputStream;
use crate::trajectory::SqliteTrajectoryStore;

pub struct EventConsumer {
    interactive: bool,
    trajectory: Option<(Arc<Mutex<SqliteTrajectoryStore>>, String)>,
}

impl EventConsumer {
    pub fn new(
        interactive: bool,
        trajectory: Option<(Arc<Mutex<SqliteTrajectoryStore>>, String)>,
    ) -> Self {
        Self {
            interactive,
            trajectory,
        }
    }

    pub async fn run(self, mut rx: UnboundedReceiver<AgentEvent>) {
        let mut streamed = false;
        while let Some(event) = rx.recv().await {
            if self.interactive {
                handle_cli(&event, &mut streamed);
            }
            if let Some((store, session_id)) = &self.trajectory {
                persist_trajectory_event(&event, store, session_id);
            }
        }
    }
}

pub(crate) fn persist_trajectory_event(
    event: &AgentEvent,
    store: &Arc<Mutex<SqliteTrajectoryStore>>,
    session_id: &str,
) {
    match event {
        AgentEvent::MessageRecorded { seq, message } => {
            if let Ok(store) = store.lock() {
                if let Err(err) = store.append_message(session_id, *seq, message) {
                    eprintln!("warning: failed to persist message {seq}: {err:#}");
                }
            }
        }
        AgentEvent::ModelStatsUpdated(stats) => {
            if let Ok(store) = store.lock() {
                if let Err(err) = store.update_stats(session_id, stats) {
                    eprintln!("warning: failed to persist model stats: {err:#}");
                }
            }
        }
        _ => {}
    }
}

fn handle_cli(event: &AgentEvent, streamed: &mut bool) {
    match event {
        AgentEvent::AssistantResponse(content) => {
            println!("{}", "--- Agent ---".cyan().bold());
            println!("{content}");
        }
        AgentEvent::CommandStart(cmd) => {
            *streamed = false;
            let first_line = cmd.lines().next().unwrap_or(cmd);
            println!("{}", format!("--- $ {first_line} ---").dimmed());
        }
        AgentEvent::OutputChunk { stream, chunk } => {
            *streamed = true;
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
            let did_stream = std::mem::replace(streamed, false);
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
