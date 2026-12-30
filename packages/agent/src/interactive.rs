use std::io::{self, BufRead, Write};

use anyhow::Result;
use owo_colors::OwoColorize;
use serde_json::Map;

use crate::{AgentConfig, AgentMode, AgentRunResult, DefaultAgent, ExitStatus, StepError};
use mini_nix_agent_env::{Environment, ExecOutput};
use mini_nix_agent_model::Model;

pub struct InteractiveAgent {
    pub inner: DefaultAgent,
}

impl InteractiveAgent {
    pub fn new(model: Box<dyn Model>, env: Box<dyn Environment>, config: AgentConfig) -> Self {
        Self {
            inner: DefaultAgent::new(model, env, config),
        }
    }

    fn display_assistant(content: &str) {
        println!("{}", "--- Agent ---".cyan().bold());
        println!("{content}");
    }

    fn display_observation(output: &ExecOutput) {
        let header = format!("--- Nix Shell (rc={}) ---", output.returncode);
        if output.returncode == 0 {
            println!("{}", header.green().bold());
        } else {
            println!("{}", header.red().bold());
        }
        let body = output.output.trim_end();
        if body.is_empty() {
            println!("{}", "<no output>".dimmed());
        } else {
            println!("{body}");
        }
    }

    fn prompt_line(prompt: &str) -> Result<String> {
        print!("{prompt}");
        io::stdout().flush()?;
        let mut line = String::new();
        io::stdin().lock().read_line(&mut line)?;
        Ok(line.trim_end_matches(&['\n', '\r'][..]).to_string())
    }

    pub async fn run(&mut self, task: &str) -> Result<AgentRunResult> {
        self.inner.init_run(task)?;

        loop {
            let step_result: Result<(), StepError> = async {
                let content = if self.inner.config.mode == AgentMode::Human {
                    let cmd = tokio::task::block_in_place(|| {
                        Self::prompt_line(&format!("{} ", "nix-bash>".yellow().bold()))
                    })
                    .map_err(StepError::Fatal)?;
                    let trimmed = cmd.trim();
                    if matches!(trimmed, "/quit" | "/exit" | "q") {
                        return Err(StepError::Terminating(
                            ExitStatus::UserExited,
                            "Exited by user.".to_string(),
                        ));
                    }
                    let wrapped = format!("```bash\n{trimmed}\n```");
                    let mut extra = Map::new();
                    extra.insert("source".into(), serde_json::json!("human"));
                    self.inner.add_message("assistant", wrapped.clone(), extra);
                    wrapped
                } else {
                    let text = self.inner.query_model().await?;
                    Self::display_assistant(&text);
                    text
                };

                let action = self.inner.parse_action(&content)?;

                if self.inner.config.mode == AgentMode::Confirm {
                    println!("{}", "--- Pending Nix Command ---".yellow().bold());
                    println!("{action}");
                    loop {
                        let choice = tokio::task::block_in_place(|| {
                            Self::prompt_line(
                                "[Enter]=run, y=yolo, s=skip, !cmd=run custom, q=quit > ",
                            )
                        })
                        .map_err(StepError::Fatal)?;
                        let trimmed = choice.trim();
                        if trimmed.is_empty() {
                            break;
                        }
                        if trimmed.eq_ignore_ascii_case("y") {
                            self.inner.config.mode = AgentMode::Yolo;
                            println!("{}", "Switched to yolo mode.".dimmed());
                            break;
                        }
                        if trimmed.eq_ignore_ascii_case("s") {
                            let feedback = tokio::task::block_in_place(|| {
                                Self::prompt_line("Feedback for agent: ")
                            })
                            .map_err(StepError::Fatal)?;
                            let msg = if feedback.trim().is_empty() {
                                "Action skipped by user.".to_string()
                            } else {
                                format!("User skipped that command. Feedback: {}", feedback.trim())
                            };
                            return Err(StepError::NonTerminating(msg));
                        }
                        if trimmed.eq_ignore_ascii_case("q") {
                            return Err(StepError::Terminating(
                                ExitStatus::UserExited,
                                "Exited by user.".to_string(),
                            ));
                        }
                        if let Some(custom_cmd) = trimmed.strip_prefix('!') {
                            let custom_cmd = custom_cmd.trim();
                            if !custom_cmd.is_empty() {
                                match tokio::task::block_in_place(|| {
                                    self.inner.env.execute(custom_cmd, None, None)
                                }) {
                                    Ok(out) => Self::display_observation(&out),
                                    Err(err) => println!("{} {err}", "Error:".red().bold()),
                                }
                            }
                            continue;
                        }
                        return Err(StepError::NonTerminating(format!(
                            "User message instead of running command: {trimmed}"
                        )));
                    }
                }

                let output = self.inner.execute_command(&action)?;
                Self::display_observation(&output);
                self.inner
                    .record_observation(&output)
                    .map_err(StepError::Fatal)?;
                Ok(())
            }
            .await;

            match step_result {
                Ok(()) => {}
                Err(StepError::NonTerminating(msg)) => {
                    self.inner.add_message("user", msg, Map::new());
                }
                Err(StepError::Terminating(exit_status, msg)) => {
                    self.inner.add_message("user", msg.clone(), Map::new());
                    return Ok(AgentRunResult {
                        exit_status,
                        result: msg,
                    });
                }
                Err(StepError::Fatal(err)) => return Err(err),
            }
        }
    }
}
