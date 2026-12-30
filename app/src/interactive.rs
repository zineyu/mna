use std::io::{self, BufRead, Write};
use std::sync::{Arc, Mutex};

use anyhow::Result;
use async_trait::async_trait;
use owo_colors::OwoColorize;

use crate::agent::{ActionPolicy, AgentEvent, AgentMode, EventSink, PolicyDecision};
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
            AgentEvent::CommandFinished(output) | AgentEvent::SideCommandFinished(output) => {
                display_observation(output);
            }
            AgentEvent::EnvBuildFailed(err) => {
                println!("{}", "--- Nix Environment Build Failed ---".red().bold());
                println!("{err}");
            }
            AgentEvent::SideCommandError(err) => {
                println!("{} {err}", "Error:".red().bold());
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

pub struct CliInteractivePolicy {
    mode: AgentMode,
    confirm_exit: bool,
}

impl CliInteractivePolicy {
    pub fn new(mode: AgentMode, confirm_exit: bool) -> Self {
        Self { mode, confirm_exit }
    }
}

#[async_trait]
impl ActionPolicy for CliInteractivePolicy {
    async fn next_human_action(&mut self) -> Result<Option<PolicyDecision>> {
        if self.mode != AgentMode::Human {
            return Ok(None);
        }
        let cmd = prompt_line_async(format!("{} ", "nix-bash>".yellow().bold())).await?;
        let trimmed = cmd.trim();
        if matches!(trimmed, "/quit" | "/exit" | "q") {
            return Ok(Some(PolicyDecision::Exit("Exited by user.".to_string())));
        }
        Ok(Some(PolicyDecision::Execute(trimmed.to_string())))
    }

    async fn review_action(&mut self, action: &str) -> Result<PolicyDecision> {
        if self.mode == AgentMode::Yolo {
            return Ok(PolicyDecision::Execute(action.to_string()));
        }
        println!("{}", "--- Pending Nix Command ---".yellow().bold());
        println!("{action}");
        let choice = prompt_line_async(
            "[Enter]=run, y=yolo, s=skip, !cmd=run custom, q=quit > ".to_string(),
        )
        .await?;
        let trimmed = choice.trim();
        if trimmed.is_empty() {
            return Ok(PolicyDecision::Execute(action.to_string()));
        }
        if trimmed.eq_ignore_ascii_case("y") {
            self.mode = AgentMode::Yolo;
            println!("{}", "Switched to yolo mode.".dimmed());
            return Ok(PolicyDecision::Execute(action.to_string()));
        }
        if trimmed.eq_ignore_ascii_case("s") {
            let feedback = prompt_line_async("Feedback for agent: ".to_string()).await?;
            let msg = if feedback.trim().is_empty() {
                "Action skipped by user.".to_string()
            } else {
                format!("User skipped that command. Feedback: {}", feedback.trim())
            };
            return Ok(PolicyDecision::Skip(msg));
        }
        if trimmed.eq_ignore_ascii_case("q") {
            return Ok(PolicyDecision::Exit("Exited by user.".to_string()));
        }
        if let Some(custom_cmd) = trimmed.strip_prefix('!') {
            let custom_cmd = custom_cmd.trim();
            if !custom_cmd.is_empty() {
                return Ok(PolicyDecision::RunSideCommand(custom_cmd.to_string()));
            }
            return Ok(PolicyDecision::Skip(
                "Empty side command; please wait for next action.".to_string(),
            ));
        }
        Ok(PolicyDecision::Skip(format!(
            "User message instead of running command: {trimmed}"
        )))
    }

    async fn confirm_submission(&mut self, _summary: &str) -> Result<Option<String>> {
        if !self.confirm_exit || self.mode == AgentMode::Yolo {
            return Ok(None);
        }
        let reply = prompt_line_async(
            "Agent wants to finish. Press Enter to accept, or type follow-up instructions: "
                .to_string(),
        )
        .await?;
        let trimmed = reply.trim();
        if trimmed.is_empty() {
            Ok(None)
        } else {
            Ok(Some(trimmed.to_string()))
        }
    }
}
