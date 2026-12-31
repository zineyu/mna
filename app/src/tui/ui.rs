use std::path::Path;

use ratatui::layout::{Constraint, Layout, Margin, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{
    Block, Borders, Paragraph, Scrollbar, ScrollbarOrientation, ScrollbarState,
};
use ratatui::Frame;

use crate::core::{EnvHealth, OutputStream, SessionStatus};
use crate::tui::state::{
    AssistantEntry, CachedRender, CommandEntry, NoticeKind, RunPhase, TimelineEntry, TuiState,
};

const MIN_INPUT_HEIGHT: u16 = 3;
const MAX_INPUT_HEIGHT: u16 = 6;

pub fn render(frame: &mut Frame, state: &mut TuiState) {
    let input_lines = state.input.text().split('\n').count();
    let input_height = u16::try_from(input_lines.saturating_add(2))
        .unwrap_or(MAX_INPUT_HEIGHT)
        .clamp(MIN_INPUT_HEIGHT, MAX_INPUT_HEIGHT);

    let chunks = Layout::vertical([
        Constraint::Length(3),
        Constraint::Min(5),
        Constraint::Length(input_height),
        Constraint::Length(1),
    ])
    .split(frame.area());

    render_header(frame, chunks[0], state);
    render_timeline(frame, chunks[1], state);
    render_input(frame, chunks[2], state);
    render_footer(frame, chunks[3], state);
}

fn nix_badge(state: &TuiState) -> Span<'static> {
    let base = if state.env_info.nix_pure {
        "nix:pure"
    } else {
        "nix"
    };
    match &state.env_health {
        EnvHealth::Healthy => Span::raw(format!("({base})")),
        EnvHealth::Materializing => Span::styled(
            format!("({base}:building)"),
            Style::default().fg(Color::Cyan),
        ),
        EnvHealth::Degraded { .. } => Span::styled(
            format!("({base}:degraded)"),
            Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
        ),
    }
}

fn render_header(frame: &mut Frame, area: Rect, state: &TuiState) {
    let (badge, badge_style) = phase_badge(state);
    let project_name = Path::new(&state.env_info.project_root)
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or(&state.env_info.project_root);
    let steps = if state.step_limit > 0 {
        format!("{}/{}", state.stats.n_calls, state.step_limit)
    } else {
        state.stats.n_calls.to_string()
    };
    let cost = if state.cost_limit > 0.0 {
        format!("${:.4}/${:.2}", state.stats.cost_usd, state.cost_limit)
    } else {
        format!("${:.4}", state.stats.cost_usd)
    };
    let session = state.session_id.as_deref().unwrap_or("new");
    let tokens = format!(
        "tok:{}/{}/{}",
        state.stats.prompt_tokens, state.stats.cached_tokens, state.stats.completion_tokens
    );

    let line = Line::from(vec![
        Span::styled(
            " mna ",
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw("│ "),
        Span::styled(badge, badge_style),
        Span::raw(" │ "),
        Span::styled(
            state.stats.model_name.clone(),
            Style::default().fg(Color::White),
        ),
        Span::raw(format!(" │ step:{steps} │ {tokens} │ {cost} │ ")),
        Span::styled(project_name.to_string(), Style::default().fg(Color::Yellow)),
        Span::raw(" "),
        nix_badge(state),
        Span::raw(format!(" │ id:{session}")),
    ]);

    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::DarkGray));
    let header = Paragraph::new(line).block(block);
    frame.render_widget(header, area);
}

fn phase_badge(state: &TuiState) -> (String, Style) {
    let base_style = Style::default().add_modifier(Modifier::BOLD);
    match state.phase {
        RunPhase::Idle => ("IDLE".to_string(), base_style.fg(Color::Green)),
        RunPhase::Running => (
            format!("{} RUNNING", state.spinner_frame()),
            base_style.fg(Color::Cyan),
        ),
        RunPhase::Cancelling => (
            format!("{} CANCELLING", state.spinner_frame()),
            base_style.fg(Color::Yellow),
        ),
        RunPhase::Finished(SessionStatus::Submitted) => {
            ("SUBMITTED".to_string(), base_style.fg(Color::Green))
        }
        RunPhase::Finished(SessionStatus::LimitsExceeded) => {
            ("LIMITS".to_string(), base_style.fg(Color::Yellow))
        }
        RunPhase::Finished(SessionStatus::Cancelled) => {
            ("CANCELLED".to_string(), base_style.fg(Color::Yellow))
        }
        RunPhase::Finished(SessionStatus::Error) => {
            ("ERROR".to_string(), base_style.fg(Color::Red))
        }
        RunPhase::Finished(SessionStatus::Running) => {
            ("RUNNING".to_string(), base_style.fg(Color::Cyan))
        }
    }
}

fn render_timeline(frame: &mut Frame, area: Rect, state: &mut TuiState) {
    let mut title = String::from(" Conversation ");
    if state.collapse_outputs {
        title.push_str("[COLLAPSED] ");
    }
    if !state.show_reasoning {
        title.push_str("[NO THINK] ");
    }
    if !state.follow {
        title.push_str("[SCROLL - End to follow] ");
    }

    let block = Block::default()
        .title(title)
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::DarkGray));
    let inner = block.inner(area);
    frame.render_widget(block, area);

    if inner.width == 0 || inner.height == 0 {
        return;
    }

    let inner_width = usize::from(inner.width);
    let viewport_height = usize::from(inner.height);

    if state.entries.is_empty() {
        let placeholder = vec![
            Line::from(Span::styled(
                "Ready. Type a task below and press Enter to start.",
                Style::default()
                    .fg(Color::DarkGray)
                    .add_modifier(Modifier::ITALIC),
            )),
            Line::from(Span::styled(
                "Commands: /help  /status  /clear  /continue  /quit",
                Style::default().fg(Color::DarkGray),
            )),
        ];
        state.sync_scroll_metrics(placeholder.len(), viewport_height);
        frame.render_widget(Paragraph::new(placeholder), inner);
        return;
    }

    let collapsed = state.collapse_outputs;
    let show_reasoning = state.show_reasoning;
    let mut total_lines = 0usize;

    for item in &mut state.entries {
        if !item.cache_matches(inner_width, collapsed, show_reasoning) {
            let mut logical = build_entry_lines(&item.entry, collapsed, show_reasoning);
            logical.push(Line::default());
            let wrapped = wrap_lines(logical, inner_width);
            item.cache = Some(CachedRender {
                width: inner_width,
                collapsed,
                show_reasoning,
                version: item.version,
                lines: wrapped,
            });
        }
        if let Some(cached) = &item.cache {
            total_lines += cached.lines.len();
        }
    }

    state.sync_scroll_metrics(total_lines, viewport_height);
    let start = state.scroll_offset.min(total_lines);
    let end = (start + viewport_height).min(total_lines);

    let mut visible = Vec::with_capacity(end.saturating_sub(start));
    let mut cursor = 0usize;
    for item in &state.entries {
        let Some(cached) = &item.cache else {
            continue;
        };
        let len = cached.lines.len();
        let item_end = cursor + len;
        if item_end <= start {
            cursor = item_end;
            continue;
        }
        if cursor >= end {
            break;
        }
        let slice_start = start.saturating_sub(cursor);
        let slice_end = (end - cursor).min(len);
        visible.extend_from_slice(&cached.lines[slice_start..slice_end]);
        cursor = item_end;
    }

    frame.render_widget(Paragraph::new(visible), inner);

    if total_lines > viewport_height {
        let mut scrollbar_state =
            ScrollbarState::new(total_lines.saturating_sub(viewport_height)).position(start);
        let scrollbar = Scrollbar::new(ScrollbarOrientation::VerticalRight)
            .begin_symbol(None)
            .end_symbol(None);
        let scrollbar_area = area.inner(Margin {
            vertical: 1,
            horizontal: 0,
        });
        frame.render_stateful_widget(scrollbar, scrollbar_area, &mut scrollbar_state);
    }
}

fn build_entry_lines(
    entry: &TimelineEntry,
    collapse_outputs: bool,
    show_reasoning: bool,
) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    match entry {
        TimelineEntry::Notice { kind, text } => push_notice_lines(&mut lines, *kind, text),
        TimelineEntry::User(text) => push_role_block(&mut lines, "You", Color::Blue, text),
        TimelineEntry::Assistant(assistant) => {
            push_assistant_lines(&mut lines, assistant, show_reasoning);
        }
        TimelineEntry::Command(cmd) => {
            push_command_lines(&mut lines, cmd, collapse_outputs);
        }
        TimelineEntry::EnvError(err) => {
            push_role_block(&mut lines, "Nix Environment Error", Color::Red, err);
        }
        TimelineEntry::Finished { status, result } => {
            let color = match status {
                SessionStatus::Submitted => Color::Green,
                SessionStatus::LimitsExceeded | SessionStatus::Cancelled => Color::Yellow,
                SessionStatus::Error => Color::Red,
                SessionStatus::Running => Color::Cyan,
            };
            let header = format!("=== Finished ({status}) ===");
            let body = if result.is_empty() {
                "<empty>"
            } else {
                result.as_str()
            };
            push_role_block(&mut lines, &header, color, body);
        }
    }
    lines
}

fn push_assistant_lines(
    lines: &mut Vec<Line<'static>>,
    entry: &AssistantEntry,
    show_reasoning: bool,
) {
    if !entry.reasoning.is_empty() {
        if show_reasoning {
            let think_style = Style::default()
                .fg(Color::DarkGray)
                .add_modifier(Modifier::ITALIC);
            lines.push(Line::from(Span::styled("── Thinking ──", think_style)));
            for row in entry.reasoning.split('\n') {
                lines.push(Line::from(Span::styled(format!("  {row}"), think_style)));
            }
        } else {
            lines.push(Line::from(Span::styled(
                "  (thinking hidden, Ctrl+R to show)",
                Style::default().fg(Color::DarkGray),
            )));
        }
    }
    if !entry.content.is_empty() || entry.reasoning.is_empty() {
        push_role_block(lines, "Agent", Color::Cyan, &entry.content);
    }
}

fn push_notice_lines(lines: &mut Vec<Line<'static>>, kind: NoticeKind, text: &str) {
    let (prefix, color) = match kind {
        NoticeKind::Info => ("[info]", Color::Cyan),
        NoticeKind::Warning => ("[warn]", Color::Yellow),
        NoticeKind::Error => ("[error]", Color::Red),
    };
    let mut text_lines = text.split('\n');
    if let Some(first) = text_lines.next() {
        lines.push(Line::from(vec![
            Span::styled(
                format!("{prefix} "),
                Style::default().fg(color).add_modifier(Modifier::BOLD),
            ),
            Span::styled(first.to_string(), Style::default().fg(color)),
        ]));
    }
    for rest in text_lines {
        lines.push(Line::from(Span::styled(
            format!("  {rest}"),
            Style::default().fg(color),
        )));
    }
}

fn push_role_block(lines: &mut Vec<Line<'static>>, label: &str, color: Color, text: &str) {
    lines.push(Line::from(Span::styled(
        format!("── {label} ──"),
        Style::default().fg(color).add_modifier(Modifier::BOLD),
    )));
    for row in text.split('\n') {
        lines.push(Line::from(row.to_string()));
    }
}

fn push_command_lines(lines: &mut Vec<Line<'static>>, cmd: &CommandEntry, collapse_outputs: bool) {
    let status_span = if cmd.finished {
        let rc = cmd.returncode.unwrap_or(0);
        let style = if rc == 0 {
            Style::default()
                .fg(Color::Green)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(Color::Red).add_modifier(Modifier::BOLD)
        };
        Span::styled(format!(" [rc={rc}]"), style)
    } else {
        Span::styled(" [running]", Style::default().fg(Color::Yellow))
    };

    let prefix = if cmd.tool_name == "shell" || cmd.tool_name == "bash" {
        "$ ".to_string()
    } else {
        format!("[{}] ", cmd.tool_name)
    };
    let first_line = cmd.command.split('\n').next().unwrap_or("");
    let mut header_spans = vec![
        Span::styled(
            prefix,
            Style::default()
                .fg(Color::Magenta)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            first_line.to_string(),
            Style::default()
                .fg(Color::White)
                .add_modifier(Modifier::BOLD),
        ),
    ];
    if cmd.command.contains('\n') {
        header_spans.push(Span::styled(" ...", Style::default().fg(Color::DarkGray)));
    }
    header_spans.push(status_span);
    lines.push(Line::from(header_spans));

    if let Some(warning) = &cmd.env_warning {
        lines.push(Line::from(vec![
            Span::styled(
                "  warning: ",
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(warning.clone(), Style::default().fg(Color::Yellow)),
        ]));
    }

    let total = cmd.total_lines();
    if collapse_outputs {
        if total > 0 || cmd.truncated_lines > 0 {
            let shown = total + cmd.truncated_lines;
            lines.push(Line::from(Span::styled(
                format!("  ({shown} lines hidden, Ctrl+O to expand)"),
                Style::default().fg(Color::DarkGray),
            )));
        }
        return;
    }

    if cmd.truncated_lines > 0 {
        lines.push(Line::from(Span::styled(
            format!("  ... ({} earlier lines truncated)", cmd.truncated_lines),
            Style::default().fg(Color::DarkGray),
        )));
    }

    if total == 0 && cmd.finished {
        lines.push(Line::from(Span::styled(
            "  <no output>",
            Style::default().fg(Color::DarkGray),
        )));
        return;
    }

    for out_line in &cmd.lines {
        push_output_line(lines, out_line.stream, &out_line.text);
    }
    if let Some(partial) = &cmd.partial {
        push_output_line(lines, partial.stream, &partial.text);
    }
}

fn push_output_line(lines: &mut Vec<Line<'static>>, stream: OutputStream, text: &str) {
    let style = match stream {
        OutputStream::Stdout => Style::default().fg(Color::Gray),
        OutputStream::Stderr => Style::default().fg(Color::LightRed),
    };
    lines.push(Line::from(Span::styled(format!("  {text}"), style)));
}

fn render_input(frame: &mut Frame, area: Rect, state: &TuiState) {
    let (title, border_color) = if state.phase.is_busy() {
        (" Input (busy — Esc/Ctrl+C to cancel) ", Color::DarkGray)
    } else {
        (" Task / Follow-up ", Color::Cyan)
    };
    let block = Block::default()
        .title(title)
        .borders(Borders::ALL)
        .border_style(Style::default().fg(border_color));
    let inner = block.inner(area);

    let (cursor_row, cursor_col) = state.input.cursor_row_col();
    let inner_h = usize::from(inner.height);
    let inner_w = usize::from(inner.width);
    let v_scroll = (cursor_row + 1).saturating_sub(inner_h);
    let h_scroll = (cursor_col + 1).saturating_sub(inner_w);

    let v_scroll_u16 = u16::try_from(v_scroll).unwrap_or(u16::MAX);
    let h_scroll_u16 = u16::try_from(h_scroll).unwrap_or(u16::MAX);

    let input_widget = Paragraph::new(state.input.text())
        .style(if state.phase.is_busy() {
            Style::default().fg(Color::DarkGray)
        } else {
            Style::default().fg(Color::White)
        })
        .scroll((v_scroll_u16, h_scroll_u16))
        .block(block);
    frame.render_widget(input_widget, area);

    if !state.phase.is_busy() && inner.width > 0 && inner.height > 0 {
        let vis_row = cursor_row.saturating_sub(v_scroll).min(inner_h - 1);
        let vis_col = cursor_col.saturating_sub(h_scroll).min(inner_w - 1);
        let x = inner.x + u16::try_from(vis_col).unwrap_or(0);
        let y = inner.y + u16::try_from(vis_row).unwrap_or(0);
        frame.set_cursor_position((x, y));
    }
}

fn render_footer(frame: &mut Frame, area: Rect, state: &TuiState) {
    let hints = if state.phase.is_busy() {
        "Esc / Ctrl+C: Cancel | PgUp/PgDn: Scroll | Ctrl+O: Fold output | Ctrl+R: Reasoning | Ctrl+L: Follow"
    } else {
        "Enter: Send | Shift+Enter: Newline | PgUp/PgDn: Scroll | Ctrl+O: Fold output | Ctrl+R: Reasoning | Ctrl+L: Follow | /help | Ctrl+C: Quit"
    };
    let text = match state.status_hint.as_deref() {
        Some(status) if !status.is_empty() => format!(" {status}  │  {hints}"),
        _ => format!(" {hints}"),
    };
    let footer = Paragraph::new(text).style(Style::default().fg(Color::DarkGray).bg(Color::Reset));
    frame.render_widget(footer, area);
}

pub fn wrap_lines(lines: Vec<Line<'static>>, max_width: usize) -> Vec<Line<'static>> {
    if max_width == 0 {
        return lines;
    }

    let mut wrapped = Vec::with_capacity(lines.len());
    let mut utf8_buf = [0u8; 4];

    for line in lines {
        if line.spans.is_empty() {
            wrapped.push(Line::default());
            continue;
        }

        let mut current_spans: Vec<Span<'static>> = Vec::new();
        let mut current_width = 0usize;

        for span in line.spans {
            let style = span.style;
            let content = span.content;
            if content.is_empty() {
                continue;
            }

            let mut segment = String::new();
            for ch in content.chars() {
                let ch_str = ch.encode_utf8(&mut utf8_buf);
                let ch_width = Span::raw(&*ch_str).width();

                if current_width + ch_width > max_width && current_width > 0 {
                    if !segment.is_empty() {
                        current_spans.push(Span::styled(std::mem::take(&mut segment), style));
                    }
                    wrapped.push(Line::from(std::mem::take(&mut current_spans)));
                    current_width = 0;
                }

                segment.push(ch);
                current_width += ch_width;
            }

            if !segment.is_empty() {
                current_spans.push(Span::styled(segment, style));
            }
        }

        if !current_spans.is_empty() || wrapped.is_empty() {
            wrapped.push(Line::from(current_spans));
        }
    }

    wrapped
}
