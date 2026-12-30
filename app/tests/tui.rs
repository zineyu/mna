use std::fmt::Write as _;

use clap::Parser;
use mini_nix_agent::agent::{AgentEvent, ExitStatus};
use mini_nix_agent::cli::{Cli, Commands};
use mini_nix_agent::env::{EnvSnapshot, ExecOutput, OutputStream};
use mini_nix_agent::model::{Message, ModelStats, Role, ToolCall};
use mini_nix_agent::trajectory::LoadedTrajectory;
use mini_nix_agent::tui::input::InputState;
use mini_nix_agent::tui::state::{
    sanitize_terminal_text, RunPhase, TimelineEntry, TuiState, MAX_COMMAND_OUTPUT_LINES,
};
use mini_nix_agent::tui::ui;
use ratatui::backend::TestBackend;
use ratatui::Terminal;
use serde_json::{json, Value};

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
fn tui_state_applies_events_truncates_and_scrolls() {
    let mut state = TuiState::new(
        fake_env_info(),
        "gpt-4o".to_string(),
        "openai".to_string(),
        30,
        3.0,
    );
    state.push_user_message("check files");
    state.apply_agent_event(&AgentEvent::AssistantResponse("Let me check.".to_string()));
    state.apply_agent_event(&AgentEvent::CommandStart("ls -la".to_string()));
    state.apply_agent_event(&AgentEvent::OutputChunk {
        stream: OutputStream::Stdout,
        chunk: "\x1b[34mREADME.md\x1b[0m\n".to_string(),
    });
    state.apply_agent_event(&AgentEvent::OutputChunk {
        stream: OutputStream::Stderr,
        chunk: "warn line".to_string(),
    });
    state.apply_agent_event(&AgentEvent::CommandFinished(ExecOutput {
        returncode: 0,
        env_warning: Some("using LKG shell".to_string()),
        ..Default::default()
    }));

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

    // Non-streamed command output is populated on CommandFinished.
    state.apply_agent_event(&AgentEvent::CommandStart("echo hi".to_string()));
    state.apply_agent_event(&AgentEvent::CommandFinished(ExecOutput::from_combined(
        "hi\n", 0,
    )));
    match state.entries.last().unwrap() {
        TimelineEntry::Command(cmd) => {
            assert!(!cmd.streamed);
            assert_eq!(cmd.lines.len(), 1);
            assert_eq!(cmd.lines[0].text, "hi");
        }
        other => panic!("expected command entry, got {other:?}"),
    }

    // Truncation keeps at most MAX_COMMAND_OUTPUT_LINES lines.
    state.apply_agent_event(&AgentEvent::CommandStart("seq big".to_string()));
    let mut big = String::new();
    for i in 0..(MAX_COMMAND_OUTPUT_LINES + 50) {
        let _ = writeln!(big, "line-{i}");
    }
    state.apply_agent_event(&AgentEvent::OutputChunk {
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

    state.apply_agent_event(&AgentEvent::EnvBuildFailed("syntax error".to_string()));
    state.apply_agent_event(&AgentEvent::ModelStatsUpdated(ModelStats {
        provider: "openai".to_string(),
        model_name: "gpt-4o".to_string(),
        n_calls: 2,
        prompt_tokens: 100,
        cached_tokens: 20,
        completion_tokens: 30,
        cost: 0.0125,
    }));
    state.apply_agent_event(&AgentEvent::Finished {
        exit_status: ExitStatus::Submitted,
        result: "all good".to_string(),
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
fn tui_state_load_resumed_replays_history() {
    let loaded = LoadedTrajectory {
        session_id: Some("s-123".to_string()),
        task: "fix bug".to_string(),
        project_root: "/workspace/my-repo".to_string(),
        messages: vec![
            Message::text(Role::System, "system prompt", 0.0),
            Message::text(Role::User, "fix bug", 1.0),
            Message {
                role: Role::Assistant,
                content: "Running tests.".to_string(),
                timestamp: 2.0,
                tool_calls: vec![ToolCall {
                    id: "tc1".to_string(),
                    name: "bash".to_string(),
                    arguments: json!({ "command": "cargo test" }),
                    thought_signatures: None,
                }],
                tool_call_id: None,
                tool_name: None,
                reasoning_content: None,
                thought_signatures: Vec::new(),
                extra: serde_json::Map::new(),
            },
            Message {
                role: Role::Tool,
                content: "<returncode>0</returncode>\n<output>ok</output>".to_string(),
                timestamp: 3.0,
                tool_calls: Vec::new(),
                tool_call_id: Some("tc1".to_string()),
                tool_name: Some("bash".to_string()),
                reasoning_content: None,
                thought_signatures: Vec::new(),
                extra: serde_json::Map::new(),
            },
        ],
        model_stats: ModelStats {
            provider: "openai".to_string(),
            model_name: "gpt-4o".to_string(),
            n_calls: 1,
            prompt_tokens: 50,
            cached_tokens: 0,
            completion_tokens: 10,
            cost: 0.005,
        },
        environment: Value::Null,
        exit_status: "LimitsExceeded".to_string(),
        result: String::new(),
    };

    let mut state = TuiState::new(
        fake_env_info(),
        "gpt-4o".to_string(),
        "openai".to_string(),
        30,
        3.0,
    );
    state.load_resumed(&loaded);

    assert_eq!(state.session_id.as_deref(), Some("s-123"));
    assert_eq!(state.stats.n_calls, 1);
    assert!(matches!(state.entries[0], TimelineEntry::User(_)));
    assert!(matches!(state.entries[1], TimelineEntry::Assistant(_)));
    match &state.entries[2] {
        TimelineEntry::Command(cmd) => {
            assert_eq!(cmd.command, "cargo test");
            assert!(cmd.finished);
            assert_eq!(cmd.returncode, Some(0));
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

    // Idle empty state.
    let mut term = Terminal::new(TestBackend::new(100, 30)).unwrap();
    term.draw(|f| ui::render(f, &mut state)).unwrap();
    let idle_text = buffer_text(&term);
    assert!(idle_text.contains("mini-nix-agent"));
    assert!(idle_text.contains("IDLE"));
    assert!(idle_text.contains("Ready."));

    // Running state with streaming command output.
    state.phase = RunPhase::Running;
    state.push_user_message("run checks");
    state.apply_agent_event(&AgentEvent::AssistantResponse(
        "Checking repo...".to_string(),
    ));
    state.apply_agent_event(&AgentEvent::CommandStart("echo hello".to_string()));
    state.apply_agent_event(&AgentEvent::OutputChunk {
        stream: OutputStream::Stdout,
        chunk: "hello world\n".to_string(),
    });
    term.draw(|f| ui::render(f, &mut state)).unwrap();
    let running_text = buffer_text(&term);
    assert!(running_text.contains("RUNNING"));
    assert!(running_text.contains("hello world"));

    // Collapsed output.
    state.toggle_collapse_outputs();
    term.draw(|f| ui::render(f, &mut state)).unwrap();
    let collapsed_text = buffer_text(&term);
    assert!(collapsed_text.contains("[COLLAPSED]"));
    assert!(collapsed_text.contains("hidden"));

    // Scrolled state.
    state.toggle_collapse_outputs();
    for i in 0..40 {
        state.apply_agent_event(&AgentEvent::OutputChunk {
            stream: OutputStream::Stdout,
            chunk: format!("scroll-line-{i}\n"),
        });
    }
    term.draw(|f| ui::render(f, &mut state)).unwrap();
    state.scroll_up(10);
    term.draw(|f| ui::render(f, &mut state)).unwrap();
    let scrolled_text = buffer_text(&term);
    assert!(scrolled_text.contains("[SCROLL - End to follow]"));

    // Finished state on narrow terminal.
    state.apply_agent_event(&AgentEvent::CommandFinished(ExecOutput::from_combined(
        "", 0,
    )));
    state.apply_agent_event(&AgentEvent::Finished {
        exit_status: ExitStatus::Submitted,
        result: "done".to_string(),
    });
    state.phase = RunPhase::Finished(ExitStatus::Submitted);
    let mut narrow = Terminal::new(TestBackend::new(40, 12)).unwrap();
    narrow.draw(|f| ui::render(f, &mut state)).unwrap();
    let narrow_text = buffer_text(&narrow);
    assert!(narrow_text.contains("SUBMITTED"));
}
