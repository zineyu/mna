use std::collections::HashMap;

use serde_json::Value;

use crate::agent::{AgentEvent, ExitStatus};
use crate::env::{EnvSnapshot, ExecOutput, OutputStream};
use crate::model::{ModelStats, Role};
use crate::trajectory::LoadedTrajectory;
use crate::tui::input::InputState;

pub const MAX_COMMAND_OUTPUT_LINES: usize = 2000;
pub const SPINNER_FRAMES: &[&str] = &["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

pub fn sanitize_terminal_text(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();

    while let Some(ch) = chars.next() {
        match ch {
            '\x1b' => match chars.peek().copied() {
                Some('[') => {
                    chars.next();
                    for c in chars.by_ref() {
                        if ('@'..='~').contains(&c) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    chars.next();
                    let mut prev_esc = false;
                    for c in chars.by_ref() {
                        if c == '\x07' || (prev_esc && c == '\\') {
                            break;
                        }
                        prev_esc = c == '\x1b';
                    }
                }
                Some(_) => {
                    chars.next();
                }
                None => {}
            },
            '\r' => {
                if chars.peek().copied() == Some('\n') {
                    chars.next();
                    out.push('\n');
                }
            }
            '\t' => out.push_str("    "),
            '\n' => out.push('\n'),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }

    out
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunPhase {
    Idle,
    Running,
    Cancelling,
    Finished(ExitStatus),
}

impl RunPhase {
    pub fn is_busy(self) -> bool {
        matches!(self, Self::Running | Self::Cancelling)
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Idle => "IDLE",
            Self::Running => "RUNNING",
            Self::Cancelling => "CANCELLING",
            Self::Finished(ExitStatus::Submitted) => "SUBMITTED",
            Self::Finished(ExitStatus::LimitsExceeded) => "LIMITS",
            Self::Finished(ExitStatus::UserExited) => "CANCELLED",
            Self::Finished(ExitStatus::Error) => "ERROR",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoticeKind {
    Info,
    Warning,
    Error,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutputLine {
    pub stream: OutputStream,
    pub text: String,
}

#[derive(Debug, Clone)]
pub struct CommandEntry {
    pub command: String,
    pub lines: Vec<OutputLine>,
    pub partial: Option<OutputLine>,
    pub truncated_lines: usize,
    pub streamed: bool,
    pub env_warning: Option<String>,
    pub returncode: Option<i32>,
    pub finished: bool,
}

impl CommandEntry {
    pub fn new(command: impl Into<String>) -> Self {
        Self {
            command: sanitize_terminal_text(&command.into()),
            lines: Vec::new(),
            partial: None,
            truncated_lines: 0,
            streamed: false,
            env_warning: None,
            returncode: None,
            finished: false,
        }
    }

    pub fn total_lines(&self) -> usize {
        self.lines.len() + usize::from(self.partial.is_some())
    }

    pub fn append_chunk(&mut self, stream: OutputStream, raw: &str) {
        let cleaned = sanitize_terminal_text(raw);
        if cleaned.is_empty() {
            return;
        }
        if self
            .partial
            .as_ref()
            .is_some_and(|line| line.stream != stream)
        {
            self.flush_partial();
        }

        let mut parts = cleaned.split('\n').peekable();
        while let Some(part) = parts.next() {
            if parts.peek().is_some() {
                if let Some(mut line) = self.partial.take() {
                    line.text.push_str(part);
                    self.push_line(line);
                } else {
                    self.push_line(OutputLine {
                        stream,
                        text: part.to_string(),
                    });
                }
            } else if !part.is_empty() {
                if let Some(line) = self.partial.as_mut() {
                    line.text.push_str(part);
                } else {
                    self.partial = Some(OutputLine {
                        stream,
                        text: part.to_string(),
                    });
                }
            }
        }
    }

    pub fn finish(&mut self, output: &ExecOutput) {
        let did_stream = self.streamed;
        self.finished = true;
        self.returncode = Some(output.returncode);
        self.env_warning = output.env_warning.as_deref().map(sanitize_terminal_text);

        if !did_stream {
            let combined = output.combined_output();
            if !combined.is_empty() {
                self.append_chunk(OutputStream::Stdout, &combined);
            }
        }
        self.flush_partial();
    }

    fn flush_partial(&mut self) {
        if let Some(line) = self.partial.take() {
            self.push_line(line);
        }
    }

    fn push_line(&mut self, line: OutputLine) {
        self.lines.push(line);
        if self.lines.len() > MAX_COMMAND_OUTPUT_LINES {
            let excess = self.lines.len() - MAX_COMMAND_OUTPUT_LINES;
            self.lines.drain(..excess);
            self.truncated_lines += excess;
        }
    }
}

#[derive(Debug, Clone)]
pub enum TimelineEntry {
    Notice { kind: NoticeKind, text: String },
    User(String),
    Assistant(String),
    Command(CommandEntry),
    EnvError(String),
    Finished { status: ExitStatus, result: String },
}

pub struct TuiState {
    pub env_info: EnvSnapshot,
    pub stats: ModelStats,
    pub step_limit: usize,
    pub cost_limit: f64,
    pub session_id: Option<String>,
    pub phase: RunPhase,
    pub entries: Vec<TimelineEntry>,
    pub input: InputState,
    pub scroll_offset: usize,
    pub follow: bool,
    pub total_visual_lines: usize,
    pub viewport_height: usize,
    pub collapse_outputs: bool,
    pub spinner_idx: usize,
    pub status_hint: Option<String>,
}

impl TuiState {
    pub fn new(
        env_info: EnvSnapshot,
        model_name: String,
        provider: String,
        step_limit: usize,
        cost_limit: f64,
    ) -> Self {
        Self {
            env_info,
            stats: ModelStats {
                provider,
                model_name,
                ..Default::default()
            },
            step_limit,
            cost_limit,
            session_id: None,
            phase: RunPhase::Idle,
            entries: Vec::new(),
            input: InputState::new(),
            scroll_offset: 0,
            follow: true,
            total_visual_lines: 0,
            viewport_height: 0,
            collapse_outputs: false,
            spinner_idx: 0,
            status_hint: None,
        }
    }

    pub fn push_notice(&mut self, kind: NoticeKind, text: impl Into<String>) {
        self.entries.push(TimelineEntry::Notice {
            kind,
            text: sanitize_terminal_text(&text.into()),
        });
    }

    pub fn push_user_message(&mut self, text: impl Into<String>) {
        self.entries
            .push(TimelineEntry::User(sanitize_terminal_text(&text.into())));
    }

    pub fn apply_agent_event(&mut self, event: &AgentEvent) {
        match event {
            AgentEvent::AssistantResponse(content) => {
                self.entries
                    .push(TimelineEntry::Assistant(sanitize_terminal_text(content)));
            }
            AgentEvent::CommandStart(cmd) => {
                self.entries
                    .push(TimelineEntry::Command(CommandEntry::new(cmd)));
            }
            AgentEvent::OutputChunk { stream, chunk } => {
                if let Some(TimelineEntry::Command(cmd)) = self.entries.last_mut() {
                    cmd.streamed = true;
                    cmd.append_chunk(*stream, chunk);
                }
            }
            AgentEvent::CommandFinished(output) => {
                if let Some(TimelineEntry::Command(cmd)) = self.entries.last_mut() {
                    cmd.finish(output);
                }
            }
            AgentEvent::EnvBuildFailed(err) => {
                self.entries
                    .push(TimelineEntry::EnvError(sanitize_terminal_text(err)));
            }
            AgentEvent::ModelStatsUpdated(stats) => {
                self.stats = stats.clone();
            }
            AgentEvent::Finished {
                exit_status,
                result,
            } => {
                self.entries.push(TimelineEntry::Finished {
                    status: *exit_status,
                    result: sanitize_terminal_text(result),
                });
            }
            AgentEvent::MessageRecorded { .. } => {}
        }
    }

    pub fn load_resumed(&mut self, loaded: &LoadedTrajectory) {
        self.stats = loaded.model_stats.clone();
        self.session_id.clone_from(&loaded.session_id);

        let mut pending_bash: HashMap<String, usize> = HashMap::new();
        for msg in &loaded.messages {
            match msg.role {
                Role::System => {}
                Role::User => {
                    self.entries
                        .push(TimelineEntry::User(sanitize_terminal_text(&msg.content)));
                }
                Role::Assistant => {
                    if !msg.content.is_empty() {
                        self.entries
                            .push(TimelineEntry::Assistant(sanitize_terminal_text(
                                &msg.content,
                            )));
                    }
                    for tc in &msg.tool_calls {
                        if tc.name == "bash" {
                            let cmd = tc
                                .arguments
                                .get("command")
                                .and_then(Value::as_str)
                                .unwrap_or("");
                            let idx = self.entries.len();
                            self.entries
                                .push(TimelineEntry::Command(CommandEntry::new(cmd)));
                            pending_bash.insert(tc.id.clone(), idx);
                        }
                    }
                }
                Role::Tool => {
                    if let Some(call_id) = msg.tool_call_id.as_deref() {
                        if let Some(idx) = pending_bash.remove(call_id) {
                            if let Some(TimelineEntry::Command(entry)) = self.entries.get_mut(idx) {
                                entry.finished = true;
                                entry.returncode = parse_returncode_tag(&msg.content);
                                if !msg.content.is_empty() {
                                    entry.append_chunk(OutputStream::Stdout, &msg.content);
                                    entry.flush_partial();
                                }
                            }
                        }
                    }
                }
            }
        }

        let summary = format!(
            "Resumed session ({}, status: {}).",
            loaded.session_id.as_deref().unwrap_or("file"),
            loaded.exit_status
        );
        self.push_notice(NoticeKind::Info, summary);
    }

    pub fn max_scroll_offset(&self) -> usize {
        self.total_visual_lines.saturating_sub(self.viewport_height)
    }

    pub fn sync_scroll_metrics(&mut self, total_visual_lines: usize, viewport_height: usize) {
        self.total_visual_lines = total_visual_lines;
        self.viewport_height = viewport_height;
        let max_offset = self.max_scroll_offset();
        if self.follow {
            self.scroll_offset = max_offset;
        } else if self.scroll_offset > max_offset {
            self.scroll_offset = max_offset;
            self.follow = true;
        }
    }

    pub fn scroll_up(&mut self, n: usize) {
        self.scroll_offset = self.scroll_offset.saturating_sub(n);
        if self.scroll_offset < self.max_scroll_offset() {
            self.follow = false;
        }
    }

    pub fn scroll_down(&mut self, n: usize) {
        let max_offset = self.max_scroll_offset();
        self.scroll_offset = (self.scroll_offset + n).min(max_offset);
        if self.scroll_offset >= max_offset {
            self.follow = true;
        }
    }

    pub fn page_up(&mut self) {
        let step = self.viewport_height.saturating_sub(2).max(1);
        self.scroll_up(step);
    }

    pub fn page_down(&mut self) {
        let step = self.viewport_height.saturating_sub(2).max(1);
        self.scroll_down(step);
    }

    pub fn scroll_to_bottom(&mut self) {
        self.scroll_offset = self.max_scroll_offset();
        self.follow = true;
    }

    pub fn toggle_collapse_outputs(&mut self) {
        self.collapse_outputs = !self.collapse_outputs;
    }

    pub fn tick_spinner(&mut self) {
        self.spinner_idx = (self.spinner_idx + 1) % SPINNER_FRAMES.len();
    }

    pub fn spinner_frame(&self) -> &'static str {
        SPINNER_FRAMES[self.spinner_idx % SPINNER_FRAMES.len()]
    }
}

fn parse_returncode_tag(content: &str) -> Option<i32> {
    let start_tag = "<returncode>";
    let end_tag = "</returncode>";
    let start = content.find(start_tag)? + start_tag.len();
    let end = content[start..].find(end_tag)? + start;
    content[start..end].trim().parse().ok()
}
