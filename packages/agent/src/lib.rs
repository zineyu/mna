pub mod interactive;
pub mod prompts;

use std::time::{Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use minijinja::{Environment as JinjaEnv, UndefinedBehavior};
use regex::RegexBuilder;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use mini_nix_agent_env::{Environment, ExecError, ExecOutput};
use mini_nix_agent_model::{Message, Model};

pub use interactive::InteractiveAgent;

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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AgentMode {
    #[default]
    Confirm,
    Yolo,
    Human,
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
    #[serde(default = "default_action_regex")]
    pub action_regex: String,
    #[serde(default = "default_step_limit")]
    pub step_limit: usize,
    #[serde(default = "default_cost_limit")]
    pub cost_limit: f64,
    #[serde(default)]
    pub wall_time_limit_seconds: f64,
    #[serde(default = "default_max_output_chars")]
    pub max_output_chars: usize,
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
            action_regex: default_action_regex(),
            step_limit: default_step_limit(),
            cost_limit: default_cost_limit(),
            wall_time_limit_seconds: 0.0,
            max_output_chars: default_max_output_chars(),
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
}

impl ExitStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Submitted => "Submitted",
            Self::LimitsExceeded => "LimitsExceeded",
            Self::UserExited => "UserExited",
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

pub fn check_submission(output: &ExecOutput) -> Option<String> {
    if output.returncode != 0 {
        return None;
    }
    let trimmed = output.output.trim_start();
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
    task: String,
    start_time: Option<Instant>,
}

impl DefaultAgent {
    pub fn new(model: Box<dyn Model>, env: Box<dyn Environment>, config: AgentConfig) -> Self {
        Self {
            model,
            env,
            config,
            messages: Vec::new(),
            task: String::new(),
            start_time: None,
        }
    }

    pub fn render_template(&self, template: &str, extra: Map<String, Value>) -> Result<String> {
        let mut ctx = self.env.template_vars();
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

    pub fn add_message(&mut self, role: &str, content: String, extra: Map<String, Value>) {
        self.messages.push(Message {
            role: role.to_string(),
            content,
            timestamp: now_timestamp(),
            extra,
        });
    }

    pub fn init_run(&mut self, task: &str) -> Result<()> {
        self.task = task.to_string();
        self.messages.clear();
        self.start_time = Some(Instant::now());

        let system_msg = self.render_template(&self.config.system_template, Map::new())?;
        self.add_message("system", system_msg, Map::new());
        let instance_msg = self.render_template(&self.config.instance_template, Map::new())?;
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

    pub fn parse_action(&self, content: &str) -> Result<String, StepError> {
        let re = RegexBuilder::new(&self.config.action_regex)
            .dot_matches_new_line(true)
            .build()
            .map_err(|e| {
                StepError::Fatal(anyhow::Error::from(e).context("invalid action_regex"))
            })?;
        let actions: Vec<String> = re
            .captures_iter(content)
            .filter_map(|cap| cap.get(1).map(|m| m.as_str().trim().to_string()))
            .collect();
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

    pub fn execute_command(&self, action: &str) -> Result<ExecOutput, StepError> {
        let output = match tokio::task::block_in_place(|| self.env.execute(action, None, None)) {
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
            Err(err) => return Err(StepError::Fatal(err.into())),
        };

        if let Some(result) = check_submission(&output) {
            return Err(StepError::Terminating(ExitStatus::Submitted, result));
        }
        Ok(output)
    }

    pub fn record_observation(&mut self, output: &ExecOutput) -> Result<()> {
        let truncated = truncate_output(&output.output, self.config.max_output_chars);
        let mut extra = Map::new();
        extra.insert(
            "output".into(),
            json!({
                "returncode": output.returncode,
                "output": truncated,
            }),
        );
        let obs = self.render_template(&self.config.action_observation_template, extra)?;
        self.add_message("user", obs, Map::new());
        Ok(())
    }

    pub async fn query_model(&mut self) -> Result<String, StepError> {
        if let Err((status, msg)) = self.check_limits() {
            return Err(StepError::Terminating(status, msg));
        }
        let resp = self
            .model
            .query(&self.messages)
            .await
            .map_err(StepError::Fatal)?;
        self.add_message("assistant", resp.content.clone(), resp.extra);
        Ok(resp.content)
    }

    pub async fn run(&mut self, task: &str) -> Result<AgentRunResult> {
        self.init_run(task)?;
        loop {
            let result: Result<(), StepError> = async {
                let content = self.query_model().await?;
                let action = self.parse_action(&content)?;
                let output = self.execute_command(&action)?;
                self.record_observation(&output).map_err(StepError::Fatal)?;
                Ok(())
            }
            .await;

            match result {
                Ok(()) => {}
                Err(StepError::NonTerminating(msg)) => {
                    self.add_message("user", msg, Map::new());
                }
                Err(StepError::Terminating(exit_status, msg)) => {
                    self.add_message("user", msg.clone(), Map::new());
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
