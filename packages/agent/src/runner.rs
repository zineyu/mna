use std::sync::Arc;
use std::time::Instant;

use anyhow::{Context, Result};
use minijinja::{Environment as JinjaEnv, UndefinedBehavior};
use serde_json::{json, Map, Value};

use mini_nix_agent_env::{Environment, ExecError, ExecOptions, ExecOutput, OutputChunkCallback};
use mini_nix_agent_model::{Message, Model, ModelResponse, ModelStats, Role, ToolCall};

use tokio::sync::mpsc::UnboundedSender;

use crate::config::{AgentConfig, AgentRunResult, ExitStatus, StepError};
use crate::events::AgentEvent;
use crate::prompts;
use crate::protocol::{builtin_tools, now_timestamp, truncate_output};

pub struct Agent {
    pub model: Box<dyn Model>,
    pub env: Box<dyn Environment>,
    pub config: AgentConfig,
    pub messages: Vec<Message>,
    events: Option<UnboundedSender<AgentEvent>>,
    task: String,
    start_time: Option<Instant>,
    cancel: Option<tokio::sync::watch::Receiver<bool>>,
    allow_lkg_fallback: bool,
}

impl Agent {
    pub fn new(model: Box<dyn Model>, env: Box<dyn Environment>, config: AgentConfig) -> Self {
        Self {
            model,
            env,
            config,
            messages: Vec::new(),
            events: None,
            task: String::new(),
            start_time: None,
            cancel: None,
            allow_lkg_fallback: false,
        }
    }

    #[must_use]
    pub fn with_events(mut self, events: UnboundedSender<AgentEvent>) -> Self {
        self.events = Some(events);
        self
    }

    fn emit(&self, event: AgentEvent) {
        if let Some(tx) = &self.events {
            let _ = tx.send(event);
        }
    }

    #[must_use]
    pub fn with_cancel(mut self, cancel: tokio::sync::watch::Receiver<bool>) -> Self {
        self.cancel = Some(cancel);
        self
    }

    fn is_cancelled(&self) -> bool {
        self.cancel.as_ref().is_some_and(|rx| *rx.borrow())
    }

    pub fn render_template(&self, template: &str, extra: Map<String, Value>) -> Result<String> {
        let info = self.env.env_info();
        let mut ctx = match serde_json::to_value(&info).context("failed to serialize EnvInfo")? {
            Value::Object(map) => map,
            _ => Map::new(),
        };
        let stats = self.model.stats();
        ctx.insert("provider".into(), Value::String(stats.provider));
        ctx.insert("model_name".into(), Value::String(stats.model_name));
        ctx.insert("n_calls".into(), json!(stats.n_calls));
        ctx.insert("cost".into(), json!(stats.cost));
        ctx.insert("task".into(), Value::String(self.task.clone()));
        for (k, v) in extra {
            ctx.insert(k, v);
        }

        let mut jinja = JinjaEnv::new();
        jinja.set_undefined_behavior(UndefinedBehavior::Strict);
        jinja
            .render_str(template, Value::Object(ctx))
            .context("failed to render prompt template")
    }

    fn push_message(&mut self, msg: Message) {
        let seq = self.messages.len();
        self.messages.push(msg);
        self.emit(AgentEvent::MessageRecorded {
            seq,
            message: self.messages[seq].clone(),
        });
    }

    pub fn add_message(&mut self, role: Role, content: String, extra: Map<String, Value>) {
        self.push_message(Message {
            role,
            content,
            timestamp: now_timestamp(),
            tool_calls: Vec::new(),
            tool_call_id: None,
            tool_name: None,
            reasoning_content: None,
            thought_signatures: Vec::new(),
            extra,
        });
    }

    fn add_assistant_message(
        &mut self,
        content: String,
        tool_calls: Vec<ToolCall>,
        reasoning_content: Option<String>,
        thought_signatures: Vec<String>,
        extra: Map<String, Value>,
    ) {
        self.push_message(Message {
            role: Role::Assistant,
            content,
            timestamp: now_timestamp(),
            tool_calls,
            tool_call_id: None,
            tool_name: None,
            reasoning_content,
            thought_signatures,
            extra,
        });
    }

    fn add_tool_message(&mut self, call_id: &str, tool_name: &str, content: String) {
        self.push_message(Message {
            role: Role::Tool,
            content,
            timestamp: now_timestamp(),
            tool_calls: Vec::new(),
            tool_call_id: Some(call_id.to_string()),
            tool_name: Some(tool_name.to_string()),
            reasoning_content: None,
            thought_signatures: Vec::new(),
            extra: Map::new(),
        });
    }

    pub fn init_run(&mut self, task: &str) -> Result<()> {
        self.task = task.to_string();
        self.messages.clear();
        self.start_time = Some(Instant::now());
        self.allow_lkg_fallback = false;

        let system_msg = self.render_template(prompts::DEFAULT_SYSTEM_TEMPLATE, Map::new())?;
        self.add_message(Role::System, system_msg, Map::new());
        let instance_msg = self.render_template(prompts::DEFAULT_INSTANCE_TEMPLATE, Map::new())?;
        self.add_message(Role::User, instance_msg, Map::new());
        Ok(())
    }

    pub fn check_limits(&self) -> Result<(), (ExitStatus, String)> {
        let stats = self.model.stats();
        if self.config.step_limit > 0 && stats.n_calls >= self.config.step_limit {
            return Err((
                ExitStatus::LimitsExceeded,
                format!("Step limit reached ({}).", self.config.step_limit),
            ));
        }
        if self.config.cost_limit > 0.0 && stats.cost >= self.config.cost_limit {
            return Err((
                ExitStatus::LimitsExceeded,
                format!(
                    "Cost limit reached (${:.4} >= ${:.4}).",
                    stats.cost, self.config.cost_limit
                ),
            ));
        }
        if self.config.wall_time_limit_seconds > 0.0 {
            if let Some(start) = self.start_time {
                if start.elapsed().as_secs_f64() >= self.config.wall_time_limit_seconds {
                    return Err((
                        ExitStatus::LimitsExceeded,
                        format!(
                            "Wall-time limit reached ({}s).",
                            self.config.wall_time_limit_seconds
                        ),
                    ));
                }
            }
        }
        Ok(())
    }

    // 剩余时间始终为正，向上取整后转为 u64 表示秒数。
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    fn effective_timeout(&self) -> Option<u64> {
        if self.config.wall_time_limit_seconds <= 0.0 {
            return None;
        }
        let start = self.start_time?;
        let remaining = self.config.wall_time_limit_seconds - start.elapsed().as_secs_f64();
        Some(remaining.ceil().max(1.0) as u64)
    }

    pub async fn execute_command(&mut self, action: &str) -> Result<ExecOutput, StepError> {
        let events = self.events.clone();
        let chunk_cb: OutputChunkCallback = Arc::new(move |stream, chunk| {
            if let Some(tx) = &events {
                let _ = tx.send(AgentEvent::OutputChunk {
                    stream,
                    chunk: chunk.to_string(),
                });
            }
        });

        let opts = ExecOptions {
            cwd: None,
            timeout: self.effective_timeout(),
            allow_lkg_fallback: self.allow_lkg_fallback,
            on_chunk: Some(chunk_cb),
            cancel: self.cancel.clone(),
        };

        let output = match self.env.execute_streaming(action, opts).await {
            Ok(out) => {
                if out.env_warning.is_none() {
                    self.allow_lkg_fallback = false;
                }
                out
            }
            Err(ExecError::Timeout {
                command,
                timeout_secs,
                partial_output,
            }) => {
                let mut extra = Map::new();
                extra.insert("action".into(), json!({ "action": command }));
                extra.insert("timeout".into(), json!(timeout_secs));
                extra.insert(
                    "partial_output".into(),
                    Value::String(truncate_output(
                        &partial_output,
                        self.config.max_output_chars,
                    )),
                );
                let msg = self
                    .render_template(prompts::DEFAULT_TIMEOUT_TEMPLATE, extra)
                    .map_err(StepError::Fatal)?;
                return Err(StepError::NonTerminating(msg));
            }
            Err(ExecError::Cancelled { .. }) => {
                return Err(StepError::Terminating(
                    ExitStatus::UserExited,
                    "Interrupted by signal.".to_string(),
                ));
            }
            Err(ExecError::EnvBuildFailed {
                source,
                flake_path,
                error,
                lkg_available: true,
            }) => {
                self.allow_lkg_fallback = true;
                self.emit(AgentEvent::EnvBuildFailed(error.clone()));
                let mut extra = Map::new();
                extra.insert("flake_source".into(), Value::String(source.as_str().into()));
                extra.insert("flake_path".into(), Value::String(flake_path));
                extra.insert("error".into(), Value::String(error));
                let msg = self
                    .render_template(prompts::DEFAULT_ENV_ERROR_TEMPLATE, extra)
                    .map_err(StepError::Fatal)?;
                return Err(StepError::NonTerminating(msg));
            }
            Err(err) => return Err(StepError::Fatal(err.into())),
        };

        self.emit(AgentEvent::CommandFinished(output.clone()));
        Ok(output)
    }

    fn format_observation(&self, output: &ExecOutput) -> Result<String> {
        let combined = output.combined_output();
        let body = truncate_output(&combined, self.config.max_output_chars);
        let formatted = if let Some(warn) = &output.env_warning {
            format!("[Environment Warning]\n{warn}\n\n{body}")
        } else {
            body
        };

        let mut extra = Map::new();
        extra.insert(
            "output".into(),
            json!({
                "returncode": output.returncode,
                "output": formatted,
            }),
        );
        self.render_template(prompts::DEFAULT_ACTION_OBSERVATION_TEMPLATE, extra)
    }

    pub async fn query_model(&mut self) -> Result<ModelResponse, StepError> {
        if self.is_cancelled() {
            return Err(StepError::Terminating(
                ExitStatus::UserExited,
                "Interrupted by signal.".to_string(),
            ));
        }
        if let Err((status, msg)) = self.check_limits() {
            return Err(StepError::Terminating(status, msg));
        }
        let tools = builtin_tools();
        let mut cancel_rx = self.cancel.clone();
        let resp = tokio::select! {
            res = self.model.query(&self.messages, &tools) => {
                res.map_err(StepError::Fatal)?
            }
            () = async {
                match cancel_rx.as_mut() {
                    Some(rx) => {
                        if *rx.borrow() {
                            return;
                        }
                        while rx.changed().await.is_ok() {
                            if *rx.borrow() {
                                return;
                            }
                        }
                        std::future::pending::<()>().await;
                    }
                    None => std::future::pending::<()>().await,
                }
            } => {
                return Err(StepError::Terminating(
                    ExitStatus::UserExited,
                    "Interrupted by signal.".to_string(),
                ));
            }
        };
        let stats = self.model.stats();
        self.emit(AgentEvent::ModelStatsUpdated(stats));
        self.add_assistant_message(
            resp.content.clone(),
            resp.tool_calls.clone(),
            resp.reasoning_content.clone(),
            resp.thought_signatures.clone(),
            resp.extra.clone(),
        );
        Ok(resp)
    }

    async fn handle_tool_calls(
        &mut self,
        calls: &[ToolCall],
    ) -> Result<Option<AgentRunResult>, StepError> {
        let mut submitted: Option<String> = None;
        for tc in calls {
            if submitted.is_some() {
                self.add_tool_message(
                    &tc.id,
                    &tc.name,
                    "Skipped: task was already submitted in this turn.".to_string(),
                );
                continue;
            }
            match tc.name.as_str() {
                "bash" => {
                    let command = match tc.arguments.get("command").and_then(Value::as_str) {
                        Some(cmd) if !cmd.trim().is_empty() => cmd.to_string(),
                        _ => {
                            self.add_tool_message(
                                &tc.id,
                                &tc.name,
                                "Invalid arguments for `bash`: missing non-empty string field `command`.".to_string(),
                            );
                            continue;
                        }
                    };

                    self.emit(AgentEvent::CommandStart(command.clone()));
                    let output = match self.execute_command(&command).await {
                        Ok(out) => out,
                        Err(StepError::NonTerminating(msg)) => {
                            self.add_tool_message(&tc.id, &tc.name, msg);
                            continue;
                        }
                        Err(other) => return Err(other),
                    };

                    let obs = self.format_observation(&output).map_err(StepError::Fatal)?;
                    self.add_tool_message(&tc.id, &tc.name, obs);
                }
                "submit" => {
                    let summary = tc
                        .arguments
                        .get("summary")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    self.add_tool_message(
                        &tc.id,
                        &tc.name,
                        "Task submission accepted.".to_string(),
                    );
                    submitted = Some(summary);
                }
                other => {
                    self.add_tool_message(
                        &tc.id,
                        other,
                        format!("Unknown tool `{other}`. Available tools: `bash`, `submit`."),
                    );
                }
            }
        }
        Ok(submitted.map(|result| AgentRunResult {
            exit_status: ExitStatus::Submitted,
            result,
        }))
    }

    async fn run_loop(&mut self) -> Result<AgentRunResult> {
        loop {
            let step_outcome: Result<Option<AgentRunResult>, StepError> = async {
                let resp = self.query_model().await?;
                if !resp.content.is_empty() || resp.tool_calls.is_empty() {
                    self.emit(AgentEvent::AssistantResponse(resp.content.clone()));
                }
                if !resp.tool_calls.is_empty() {
                    return self.handle_tool_calls(&resp.tool_calls).await;
                }
                Err(StepError::NonTerminating(
                    prompts::DEFAULT_FORMAT_ERROR_TEMPLATE.to_string(),
                ))
            }
            .await;

            match step_outcome {
                Ok(None) => {}
                Ok(Some(res)) => {
                    self.emit(AgentEvent::Finished {
                        exit_status: res.exit_status,
                        result: res.result.clone(),
                    });
                    return Ok(res);
                }
                Err(StepError::NonTerminating(msg)) => {
                    self.add_message(Role::User, msg, Map::new());
                }
                Err(StepError::Terminating(exit_status, msg)) => {
                    self.emit(AgentEvent::Finished {
                        exit_status,
                        result: msg.clone(),
                    });
                    return Ok(AgentRunResult {
                        exit_status,
                        result: msg,
                    });
                }
                Err(StepError::Fatal(err)) => return Err(err),
            }
        }
    }

    pub async fn run(&mut self, task: &str) -> Result<AgentRunResult> {
        let outcome = match self.init_run(task) {
            Ok(()) => self.run_loop().await,
            Err(err) => Err(err),
        };
        self.events = None;
        outcome
    }

    /// Resume a previously saved session from SQLite or a `.traj.json` file.
    /// Repairs a dangling assistant turn (pending tool calls) and appends any follow-up message.
    pub async fn resume(
        &mut self,
        task: &str,
        follow_up: Option<&str>,
        messages: Vec<Message>,
        stats: &ModelStats,
    ) -> Result<AgentRunResult> {
        self.task = task.to_string();
        self.messages = messages;
        self.model.restore_stats(stats);
        self.start_time = Some(Instant::now());
        self.allow_lkg_fallback = false;

        if let Some(last) = self.messages.last().cloned() {
            if last.role == Role::Assistant {
                if !last.tool_calls.is_empty() {
                    for tc in &last.tool_calls {
                        self.add_tool_message(
                            &tc.id,
                            &tc.name,
                            "Previous session was interrupted before this tool call finished. Please check current state and retry if needed.".to_string(),
                        );
                    }
                } else if follow_up.is_none() {
                    self.add_message(
                        Role::User,
                        "Previous session was interrupted before your action executed. Please continue the task.".to_string(),
                        Map::new(),
                    );
                }
            }
        }

        if let Some(msg) = follow_up {
            self.add_message(Role::User, msg.to_string(), Map::new());
        }

        let outcome = self.run_loop().await;
        self.events = None;
        outcome
    }
}
