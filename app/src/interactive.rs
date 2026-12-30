use std::io::{self, BufRead, Write};
use std::sync::{Arc, Mutex};

use anyhow::Result;
use async_trait::async_trait;
use owo_colors::OwoColorize;

use crate::agent::{AgentEvent, EventSink, HumanAction, HumanInput};
use crate::env::ExecOutput;
use crate::trajectory::SqliteTrajectoryStore;

async fn prompt_line_async(prompt: String) -> Result<String> {
    tokio::task::spawn_blocking(move || -> Result<String> {
        print!("{prompt}");
        io::stdout().flush()?;
        let mut line = String::new();
        io::stdin().lock().read_line(&mut line)?;
        Ok(line.trim_end_matches(&['\n', '\r'][..]).to_string())
    })
    .await?
}

fn display_observation(output: &ExecOutput) {
    let header = format!("--- Nix Shell (rc={}) ---", output.returncode);
    if output.returncode == 0 {
        println!("{}", header.green().bold());
    } else {
        println!("{}", header.red().bold());
    }
    if let Some(warning) = &output.env_warning {
        println!("{} {}", "Warning:".yellow().bold(), warning);
    }
    let combined = output.combined_output();
    let body = combined.trim_end();
    if body.is_empty() {
        println!("{}", "<no output>".dimmed());
    } else {
        println!("{body}");
    }
}

#[derive(Debug, Default)]
pub struct CliEventSink;

impl EventSink for CliEventSink {
    fn on_event(&self, event: AgentEvent<'_>) {
        match event {
            AgentEvent::AssistantResponse(content) => {
                println!("{}", "--- Agent ---".cyan().bold());
                println!("{content}");
            }
            AgentEvent::CommandFinished(output) => {
                display_observation(output);
            }
            AgentEvent::EnvBuildFailed(err) => {
                println!("{}", "--- Nix Environment Build Failed ---".red().bold());
                println!("{err}");
            }
            AgentEvent::MessageRecorded { .. }
            | AgentEvent::ModelStatsUpdated(_)
            | AgentEvent::CommandStart(_)
            | AgentEvent::OutputChunk { .. }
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

#[derive(Debug, Default)]
pub struct CliHumanInput;

#[async_trait]
impl HumanInput for CliHumanInput {
    async fn next_action(&mut self) -> Result<Option<HumanAction>> {
        let cmd = prompt_line_async(format!("{} ", "nix-bash>".yellow().bold())).await?;
        let trimmed = cmd.trim();
        if matches!(trimmed, "/quit" | "/exit" | "q") {
            return Ok(Some(HumanAction::Exit("Exited by user.".to_string())));
        }
        Ok(Some(HumanAction::Execute(trimmed.to_string())))
    }
}
