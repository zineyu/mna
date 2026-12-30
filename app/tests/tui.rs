use std::fmt::Write as _;

use clap::Parser;
use mini_nix_agent::cli::{Cli, Commands};
use mini_nix_agent::core::{
    EnvHealth, EnvSnapshot, Message, OutputStream, RuntimeEvent, SessionMetrics, SessionRecord,
    SessionStatus, ToolCall, ToolResult,
};
use mini_nix_agent::tui::input::InputState;
use mini_nix_agent::tui::state::{
    sanitize_terminal_text, RunPhase, TimelineEntry, TuiState, MAX_COMMAND_OUTPUT_LINES,
};
use mini_nix_agent::tui::ui;
use ratatui::backend::TestBackend;
use ratatui::Terminal;
use serde_json::json;

fn fake_env_info() -> EnvSnapshot {
    EnvSnapshot {
        cwd: "/workspace/my-repo".to_string(),
        project_root: "/workspace/my-repo".to_string(),
        is_git_project: true,
        agent_flake_nix: "/workspace/my-repo/.mini-nix-agent/flake.nix".to_string(),
        project_flake_uri: "git+file:///workspace/my-repo".to_string(),
        devshell_attr: "default".to_string(),
        nix_pure: false,
        env_type: "nix".to_string(),
        system: "Linux".to_string(),
        release: "6.x".to_string(),
        machine: "x86_64".to_string(),
    }
}

fn buffer_text(terminal: &Terminal<TestBackend>) -> String {
    let buf = terminal.backend().buffer();
    let mut out = String::new();
    for y in 0..buf.area.height {
        for x in 0..buf.area.width {
            out.push_str(buf[(x, y)].symbol());
        }
        out.push('\n');
    }
    out
}

#[test]
fn cli_parses_tui_subcommand_and_run_tui_flag() {
    let tui_bare = Cli::try_parse_from(["mini-nix-agent", "tui"]).expect("tui should parse");
    match tui_bare.command {
        Commands::Tui(args) => {
            assert!(args.task.is_none());
            assert!(!args.common.nix.pure);
        }
        other => panic!("expected Tui command, got {other:?}"),
    }

    let tui_opts = Cli::try_parse_from([
        "mini-nix-agent",
        "tui",
        "-t",
        "hello",
        "--model",
        "claude-sonnet-4",
        "--pure",
    ])
    .expect("tui with options should parse");
    match tui_opts.command {
        Commands::Tui(args) => {
            assert_eq!(args.task.as_deref(), Some("hello"));
            assert_eq!(args.common.model, "claude-sonnet-4");
            assert!(args.common.nix.pure);
        }
        other => panic!("expected Tui command, got {other:?}"),
    }

    let run_tui = Cli::try_parse_from(["mini-nix-agent", "run", "--tui", "-t", "hi"])
        .expect("run --tui should parse");
    match run_tui.command {
        Commands::Run(args) => {
            assert!(args.tui);
            assert_eq!(args.task.as_deref(), Some("hi"));
        }
        other => panic!("expected Run command, got {other:?}"),
    }

    assert!(
        Cli::try_parse_from(["mini-nix-agent", "run", "--tui", "--no-interactive"]).is_err(),
        "--tui and --no-interactive should conflict"
    );
}

#[test]
fn input_state_handles_utf8_editing_and_cursor_metrics() {
    let mut input = InputState::new();
    input.insert_str("你好a\r\nworld");
    assert_eq!(input.text(), "你好a\nworld");
    assert_eq!(input.cursor_row_col(), (1, 5));

    input.move_home();
    assert_eq!(input.cursor_row_col(), (0, 0));

    input.move_right();
    input.move_right();
    assert_eq!(input.cursor_row_col(), (0, 4));

    input.insert_char('!');
    assert_eq!(input.text(), "你好!a\nworld");
    assert_eq!(input.cursor_row_col(), (0, 5));

    input.backspace();
    assert_eq!(input.text(), "你好a\nworld");

    input.delete();
    assert_eq!(input.text(), "你好\nworld");

    input.move_end();
    input.delete_prev_word();
    assert_eq!(input.text(), "你好\n");

    input.insert_str("foo bar");
    input.clear_before_cursor();
    assert!(input.is_empty());

    input.insert_str("测试\r换行");
    assert_eq!(input.take(), "测试\n换行");
    assert!(input.is_empty());
    assert_eq!(input.cursor(), 0);
}

#[test]
fn sanitize_strips_ansi_and_control_characters() {
    let raw = "\x1b[32mhello\x1b[0m\t\x1b]0;title\x07world\r\nfoo\x08bar";
    assert_eq!(sanitize_terminal_text(raw), "hello    world\nfoobar");
}

#[test]
#[allow(clippy::too_many_lines)]
fn tui_state_applies_events_truncates_and_scrolls() {
    let mut state = TuiState::new(
        fake_env_info(),
        "gpt-4o".to_string(),
        "openai".to_string(),
        30,
        3.0,
    );
    state.push_user_message("check files");
    state.apply_event(&RuntimeEvent::AssistantTextDelta("Let me ".to_string()));
    state.apply_event(&RuntimeEvent::AssistantTextDelta("check.".to_string()));
    state.apply_event(&RuntimeEvent::AssistantMessage {
        content: "Let me check.".to_string(),
        reasoning: None,
        tool_calls: Vec::new(),
    });
    assert!(matches!(&state.entries[1], TimelineEntry::Assistant(s) if s == "Let me check."));

    state.apply_event(&RuntimeEvent::ToolCallStarted {
        call_id: "c1".to_string(),
        tool_name: "bash".to_string(),
        arguments: json!({ "command": "ls -la" }),
    });
    state.apply_event(&RuntimeEvent::ToolOutputDelta {
        call_id: "c1".to_string(),
        stream: OutputStream::Stdout,
        chunk: "\x1b[34mREADME.md\x1b[0m\n".to_string(),
    });
    state.apply_event(&RuntimeEvent::ToolOutputDelta {
        call_id: "c1".to_string(),
        stream: OutputStream::Stderr,
        chunk: "warn line".to_string(),
    });
    state.apply_event(&RuntimeEvent::ToolCallFinished {
        call_id: "c1".to_string(),
        tool_name: "bash".to_string(),
        result: ToolResult::bash("", 0, Some("using LKG shell".to_string()), 0, 0),
    });

    match &state.entries[2] {
        TimelineEntry::Command(cmd) => {
            assert!(cmd.finished);
            assert!(cmd.streamed);
            assert_eq!(cmd.returncode, Some(0));
            assert_eq!(cmd.env_warning.as_deref(), Some("using LKG shell"));
            assert_eq!(cmd.lines.len(), 2);
            assert_eq!(cmd.lines[0].text, "README.md");
            assert_eq!(cmd.lines[0].stream, OutputStream::Stdout);
            assert_eq!(cmd.lines[1].text, "warn line");
            assert_eq!(cmd.lines[1].stream, OutputStream::Stderr);
        }
        other => panic!("expected command entry, got {other:?}"),
    }

    // Non-streamed command output is populated on ToolCallFinished.
    state.apply_event(&RuntimeEvent::ToolCallStarted {
        call_id: "c2".to_string(),
        tool_name: "bash".to_string(),
        arguments: json!({ "command": "echo hi" }),
    });
    state.apply_event(&RuntimeEvent::ToolCallFinished {
        call_id: "c2".to_string(),
        tool_name: "bash".to_string(),
        result: ToolResult::bash("hi\n", 0, None, 0, 0),
    });
    match state.entries.last().unwrap() {
        TimelineEntry::Command(cmd) => {
            assert!(!cmd.streamed);
            assert_eq!(cmd.lines.len(), 1);
            assert_eq!(cmd.lines[0].text, "hi");
        }
        other => panic!("expected command entry, got {other:?}"),
    }

    // Truncation keeps at most MAX_COMMAND_OUTPUT_LINES lines.
    state.apply_event(&RuntimeEvent::ToolCallStarted {
        call_id: "c3".to_string(),
        tool_name: "bash".to_string(),
        arguments: json!({ "command": "seq big" }),
    });
    let mut big = String::new();
    for i in 0..(MAX_COMMAND_OUTPUT_LINES + 50) {
        let _ = writeln!(big, "line-{i}");
    }
    state.apply_event(&RuntimeEvent::ToolOutputDelta {
        call_id: "c3".to_string(),
        stream: OutputStream::Stdout,
        chunk: big,
    });
    match state.entries.last().unwrap() {
        TimelineEntry::Command(cmd) => {
            assert_eq!(cmd.lines.len(), MAX_COMMAND_OUTPUT_LINES);
            assert_eq!(cmd.truncated_lines, 50);
            assert_eq!(cmd.lines[0].text, "line-50");
        }
        other => panic!("expected command entry, got {other:?}"),
    }

    state.apply_event(&RuntimeEvent::EnvHealthChanged(EnvHealth::Degraded {
        source: mini_nix_agent::core::FlakeSource::Agent,
        flake_path: "/x".to_string(),
        error: "syntax error".to_string(),
    }));
    state.apply_event(&RuntimeEvent::MetricsUpdated(SessionMetrics {
        provider: "openai".to_string(),
        model_name: "gpt-4o".to_string(),
        n_calls: 2,
        prompt_tokens: 100,
        cached_tokens: 20,
        completion_tokens: 30,
        cost_usd: 0.0125,
    }));
    state.apply_event(&RuntimeEvent::TurnFinished {
        status: SessionStatus::Submitted,
        summary: "all good".to_string(),
    });
    assert_eq!(state.stats.n_calls, 2);

    // Scroll & auto-follow behavior.
    state.sync_scroll_metrics(100, 20);
    assert!(state.follow);
    assert_eq!(state.scroll_offset, 80);

    state.scroll_up(10);
    assert!(!state.follow);
    assert_eq!(state.scroll_offset, 70);

    state.scroll_down(5);
    assert!(!state.follow);
    assert_eq!(state.scroll_offset, 75);

    state.scroll_to_bottom();
    assert!(state.follow);
    assert_eq!(state.scroll_offset, 80);

    state.toggle_collapse_outputs();
    assert!(state.collapse_outputs);
}

#[test]
fn tui_state_load_resumed_replays_structured_tool_results() {
    let record = SessionRecord {
        id: "s-123".to_string(),
        task: "fix bug".to_string(),
        project_root: "/workspace/my-repo".to_string(),
        status: SessionStatus::LimitsExceeded,
        summary: String::new(),
        metrics: SessionMetrics {
            provider: "openai".to_string(),
            model_name: "gpt-4o".to_string(),
            n_calls: 1,
            prompt_tokens: 50,
            cached_tokens: 0,
            completion_tokens: 10,
            cost_usd: 0.005,
        },
        env: fake_env_info(),
        messages: vec![
            Message::system("system prompt", 0.0),
            Message::user("fix bug", 1.0),
            Message::assistant(
                "Running tests.",
                None,
                Vec::new(),
                vec![ToolCall {
                    id: "tc1".to_string(),
                    name: "bash".to_string(),
                    arguments: json!({ "command": "cargo test" }),
                    thought_signatures: None,
                }],
                None,
                2.0,
            ),
            Message::tool(
                "tc1",
                "bash",
                ToolResult::bash("ok\n", 0, Some("fallback active".to_string()), 0, 0),
                3.0,
            ),
        ],
        created_at: 0.0,
        updated_at: 3.0,
    };

    let mut state = TuiState::new(
        fake_env_info(),
        "gpt-4o".to_string(),
        "openai".to_string(),
        30,
        3.0,
    );
    state.load_resumed(&record);

    assert_eq!(state.session_id.as_deref(), Some("s-123"));
    assert_eq!(state.stats.n_calls, 1);
    assert!(matches!(state.entries[0], TimelineEntry::User(_)));
    assert!(matches!(state.entries[1], TimelineEntry::Assistant(_)));
    match &state.entries[2] {
        TimelineEntry::Command(cmd) => {
            assert_eq!(cmd.command, "cargo test");
            assert!(cmd.finished);
            assert_eq!(cmd.returncode, Some(0));
            assert_eq!(cmd.env_warning.as_deref(), Some("fallback active"));
            assert_eq!(cmd.lines[0].text, "ok");
        }
        other => panic!("expected command entry, got {other:?}"),
    }
    assert!(matches!(state.entries[3], TimelineEntry::Notice { .. }));
}

#[test]
fn tui_renders_all_phases_at_normal_and_narrow_sizes() {
    let mut state = TuiState::new(
        fake_env_info(),
        "gpt-4o".to_string(),
        "openai".to_string(),
        30,
        3.0,
    );

    let mut term = Terminal::new(TestBackend::new(100, 30)).unwrap();
    term.draw(|f| ui::render(f, &mut state)).unwrap();
    let idle_text = buffer_text(&term);
    assert!(idle_text.contains("mini-nix-agent"));
    assert!(idle_text.contains("IDLE"));
    assert!(idle_text.contains("Ready."));

    state.phase = RunPhase::Running;
    state.push_user_message("run checks");
    state.apply_event(&RuntimeEvent::AssistantMessage {
        content: "Checking repo...".to_string(),
        reasoning: None,
        tool_calls: Vec::new(),
    });
    state.apply_event(&RuntimeEvent::ToolCallStarted {
        call_id: "c1".to_string(),
        tool_name: "bash".to_string(),
        arguments: json!({ "command": "echo hello" }),
    });
    state.apply_event(&RuntimeEvent::ToolOutputDelta {
        call_id: "c1".to_string(),
        stream: OutputStream::Stdout,
        chunk: "hello world\n".to_string(),
    });
    term.draw(|f| ui::render(f, &mut state)).unwrap();
    let running_text = buffer_text(&term);
    assert!(running_text.contains("RUNNING"));
    assert!(running_text.contains("hello world"));

    state.toggle_collapse_outputs();
    term.draw(|f| ui::render(f, &mut state)).unwrap();
    let collapsed_text = buffer_text(&term);
    assert!(collapsed_text.contains("[COLLAPSED]"));
    assert!(collapsed_text.contains("hidden"));

    state.toggle_collapse_outputs();
    for i in 0..40 {
        state.apply_event(&RuntimeEvent::ToolOutputDelta {
            call_id: "c1".to_string(),
            stream: OutputStream::Stdout,
            chunk: format!("scroll-line-{i}\n"),
        });
    }
    term.draw(|f| ui::render(f, &mut state)).unwrap();
    state.scroll_up(10);
    term.draw(|f| ui::render(f, &mut state)).unwrap();
    let scrolled_text = buffer_text(&term);
    assert!(scrolled_text.contains("[SCROLL - End to follow]"));

    state.apply_event(&RuntimeEvent::ToolCallFinished {
        call_id: "c1".to_string(),
        tool_name: "bash".to_string(),
        result: ToolResult::bash("", 0, None, 0, 0),
    });
    state.apply_event(&RuntimeEvent::TurnFinished {
        status: SessionStatus::Submitted,
        summary: "done".to_string(),
    });
    state.phase = RunPhase::Finished(SessionStatus::Submitted);
    let mut narrow = Terminal::new(TestBackend::new(40, 12)).unwrap();
    narrow.draw(|f| ui::render(f, &mut state)).unwrap();
    let narrow_text = buffer_text(&narrow);
    assert!(narrow_text.contains("SUBMITTED"));
}
