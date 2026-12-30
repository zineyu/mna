use std::fmt::Write as _;

use clap::Parser;
use mini_nix_agent::cli::{Cli, Commands, EnvSubcommand, OutputFormat, SessionsSubcommand};
use mini_nix_agent::core::{
    EnvHealth, EnvSnapshot, FlakeSource, Message, OutputStream, RuntimeEvent, SessionMetrics,
    SessionRecord, SessionStatus, ToolCall, ToolResult,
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
fn cli_parses_bare_tui_run_env_and_sessions_subcommands() {
    let bare = Cli::try_parse_from(["mini-nix-agent"]).expect("bare cli should parse");
    assert!(bare.command.is_none());

    let tui_bare = Cli::try_parse_from(["mini-nix-agent", "tui"]).expect("tui should parse");
    match tui_bare.command {
        Some(Commands::Tui(args)) => {
            assert!(args.task.is_none());
            assert!(!args.common.nix.pure);
        }
        other => panic!("expected Tui command, got {other:?}"),
    }

    let tui_opts = Cli::try_parse_from([
        "mini-nix-agent",
        "tui",
        "hello",
        "--model",
        "claude-sonnet-4",
        "--pure",
    ])
    .expect("tui with options should parse");
    match tui_opts.command {
        Some(Commands::Tui(args)) => {
            assert_eq!(args.task.as_deref(), Some("hello"));
            assert_eq!(args.common.model.as_deref(), Some("claude-sonnet-4"));
            assert!(args.common.nix.pure);
        }
        other => panic!("expected Tui command, got {other:?}"),
    }

    let run_cmd = Cli::try_parse_from(["mini-nix-agent", "run", "--format", "plain", "hi"])
        .expect("run --format should parse");
    match run_cmd.command {
        Some(Commands::Run(args)) => {
            assert_eq!(args.format, Some(OutputFormat::Plain));
            assert_eq!(args.task.as_deref(), Some("hi"));
        }
        other => panic!("expected Run command, got {other:?}"),
    }

    assert!(matches!(
        Cli::try_parse_from(["mini-nix-agent", "env", "init", "--print"])
            .unwrap()
            .command,
        Some(Commands::Env(args)) if matches!(args.command, EnvSubcommand::Init { print: true, .. })
    ));
    assert!(matches!(
        Cli::try_parse_from(["mini-nix-agent", "env", "check", "--show-expr"])
            .unwrap()
            .command,
        Some(Commands::Env(args)) if matches!(args.command, EnvSubcommand::Check { show_expr: true, .. })
    ));
    assert!(matches!(
        Cli::try_parse_from(["mini-nix-agent", "env", "clean"])
            .unwrap()
            .command,
        Some(Commands::Env(args)) if matches!(args.command, EnvSubcommand::Clean { .. })
    ));
    assert!(matches!(
        Cli::try_parse_from(["mini-nix-agent", "sessions", "list", "--all"])
            .unwrap()
            .command,
        Some(Commands::Sessions(args)) if matches!(args.command, SessionsSubcommand::List { all: true, .. })
    ));
    assert!(matches!(
        Cli::try_parse_from(["mini-nix-agent", "sessions", "export", "s-1", "-o", "out.json"])
            .unwrap()
            .command,
        Some(Commands::Sessions(args)) if matches!(args.command, SessionsSubcommand::Export { .. })
    ));
    assert!(matches!(
        Cli::try_parse_from(["mini-nix-agent", "sessions", "delete", "s-1"])
            .unwrap()
            .command,
        Some(Commands::Sessions(args)) if matches!(args.command, SessionsSubcommand::Delete { .. })
    ));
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
fn tui_state_applies_events_reasoning_truncates_and_scrolls() {
    let mut state = TuiState::new(
        fake_env_info(),
        "gpt-4o".to_string(),
        "openai".to_string(),
        30,
        3.0,
    );
    state.push_user_message("check files");
    state.apply_event(&RuntimeEvent::AssistantReasoningDelta("think ".to_string()));
    state.apply_event(&RuntimeEvent::AssistantReasoningDelta("hard".to_string()));
    state.apply_event(&RuntimeEvent::AssistantTextDelta("Let me ".to_string()));
    state.apply_event(&RuntimeEvent::AssistantTextDelta("check.".to_string()));
    state.apply_event(&RuntimeEvent::AssistantMessage {
        content: "Let me check.".to_string(),
        reasoning: Some("think hard".to_string()),
        tool_calls: Vec::new(),
    });
    match &state.entries[1].entry {
        TimelineEntry::Assistant(entry) => {
            assert_eq!(entry.reasoning, "think hard");
            assert_eq!(entry.content, "Let me check.");
        }
        other => panic!("expected assistant entry, got {other:?}"),
    }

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

    match &state.entries[2].entry {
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
    match &state.entries.last().unwrap().entry {
        TimelineEntry::Command(cmd) => {
            assert_eq!(cmd.lines.len(), MAX_COMMAND_OUTPUT_LINES);
            assert_eq!(cmd.truncated_lines, 50);
            assert_eq!(cmd.lines[0].text, "line-50");
        }
        other => panic!("expected command entry, got {other:?}"),
    }

    state.apply_event(&RuntimeEvent::EnvHealthChanged(EnvHealth::Degraded {
        source: FlakeSource::Agent,
        flake_path: "/x".to_string(),
        error: "syntax error".to_string(),
    }));
    assert!(matches!(state.env_health, EnvHealth::Degraded { .. }));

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
    state.toggle_reasoning();
    assert!(!state.show_reasoning);
}

#[test]
fn tui_state_load_resumed_replays_structured_tool_results_and_reasoning() {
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
                Some("need to check".to_string()),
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
    assert!(matches!(state.entries[0].entry, TimelineEntry::User(_)));
    match &state.entries[1].entry {
        TimelineEntry::Assistant(entry) => {
            assert_eq!(entry.content, "Running tests.");
            assert_eq!(entry.reasoning, "need to check");
        }
        other => panic!("expected assistant entry, got {other:?}"),
    }
    match &state.entries[2].entry {
        TimelineEntry::Command(cmd) => {
            assert_eq!(cmd.command, "cargo test");
            assert!(cmd.finished);
            assert_eq!(cmd.returncode, Some(0));
            assert_eq!(cmd.env_warning.as_deref(), Some("fallback active"));
            assert_eq!(cmd.lines[0].text, "ok");
        }
        other => panic!("expected command entry, got {other:?}"),
    }
    assert!(matches!(
        state.entries[3].entry,
        TimelineEntry::Notice { .. }
    ));
}

#[test]
fn tui_renders_reasoning_env_health_and_caches_layout() {
    let mut state = TuiState::new(
        fake_env_info(),
        "gpt-4o".to_string(),
        "openai".to_string(),
        30,
        3.0,
    );

    let mut term = Terminal::new(TestBackend::new(110, 30)).unwrap();
    term.draw(|f| ui::render(f, &mut state)).unwrap();
    let idle_text = buffer_text(&term);
    assert!(idle_text.contains("mini-nix-agent"));
    assert!(idle_text.contains("IDLE"));

    state.phase = RunPhase::Running;
    state.push_user_message("run checks");
    state.apply_event(&RuntimeEvent::AssistantReasoningDelta(
        "analyzing".to_string(),
    ));
    state.apply_event(&RuntimeEvent::AssistantTextDelta(
        "Checking repo...".to_string(),
    ));
    state.apply_event(&RuntimeEvent::AssistantMessage {
        content: "Checking repo...".to_string(),
        reasoning: Some("analyzing".to_string()),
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
    assert!(running_text.contains("Thinking"));
    assert!(running_text.contains("analyzing"));
    assert!(running_text.contains("hello world"));

    // Verify per-item layout cache is populated and reused across unchanged renders.
    let user_cached = state.entries[0].cache.as_ref().expect("user item cached");
    assert_eq!(user_cached.version, state.entries[0].version);
    let user_width_before = user_cached.width;

    // Appending delta to command entry bumps only the command item's version, not user's.
    let user_ver_before = state.entries[0].version;
    let cmd_ver_before = state.entries[2].version;
    state.apply_event(&RuntimeEvent::ToolOutputDelta {
        call_id: "c1".to_string(),
        stream: OutputStream::Stdout,
        chunk: "more output\n".to_string(),
    });
    assert_eq!(state.entries[0].version, user_ver_before);
    assert_ne!(state.entries[2].version, cmd_ver_before);

    // Toggle reasoning hides thinking block.
    state.toggle_reasoning();
    term.draw(|f| ui::render(f, &mut state)).unwrap();
    let hidden_think_text = buffer_text(&term);
    assert!(hidden_think_text.contains("[NO THINK]"));
    assert!(hidden_think_text.contains("thinking hidden"));

    // Degraded env health updates header badge.
    state.apply_event(&RuntimeEvent::EnvHealthChanged(EnvHealth::Degraded {
        source: FlakeSource::Project,
        flake_path: "/workspace/flake.nix".to_string(),
        error: "boom".to_string(),
    }));
    term.draw(|f| ui::render(f, &mut state)).unwrap();
    let degraded_text = buffer_text(&term);
    assert!(degraded_text.contains("nix:degraded"));

    // Resizing invalidates cache width.
    let mut narrow = Terminal::new(TestBackend::new(40, 12)).unwrap();
    state.phase = RunPhase::Finished(SessionStatus::Submitted);
    narrow.draw(|f| ui::render(f, &mut state)).unwrap();
    let user_width_after = state.entries[0].cache.as_ref().unwrap().width;
    assert_ne!(user_width_before, user_width_after);
    assert!(buffer_text(&narrow).contains("SUBMITTED"));
}
