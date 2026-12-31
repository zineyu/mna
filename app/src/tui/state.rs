use std::collections::HashMap;

use ratatui::text::Line;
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

#[derive(Debug, Clone, Default)]
pub struct AssistantEntry {
    pub content: String,
    pub reasoning: String,
}

#[derive(Debug, Clone)]
pub struct CommandEntry {
    pub call_id: Option<String>,
    pub tool_name: String,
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
    pub fn new(
        call_id: Option<String>,
        tool_name: impl Into<String>,
        command: impl Into<String>,
    ) -> Self {
        Self {
            call_id,
            tool_name: tool_name.into(),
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
            ToolMetadata::Shell {
                exit_code,
                env_warning,
                ..
            } => {
                self.returncode = Some(*exit_code);
                self.env_warning = env_warning.as_deref().map(sanitize_terminal_text);
            }
            ToolMetadata::Generic { .. } => {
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
    Assistant(AssistantEntry),
    Command(CommandEntry),
    EnvError(String),
    Finished {
        status: SessionStatus,
        result: String,
    },
}

#[derive(Debug, Clone)]
pub struct CachedRender {
    pub width: usize,
    pub collapsed: bool,
    pub show_reasoning: bool,
    pub version: u64,
    pub lines: Vec<Line<'static>>,
}

#[derive(Debug, Clone)]
pub struct TimelineItem {
    pub entry: TimelineEntry,
    pub version: u64,
    pub cache: Option<CachedRender>,
}

impl TimelineItem {
    pub fn new(entry: TimelineEntry) -> Self {
        Self {
            entry,
            version: 0,
            cache: None,
        }
    }

    pub fn touch(&mut self) {
        self.version = self.version.wrapping_add(1);
    }

    pub fn cache_matches(&self, width: usize, collapsed: bool, show_reasoning: bool) -> bool {
        self.cache.as_ref().is_some_and(|c| {
            c.width == width
                && c.collapsed == collapsed
                && c.show_reasoning == show_reasoning
                && c.version == self.version
        })
    }
}

#[allow(clippy::struct_excessive_bools)]
pub struct TuiState {
    pub env_info: EnvSnapshot,
    pub env_health: EnvHealth,
    pub stats: SessionMetrics,
    pub step_limit: usize,
    pub cost_limit: f64,
    pub session_id: Option<String>,
    pub phase: RunPhase,
    pub entries: Vec<TimelineItem>,
    pub input: InputState,
    pub scroll_offset: usize,
    pub follow: bool,
    pub total_visual_lines: usize,
    pub viewport_height: usize,
    pub collapse_outputs: bool,
    pub show_reasoning: bool,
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
            env_health: EnvHealth::Healthy,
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
            show_reasoning: true,
            spinner_idx: 0,
            status_hint: None,
            assistant_streaming: false,
        }
    }

    pub fn push_notice(&mut self, kind: NoticeKind, text: impl Into<String>) {
        self.entries.push(TimelineItem::new(TimelineEntry::Notice {
            kind,
            text: sanitize_terminal_text(&text.into()),
        }));
    }

    pub fn push_user_message(&mut self, text: impl Into<String>) {
        self.entries.push(TimelineItem::new(TimelineEntry::User(
            sanitize_terminal_text(&text.into()),
        )));
    }

    fn find_command_mut(&mut self, call_id: &str) -> Option<&mut TimelineItem> {
        self.entries
            .iter_mut()
            .rev()
            .find(|item| match &item.entry {
                TimelineEntry::Command(cmd) => cmd.call_id.as_deref() == Some(call_id),
                _ => false,
            })
    }

    fn ensure_streaming_assistant(&mut self) -> &mut TimelineItem {
        if self.assistant_streaming
            && matches!(
                self.entries.last().map(|i| &i.entry),
                Some(TimelineEntry::Assistant(_))
            )
        {
            return self.entries.last_mut().expect("checked last");
        }
        self.assistant_streaming = true;
        self.entries
            .push(TimelineItem::new(TimelineEntry::Assistant(
                AssistantEntry::default(),
            )));
        self.entries.last_mut().expect("just pushed")
    }

    #[allow(clippy::too_many_lines)]
    pub fn apply_event(&mut self, event: &RuntimeEvent) {
        match event {
            RuntimeEvent::AssistantReasoningDelta(chunk) => {
                let cleaned = sanitize_terminal_text(chunk);
                if cleaned.is_empty() {
                    return;
                }
                let item = self.ensure_streaming_assistant();
                if let TimelineEntry::Assistant(entry) = &mut item.entry {
                    entry.reasoning.push_str(&cleaned);
                    item.touch();
                }
            }
            RuntimeEvent::AssistantTextDelta(chunk) => {
                let cleaned = sanitize_terminal_text(chunk);
                if cleaned.is_empty() {
                    return;
                }
                let item = self.ensure_streaming_assistant();
                if let TimelineEntry::Assistant(entry) = &mut item.entry {
                    entry.content.push_str(&cleaned);
                    item.touch();
                }
            }
            RuntimeEvent::AssistantMessage {
                content,
                reasoning,
                tool_calls,
            } => {
                let was_streaming = std::mem::replace(&mut self.assistant_streaming, false);
                if was_streaming {
                    if let Some(item) = self.entries.last_mut() {
                        if let TimelineEntry::Assistant(entry) = &mut item.entry {
                            let mut changed = false;
                            if entry.content.is_empty() && !content.is_empty() {
                                entry.content = sanitize_terminal_text(content);
                                changed = true;
                            }
                            if entry.reasoning.is_empty() {
                                if let Some(rc) = reasoning.as_deref().filter(|s| !s.is_empty()) {
                                    entry.reasoning = sanitize_terminal_text(rc);
                                    changed = true;
                                }
                            }
                            if changed {
                                item.touch();
                            }
                        }
                    }
                } else if !content.is_empty() || reasoning.is_some() || tool_calls.is_empty() {
                    self.entries
                        .push(TimelineItem::new(TimelineEntry::Assistant(
                            AssistantEntry {
                                content: sanitize_terminal_text(content),
                                reasoning: reasoning
                                    .as_deref()
                                    .map(sanitize_terminal_text)
                                    .unwrap_or_default(),
                            },
                        )));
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
                let label = if tool_name == "shell" || tool_name == "bash" {
                    arguments
                        .get("command")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string()
                } else {
                    arguments.to_string()
                };
                self.entries.push(TimelineItem::new(TimelineEntry::Command(
                    CommandEntry::new(Some(call_id.clone()), tool_name.clone(), label),
                )));
            }
            RuntimeEvent::ToolOutputDelta {
                call_id,
                stream,
                chunk,
            } => {
                if let Some(item) = self.find_command_mut(call_id) {
                    if let TimelineEntry::Command(cmd) = &mut item.entry {
                        cmd.streamed = true;
                        cmd.append_chunk(*stream, chunk);
                        item.touch();
                    }
                }
            }
            RuntimeEvent::ToolCallFinished {
                call_id, result, ..
            } => {
                if let Some(item) = self.find_command_mut(call_id) {
                    if let TimelineEntry::Command(cmd) = &mut item.entry {
                        cmd.finish(result);
                        item.touch();
                    }
                }
            }
            RuntimeEvent::EnvHealthChanged(health) => {
                self.env_health = health.clone();
                if let EnvHealth::Degraded { error, .. } = health {
                    self.entries.push(TimelineItem::new(TimelineEntry::EnvError(
                        sanitize_terminal_text(error),
                    )));
                }
            }
            RuntimeEvent::MetricsUpdated(metrics) => {
                self.stats = metrics.clone();
            }
            RuntimeEvent::Warning(msg) => {
                self.push_notice(NoticeKind::Warning, msg);
            }
            RuntimeEvent::TurnFinished { status, summary } => {
                self.assistant_streaming = false;
                self.entries
                    .push(TimelineItem::new(TimelineEntry::Finished {
                        status: *status,
                        result: sanitize_terminal_text(summary),
                    }));
            }
            RuntimeEvent::TurnStarted | RuntimeEvent::ModelRequestStarted { .. } => {}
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
                    self.entries.push(TimelineItem::new(TimelineEntry::User(
                        sanitize_terminal_text(content),
                    )));
                }
                Message::Assistant {
                    content,
                    reasoning,
                    tool_calls,
                    ..
                } => {
                    if !content.is_empty() || reasoning.is_some() {
                        self.entries
                            .push(TimelineItem::new(TimelineEntry::Assistant(
                                AssistantEntry {
                                    content: sanitize_terminal_text(content),
                                    reasoning: reasoning
                                        .as_deref()
                                        .map(sanitize_terminal_text)
                                        .unwrap_or_default(),
                                },
                            )));
                    }
                    for tc in tool_calls {
                        if tc.name == "shell" || tc.name == "bash" {
                            let cmd = tc
                                .arguments
                                .get("command")
                                .and_then(Value::as_str)
                                .unwrap_or("");
                            let idx = self.entries.len();
                            self.entries.push(TimelineItem::new(TimelineEntry::Command(
                                CommandEntry::new(Some(tc.id.clone()), tc.name.clone(), cmd),
                            )));
                            pending_calls.insert(tc.id.clone(), idx);
                        }
                    }
                }
                Message::Tool {
                    call_id, result, ..
                } => {
                    if let Some(idx) = pending_calls.remove(call_id) {
                        if let Some(item) = self.entries.get_mut(idx) {
                            if let TimelineEntry::Command(entry) = &mut item.entry {
                                entry.finish(result);
                                item.touch();
                            }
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

    pub fn toggle_reasoning(&mut self) {
        self.show_reasoning = !self.show_reasoning;
    }

    pub fn tick_spinner(&mut self) {
        self.spinner_idx = (self.spinner_idx + 1) % SPINNER_FRAMES.len();
    }

    pub fn spinner_frame(&self) -> &'static str {
        SPINNER_FRAMES[self.spinner_idx % SPINNER_FRAMES.len()]
    }
}
