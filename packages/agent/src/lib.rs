pub mod context;
pub mod policy;
pub mod prompts;

use std::cell::RefCell;
use std::sync::Arc;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use minijinja::{Environment as JinjaEnv, UndefinedBehavior};
use regex::{Regex, RegexBuilder};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use mini_nix_agent_env::{Environment, ExecError, ExecOutput, OutputChunkCallback};
use mini_nix_agent_model::{Message, Model, ModelResponse, ModelStats, ToolCall, ToolDefinition};

pub use context::build_model_context;
pub use policy::{
    ActionPolicy, AgentEvent, CompositeEventSink, EventSink, NoopEventSink, PolicyDecision,
    YoloPolicy,
};

pub const SUBMISSION_MARKER: &str = "COMPLETE_TASK_AND_SUBMIT_FINAL_OUTPUT";

fn default_action_regex() -> String {
    r"```bash\s*\n(.*?)\n```".to_string()
}

fn default_step_limit() -> usize {
    30
}

fn default_cost_limit() -> f64 {
    3.0
}

fn default_max_output_chars() -> usize {
    12_000
}

fn default_confirm_exit() -> bool {
    true
}

fn default_keep_recent_observations() -> usize {
    6
}

fn default_fold_min_chars() -> usize {
    600
}

fn default_fold_preview_chars() -> usize {
    200
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AgentMode {
    #[default]
    Confirm,
    Yolo,
    Human,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ActionMode {
    #[default]
    Auto,
    Tools,
    Text,
}

pub fn builtin_tools() -> Vec<ToolDefinition> {
    vec![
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
        },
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
        },
    ]
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentConfig {
    #[serde(default)]
    pub system_template: String,
    #[serde(default)]
    pub instance_template: String,
    #[serde(default)]
    pub action_observation_template: String,
    #[serde(default)]
    pub format_error_template: String,
    #[serde(default)]
    pub timeout_template: String,
    #[serde(default)]
    pub env_error_template: String,
    #[serde(default = "default_action_regex")]
    pub action_regex: String,
    #[serde(default)]
    pub action_mode: ActionMode,
    #[serde(default = "default_step_limit")]
    pub step_limit: usize,
    #[serde(default = "default_cost_limit")]
    pub cost_limit: f64,
    #[serde(default)]
    pub wall_time_limit_seconds: f64,
    #[serde(default = "default_max_output_chars")]
    pub max_output_chars: usize,
    #[serde(default = "default_keep_recent_observations")]
    pub keep_recent_observations: usize,
    #[serde(default = "default_fold_min_chars")]
    pub fold_min_chars: usize,
    #[serde(default = "default_fold_preview_chars")]
    pub fold_preview_chars: usize,
    #[serde(default)]
    pub mode: AgentMode,
    #[serde(default = "default_confirm_exit")]
    pub confirm_exit: bool,
}

impl Default for AgentConfig {
    fn default() -> Self {
        Self {
            system_template: prompts::DEFAULT_SYSTEM_TEMPLATE.to_string(),
            instance_template: prompts::DEFAULT_INSTANCE_TEMPLATE.to_string(),
            action_observation_template: prompts::DEFAULT_ACTION_OBSERVATION_TEMPLATE.to_string(),
            format_error_template: prompts::DEFAULT_FORMAT_ERROR_TEMPLATE.to_string(),
            timeout_template: prompts::DEFAULT_TIMEOUT_TEMPLATE.to_string(),
            env_error_template: prompts::DEFAULT_ENV_ERROR_TEMPLATE.to_string(),
            action_regex: default_action_regex(),
            action_mode: ActionMode::Auto,
            step_limit: default_step_limit(),
            cost_limit: default_cost_limit(),
            wall_time_limit_seconds: 0.0,
            max_output_chars: default_max_output_chars(),
            keep_recent_observations: default_keep_recent_observations(),
            fold_min_chars: default_fold_min_chars(),
            fold_preview_chars: default_fold_preview_chars(),
            mode: AgentMode::Confirm,
            confirm_exit: default_confirm_exit(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ExitStatus {
    Submitted,
    LimitsExceeded,
    UserExited,
    Error,
}

impl ExitStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Submitted => "Submitted",
            Self::LimitsExceeded => "LimitsExceeded",
            Self::UserExited => "UserExited",
            Self::Error => "Error",
        }
    }
}

#[derive(Debug, Clone)]
pub struct AgentRunResult {
    pub exit_status: ExitStatus,
    pub result: String,
}

pub enum StepError {
    NonTerminating(String),
    Terminating(ExitStatus, String),
    Fatal(anyhow::Error),
}

pub fn now_timestamp() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

pub fn truncate_output(text: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return text.to_string();
    }
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= max_chars {
        return text.to_string();
    }
    let reserve = 64;
    if max_chars <= reserve {
        return chars[..max_chars].iter().collect();
    }
    let keep = max_chars - reserve;
    let head = keep / 2;
    let tail = keep - head;
    let omitted = chars.len() - head - tail;
    let head_str: String = chars[..head].iter().collect();
    let tail_str: String = chars[chars.len() - tail..].iter().collect();
    format!("{head_str}\n... [truncated {omitted} chars] ...\n{tail_str}")
}

/// Check whether command stdout signals task submission.
/// Deliberately inspects `output.stdout` only (never `stderr`, `hook_output`, or `env_warning`).
pub fn check_submission(output: &ExecOutput) -> Option<String> {
    if output.returncode != 0 {
        return None;
    }
    let trimmed = output.stdout.trim_start();
    let (first_line, rest) = match trimmed.split_once('\n') {
        Some((first, r)) => (first, r),
        None => (trimmed, ""),
    };
    if first_line.trim() == SUBMISSION_MARKER {
        Some(rest.to_string())
    } else {
        None
    }
}

pub struct DefaultAgent {
    pub model: Box<dyn Model>,
    pub env: Box<dyn Environment>,
    pub config: AgentConfig,
    pub messages: Vec<Message>,
    pub policy: Box<dyn ActionPolicy>,
    pub sink: Arc<dyn EventSink>,
    task: String,
    start_time: Option<Instant>,
    compiled_regex: RefCell<Option<(String, Regex)>>,
}

impl DefaultAgent {
    pub fn new(model: Box<dyn Model>, env: Box<dyn Environment>, config: AgentConfig) -> Self {
        Self::with_hooks(
            model,
            env,
            config,
            Box::new(YoloPolicy),
            Arc::new(NoopEventSink),
        )
    }

    pub fn with_hooks(
        model: Box<dyn Model>,
        env: Box<dyn Environment>,
        config: AgentConfig,
        policy: Box<dyn ActionPolicy>,
        sink: Arc<dyn EventSink>,
    ) -> Self {
        let compiled = RegexBuilder::new(&config.action_regex)
            .dot_matches_new_line(true)
            .build()
            .ok()
            .map(|re| (config.action_regex.clone(), re));
        Self {
            model,
            env,
            config,
            messages: Vec::new(),
            policy,
            sink,
            task: String::new(),
            start_time: None,
            compiled_regex: RefCell::new(compiled),
        }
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
        self.sink.on_event(AgentEvent::MessageRecorded {
            seq,
            message: &self.messages[seq],
        });
    }

    pub fn add_message(&mut self, role: &str, content: String, extra: Map<String, Value>) {
        self.push_message(Message {
            role: role.to_string(),
            content,
            timestamp: now_timestamp(),
            tool_calls: Vec::new(),
            tool_call_id: None,
            tool_name: None,
            extra,
        });
    }

    fn add_assistant_message(
        &mut self,
        content: String,
        tool_calls: Vec<ToolCall>,
        extra: Map<String, Value>,
    ) {
        self.push_message(Message {
            role: "assistant".to_string(),
            content,
            timestamp: now_timestamp(),
            tool_calls,
            tool_call_id: None,
            tool_name: None,
            extra,
        });
    }

    fn add_tool_message(&mut self, call_id: &str, tool_name: &str, content: String) {
        self.push_message(Message {
            role: "tool".to_string(),
            content,
            timestamp: now_timestamp(),
            tool_calls: Vec::new(),
            tool_call_id: Some(call_id.to_string()),
            tool_name: Some(tool_name.to_string()),
            extra: Map::new(),
        });
    }

    fn effective_system_template(&self) -> &str {
        if self.config.action_mode != ActionMode::Text
            && self.config.system_template == prompts::DEFAULT_SYSTEM_TEMPLATE
        {
            prompts::DEFAULT_TOOL_SYSTEM_TEMPLATE
        } else {
            &self.config.system_template
        }
    }

    fn effective_instance_template(&self) -> &str {
        if self.config.action_mode != ActionMode::Text
            && self.config.instance_template == prompts::DEFAULT_INSTANCE_TEMPLATE
        {
            prompts::DEFAULT_TOOL_INSTANCE_TEMPLATE
        } else {
            &self.config.instance_template
        }
    }

    pub fn init_run(&mut self, task: &str) -> Result<()> {
        self.task = task.to_string();
        self.messages.clear();
        self.start_time = Some(Instant::now());

        let sys_tpl = self.effective_system_template().to_string();
        let system_msg = self.render_template(&sys_tpl, Map::new())?;
        self.add_message("system", system_msg, Map::new());
        let inst_tpl = self.effective_instance_template().to_string();
        let instance_msg = self.render_template(&inst_tpl, Map::new())?;
        self.add_message("user", instance_msg, Map::new());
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

    fn effective_timeout(&self) -> Option<u64> {
        if self.config.wall_time_limit_seconds <= 0.0 {
            return None;
        }
        let start = self.start_time?;
        let remaining = self.config.wall_time_limit_seconds - start.elapsed().as_secs_f64();
        Some(remaining.ceil().max(1.0) as u64)
    }

    pub fn parse_action(&self, content: &str) -> Result<String, StepError> {
        let mut cache = self.compiled_regex.borrow_mut();
        let needs_compile = cache
            .as_ref()
            .is_none_or(|(pat, _)| pat != &self.config.action_regex);
        if needs_compile {
            let re = RegexBuilder::new(&self.config.action_regex)
                .dot_matches_new_line(true)
                .build()
                .map_err(|e| {
                    StepError::Fatal(anyhow::Error::from(e).context("invalid action_regex"))
                })?;
            *cache = Some((self.config.action_regex.clone(), re));
        }
        let re = &cache.as_ref().expect("regex compiled").1;

        let actions: Vec<String> = re
            .captures_iter(content)
            .filter_map(|cap| cap.get(1).map(|m| m.as_str().trim().to_string()))
            .collect();
        drop(cache);

        if actions.len() == 1 {
            return Ok(actions[0].clone());
        }
        let mut extra = Map::new();
        extra.insert(
            "actions".into(),
            Value::Array(actions.into_iter().map(Value::String).collect()),
        );
        let msg = self
            .render_template(&self.config.format_error_template, extra)
            .map_err(StepError::Fatal)?;
        Err(StepError::NonTerminating(msg))
    }

    pub async fn execute_command(&self, action: &str) -> Result<ExecOutput, StepError> {
        let sink = Arc::clone(&self.sink);
        let chunk_cb: OutputChunkCallback = Arc::new(move |stream, chunk| {
            sink.on_event(AgentEvent::OutputChunk { stream, chunk });
        });

        let output = match self
            .env
            .execute_streaming(action, None, self.effective_timeout(), Some(chunk_cb))
            .await
        {
            Ok(out) => out,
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
                    .render_template(&self.config.timeout_template, extra)
                    .map_err(StepError::Fatal)?;
                return Err(StepError::NonTerminating(msg));
            }
            Err(ExecError::EnvBuildFailed {
                error,
                lkg_available: true,
            }) => {
                self.sink.on_event(AgentEvent::EnvBuildFailed(&error));
                let mut extra = Map::new();
                extra.insert("error".into(), Value::String(error));
                let msg = self
                    .render_template(&self.config.env_error_template, extra)
                    .map_err(StepError::Fatal)?;
                return Err(StepError::NonTerminating(msg));
            }
            Err(err) => return Err(StepError::Fatal(err.into())),
        };

        self.sink.on_event(AgentEvent::CommandFinished(&output));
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
        self.render_template(&self.config.action_observation_template, extra)
    }

    pub fn record_observation(&mut self, output: &ExecOutput) -> Result<()> {
        let obs = self.format_observation(output)?;
        self.add_message("user", obs, Map::new());
        Ok(())
    }

    pub async fn query_model(&mut self) -> Result<ModelResponse, StepError> {
        if let Err((status, msg)) = self.check_limits() {
            return Err(StepError::Terminating(status, msg));
        }
        let context = build_model_context(
            &self.messages,
            self.config.keep_recent_observations,
            self.config.fold_min_chars,
            self.config.fold_preview_chars,
        );
        let tools = if self.config.action_mode == ActionMode::Text {
            Vec::new()
        } else {
            builtin_tools()
        };
        let resp = self
            .model
            .query(&context, &tools)
            .await
            .map_err(StepError::Fatal)?;
        let stats = self.model.stats();
        self.sink.on_event(AgentEvent::ModelStatsUpdated(&stats));
        self.add_assistant_message(
            resp.content.clone(),
            resp.tool_calls.clone(),
            resp.extra.clone(),
        );
        Ok(resp)
    }

    async fn run_side_command(&self, cmd: &str) {
        match self.env.execute_streaming(cmd, None, None, None).await {
            Ok(out) => self.sink.on_event(AgentEvent::SideCommandFinished(&out)),
            Err(err) => self
                .sink
                .on_event(AgentEvent::SideCommandError(&err.to_string())),
        }
    }

    async fn review_loop(&mut self, action: &str) -> Result<String, StepError> {
        loop {
            match self
                .policy
                .review_action(action)
                .await
                .map_err(StepError::Fatal)?
            {
                PolicyDecision::Execute(cmd) => return Ok(cmd),
                PolicyDecision::RunSideCommand(cmd) => {
                    self.run_side_command(&cmd).await;
                }
                PolicyDecision::Skip(msg) => return Err(StepError::NonTerminating(msg)),
                PolicyDecision::Exit(msg) => {
                    return Err(StepError::Terminating(ExitStatus::UserExited, msg));
                }
            }
        }
    }

    async fn handle_tool_calls(
        &mut self,
        calls: &[ToolCall],
    ) -> Result<Option<AgentRunResult>, StepError> {
        if calls.len() > 1 {
            for tc in calls {
                self.add_tool_message(
                    &tc.id,
                    &tc.name,
                    "Please invoke exactly one tool call per turn.".to_string(),
                );
            }
            return Ok(None);
        }

        let tc = &calls[0];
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
                        return Ok(None);
                    }
                };

                let approved = match self.review_loop(&command).await {
                    Ok(cmd) => cmd,
                    Err(StepError::NonTerminating(msg)) => {
                        self.add_tool_message(&tc.id, &tc.name, msg);
                        return Ok(None);
                    }
                    Err(StepError::Terminating(exit_status, msg)) => {
                        self.add_tool_message(&tc.id, &tc.name, msg.clone());
                        return Ok(Some(AgentRunResult {
                            exit_status,
                            result: msg,
                        }));
                    }
                    Err(StepError::Fatal(err)) => return Err(StepError::Fatal(err)),
                };

                self.sink.on_event(AgentEvent::CommandStart(&approved));
                let output = match self.execute_command(&approved).await {
                    Ok(out) => out,
                    Err(StepError::NonTerminating(msg)) => {
                        self.add_tool_message(&tc.id, &tc.name, msg);
                        return Ok(None);
                    }
                    Err(other) => return Err(other),
                };

                let obs = self.format_observation(&output).map_err(StepError::Fatal)?;
                self.add_tool_message(&tc.id, &tc.name, obs);

                if let Some(summary) = check_submission(&output) {
                    match self
                        .policy
                        .confirm_submission(&summary)
                        .await
                        .map_err(StepError::Fatal)?
                    {
                        Some(follow_up) => {
                            self.add_message("user", follow_up, Map::new());
                        }
                        None => {
                            return Ok(Some(AgentRunResult {
                                exit_status: ExitStatus::Submitted,
                                result: summary,
                            }));
                        }
                    }
                }
                Ok(None)
            }
            "submit" => {
                let summary = tc
                    .arguments
                    .get("summary")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                match self
                    .policy
                    .confirm_submission(&summary)
                    .await
                    .map_err(StepError::Fatal)?
                {
                    Some(follow_up) => {
                        self.add_tool_message(
                            &tc.id,
                            &tc.name,
                            format!("Submission rejected by user. Follow-up: {follow_up}"),
                        );
                        Ok(None)
                    }
                    None => {
                        self.add_tool_message(
                            &tc.id,
                            &tc.name,
                            "Task submission accepted.".to_string(),
                        );
                        Ok(Some(AgentRunResult {
                            exit_status: ExitStatus::Submitted,
                            result: summary,
                        }))
                    }
                }
            }
            other => {
                self.add_tool_message(
                    &tc.id,
                    other,
                    format!("Unknown tool `{other}`. Available tools: `bash`, `submit`."),
                );
                Ok(None)
            }
        }
    }

    async fn run_loop(&mut self) -> Result<AgentRunResult> {
        loop {
            let step_outcome: Result<Option<AgentRunResult>, StepError> = async {
                let (action, from_human) = match self
                    .policy
                    .next_human_action()
                    .await
                    .map_err(StepError::Fatal)?
                {
                    Some(PolicyDecision::Execute(cmd)) => {
                        let wrapped = format!("```bash\n{cmd}\n```");
                        let mut extra = Map::new();
                        extra.insert("source".into(), json!("human"));
                        self.add_assistant_message(wrapped, Vec::new(), extra);
                        (cmd, true)
                    }
                    Some(PolicyDecision::RunSideCommand(cmd)) => {
                        self.run_side_command(&cmd).await;
                        return Ok(None);
                    }
                    Some(PolicyDecision::Skip(msg)) => {
                        return Err(StepError::NonTerminating(msg));
                    }
                    Some(PolicyDecision::Exit(msg)) => {
                        return Err(StepError::Terminating(ExitStatus::UserExited, msg));
                    }
                    None => {
                        let resp = self.query_model().await?;
                        if !resp.content.is_empty() || resp.tool_calls.is_empty() {
                            self.sink
                                .on_event(AgentEvent::AssistantResponse(&resp.content));
                        }
                        if !resp.tool_calls.is_empty() {
                            return self.handle_tool_calls(&resp.tool_calls).await;
                        }
                        if self.config.action_mode == ActionMode::Tools {
                            return Err(StepError::NonTerminating(
                                prompts::DEFAULT_TOOL_FORMAT_ERROR_TEMPLATE.to_string(),
                            ));
                        }
                        let proposed = self.parse_action(&resp.content)?;
                        (proposed, false)
                    }
                };

                let approved_action = if from_human {
                    action
                } else {
                    self.review_loop(&action).await?
                };

                self.sink
                    .on_event(AgentEvent::CommandStart(&approved_action));
                let output = self.execute_command(&approved_action).await?;

                if let Some(summary) = check_submission(&output) {
                    match self
                        .policy
                        .confirm_submission(&summary)
                        .await
                        .map_err(StepError::Fatal)?
                    {
                        Some(follow_up) => {
                            self.record_observation(&output).map_err(StepError::Fatal)?;
                            return Err(StepError::NonTerminating(follow_up));
                        }
                        None => {
                            return Err(StepError::Terminating(ExitStatus::Submitted, summary));
                        }
                    }
                }

                self.record_observation(&output).map_err(StepError::Fatal)?;
                Ok(None)
            }
            .await;

            match step_outcome {
                Ok(None) => {}
                Ok(Some(res)) => {
                    self.sink.on_event(AgentEvent::Finished {
                        exit_status: res.exit_status,
                        result: &res.result,
                    });
                    return Ok(res);
                }
                Err(StepError::NonTerminating(msg)) => {
                    self.add_message("user", msg, Map::new());
                }
                Err(StepError::Terminating(exit_status, msg)) => {
                    self.add_message("user", msg.clone(), Map::new());
                    self.sink.on_event(AgentEvent::Finished {
                        exit_status,
                        result: &msg,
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
        self.init_run(task)?;
        self.run_loop().await
    }

    /// Resume a previously saved session from SQLite or a `.traj.json` file.
    /// Repairs a dangling assistant turn (pending tool calls or unexecuted text action)
    /// before continuing the control loop.
    pub async fn resume(
        &mut self,
        task: &str,
        messages: Vec<Message>,
        stats: &ModelStats,
    ) -> Result<AgentRunResult> {
        self.task = task.to_string();
        self.messages = messages;
        self.model.restore_stats(stats);
        self.start_time = Some(Instant::now());

        if let Some(last) = self.messages.last().cloned() {
            if last.role == "assistant" {
                if !last.tool_calls.is_empty() {
                    for tc in &last.tool_calls {
                        self.add_tool_message(
                            &tc.id,
                            &tc.name,
                            "Previous session was interrupted before this tool call finished. Please check current state and retry if needed.".to_string(),
                        );
                    }
                } else {
                    self.add_message(
                        "user",
                        "Previous session was interrupted before your action executed. Please continue the task.".to_string(),
                        Map::new(),
                    );
                }
            }
        }

        self.run_loop().await
    }
}
