use std::collections::HashMap;

use serde_json::Value;

use crate::core::{
    EnvHealth, EnvSnapshot, Message, OutputStream, RuntimeEvent, SessionMetrics, SessionRecord,
    SessionStatus, ToolMetadata, ToolResult,
};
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
    Finished(SessionStatus),
}

impl RunPhase {
    pub fn is_busy(self) -> bool {
        matches!(self, Self::Running | Self::Cancelling)
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Idle => "IDLE",
            Self::Running | Self::Finished(SessionStatus::Running) => "RUNNING",
            Self::Cancelling => "CANCELLING",
            Self::Finished(SessionStatus::Submitted) => "SUBMITTED",
            Self::Finished(SessionStatus::LimitsExceeded) => "LIMITS",
            Self::Finished(SessionStatus::Cancelled) => "CANCELLED",
            Self::Finished(SessionStatus::Error) => "ERROR",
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
    pub call_id: Option<String>,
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
    pub fn new(call_id: Option<String>, command: impl Into<String>) -> Self {
        Self {
            call_id,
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

    pub fn finish(&mut self, result: &ToolResult) {
        let did_stream = self.streamed;
        self.finished = true;
        match &result.metadata {
            ToolMetadata::Bash {
                exit_code,
                env_warning,
                ..
            } => {
                self.returncode = Some(*exit_code);
                self.env_warning = env_warning.as_deref().map(sanitize_terminal_text);
            }
            _ => {
                self.returncode = Some(i32::from(result.is_error));
            }
        }

        if !did_stream && !result.output.is_empty() {
            self.append_chunk(OutputStream::Stdout, &result.output);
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
    Notice {
        kind: NoticeKind,
        text: String,
    },
    User(String),
    Assistant(String),
    Command(CommandEntry),
    EnvError(String),
    Finished {
        status: SessionStatus,
        result: String,
    },
}

pub struct TuiState {
    pub env_info: EnvSnapshot,
    pub stats: SessionMetrics,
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
    assistant_streaming: bool,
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
            stats: SessionMetrics {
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
            assistant_streaming: false,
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

    fn find_command_mut(&mut self, call_id: &str) -> Option<&mut CommandEntry> {
        self.entries.iter_mut().rev().find_map(|entry| match entry {
            TimelineEntry::Command(cmd) if cmd.call_id.as_deref() == Some(call_id) => Some(cmd),
            _ => None,
        })
    }

    pub fn apply_event(&mut self, event: &RuntimeEvent) {
        match event {
            RuntimeEvent::AssistantTextDelta(chunk) => {
                let cleaned = sanitize_terminal_text(chunk);
                if cleaned.is_empty() {
                    return;
                }
                if self.assistant_streaming {
                    if let Some(TimelineEntry::Assistant(buf)) = self.entries.last_mut() {
                        buf.push_str(&cleaned);
                        return;
                    }
                }
                self.assistant_streaming = true;
                self.entries.push(TimelineEntry::Assistant(cleaned));
            }
            RuntimeEvent::AssistantMessage {
                content,
                tool_calls,
                ..
            } => {
                let was_streaming = std::mem::replace(&mut self.assistant_streaming, false);
                if !was_streaming && (!content.is_empty() || tool_calls.is_empty()) {
                    self.entries
                        .push(TimelineEntry::Assistant(sanitize_terminal_text(content)));
                }
            }
            RuntimeEvent::ModelRetrying {
                attempt,
                delay_ms,
                reason,
            } => {
                self.push_notice(
                    NoticeKind::Warning,
                    format!("Retrying model (attempt {attempt}, {delay_ms}ms): {reason}"),
                );
            }
            RuntimeEvent::ToolCallStarted {
                call_id,
                tool_name,
                arguments,
            } => {
                let label = if tool_name == "bash" {
                    arguments
                        .get("command")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string()
                } else {
                    format!("[{tool_name}] {arguments}")
                };
                self.entries.push(TimelineEntry::Command(CommandEntry::new(
                    Some(call_id.clone()),
                    label,
                )));
            }
            RuntimeEvent::ToolOutputDelta {
                call_id,
                stream,
                chunk,
            } => {
                if let Some(cmd) = self.find_command_mut(call_id) {
                    cmd.streamed = true;
                    cmd.append_chunk(*stream, chunk);
                }
            }
            RuntimeEvent::ToolCallFinished {
                call_id, result, ..
            } => {
                if let Some(cmd) = self.find_command_mut(call_id) {
                    cmd.finish(result);
                }
            }
            RuntimeEvent::EnvHealthChanged(EnvHealth::Degraded { error, .. }) => {
                self.entries
                    .push(TimelineEntry::EnvError(sanitize_terminal_text(error)));
            }
            RuntimeEvent::MetricsUpdated(metrics) => {
                self.stats = metrics.clone();
            }
            RuntimeEvent::Warning(msg) => {
                self.push_notice(NoticeKind::Warning, msg);
            }
            RuntimeEvent::TurnFinished { status, summary } => {
                self.assistant_streaming = false;
                self.entries.push(TimelineEntry::Finished {
                    status: *status,
                    result: sanitize_terminal_text(summary),
                });
            }
            RuntimeEvent::TurnStarted
            | RuntimeEvent::ModelRequestStarted { .. }
            | RuntimeEvent::AssistantReasoningDelta(_)
            | RuntimeEvent::EnvHealthChanged(EnvHealth::Healthy | EnvHealth::Materializing) => {}
        }
    }

    pub fn load_resumed(&mut self, record: &SessionRecord) {
        self.stats = record.metrics.clone();
        self.session_id = Some(record.id.clone());

        let mut pending_calls: HashMap<String, usize> = HashMap::new();
        for msg in &record.messages {
            match msg {
                Message::System { .. } => {}
                Message::User { content, .. } => {
                    self.entries
                        .push(TimelineEntry::User(sanitize_terminal_text(content)));
                }
                Message::Assistant {
                    content,
                    tool_calls,
                    ..
                } => {
                    if !content.is_empty() {
                        self.entries
                            .push(TimelineEntry::Assistant(sanitize_terminal_text(content)));
                    }
                    for tc in tool_calls {
                        if tc.name == "bash" {
                            let cmd = tc
                                .arguments
                                .get("command")
                                .and_then(Value::as_str)
                                .unwrap_or("");
                            let idx = self.entries.len();
                            self.entries.push(TimelineEntry::Command(CommandEntry::new(
                                Some(tc.id.clone()),
                                cmd,
                            )));
                            pending_calls.insert(tc.id.clone(), idx);
                        }
                    }
                }
                Message::Tool {
                    call_id, result, ..
                } => {
                    if let Some(idx) = pending_calls.remove(call_id) {
                        if let Some(TimelineEntry::Command(entry)) = self.entries.get_mut(idx) {
                            entry.finish(result);
                        }
                    }
                }
            }
        }

        let summary = format!(
            "Resumed session ({}, status: {}).",
            record.id, record.status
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
