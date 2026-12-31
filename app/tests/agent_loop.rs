use std::collections::VecDeque;
use std::path::Path;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use clap::Parser;
use mna::agent::{
    prepare_model_messages, AgentConfig, AgentEngine, ContextConfig, SessionBudget,
    SessionController, ToolRegistry, TurnBudget,
};
use mna::cli::{Cli, Commands, EnvSubcommand, OutputFormat, SessionsSubcommand};
use mna::core::{
    CancellationToken, CostRates, EnvSnapshot, FlakeSource, MemorySessionStore, Message,
    SessionStatus, SessionStore, TokenUsage, ToolCall, ToolResult,
};
use mna::env::{Environment, ExecError, ExecOptions, ExecOutput};
use mna::model::{DeterministicModel, DeterministicStep};
use mna::store::{export_session_json, import_session_json};
use mna::tools::{write_submit_payload, SubmitPayload, ENV_SUBMIT_FILE};
use serde_json::json;
use tempfile::TempDir;

const FAKE_AGENT_FLAKE: &str = "/workspace/.mna/flake.nix";

struct FakeReply {
    result: Result<ExecOutput, ExecError>,
    submit_summary: Option<String>,
}

impl FakeReply {
    fn ok(output: ExecOutput) -> Self {
        Self {
            result: Ok(output),
            submit_summary: None,
        }
    }

    fn submit(summary: impl Into<String>) -> Self {
        let s = summary.into();
        Self {
            result: Ok(ExecOutput::from_combined(
                format!("{{\"ok\":true,\"tool\":\"mna-submit\",\"status\":\"submitted\",\"summary\":\"{s}\"}}\n"),
                0,
            )),
            submit_summary: Some(s),
        }
    }

    fn err(err: ExecError) -> Self {
        Self {
            result: Err(err),
            submit_summary: None,
        }
    }
}

struct FakeEnv {
    responses: Mutex<VecDeque<FakeReply>>,
    commands: Arc<Mutex<Vec<String>>>,
    timeouts: Arc<Mutex<Vec<Option<u64>>>>,
    default_timeout: u64,
}

type SharedVec<T> = Arc<Mutex<Vec<T>>>;

impl FakeEnv {
    fn new(responses: Vec<FakeReply>) -> (Self, SharedVec<String>, SharedVec<Option<u64>>) {
        let commands = Arc::new(Mutex::new(Vec::new()));
        let timeouts = Arc::new(Mutex::new(Vec::new()));
        (
            Self {
                responses: Mutex::new(VecDeque::from(responses)),
                commands: Arc::clone(&commands),
                timeouts: Arc::clone(&timeouts),
                default_timeout: 60,
            },
            commands,
            timeouts,
        )
    }
}

#[async_trait]
impl Environment for FakeEnv {
    async fn execute_streaming(
        &self,
        command: &str,
        opts: ExecOptions<'_>,
    ) -> Result<ExecOutput, ExecError> {
        self.commands.lock().unwrap().push(command.to_string());
        self.timeouts.lock().unwrap().push(opts.timeout);
        let reply = self
            .responses
            .lock()
            .unwrap()
            .pop_front()
            .expect("FakeEnv ran out of responses");
        if let Some(summary) = reply.submit_summary {
            let submit_path = opts
                .extra_env
                .and_then(|e| e.get(ENV_SUBMIT_FILE))
                .expect("ShellTool must set MNA_SUBMIT_FILE");
            write_submit_payload(
                Path::new(submit_path),
                &SubmitPayload {
                    status: SessionStatus::Submitted,
                    summary,
                    data: None,
                },
            )
            .expect("write_submit_payload should succeed");
        }
        reply.result
    }

    fn env_snapshot(&self) -> EnvSnapshot {
        EnvSnapshot {
            cwd: "/workspace".to_string(),
            project_root: "/workspace".to_string(),
            is_git_project: true,
            agent_flake_nix: FAKE_AGENT_FLAKE.to_string(),
            project_flake_uri: "git+file:///workspace".to_string(),
            devshell_attr: "default".to_string(),
            nix_pure: false,
            env_type: "nix".to_string(),
            system: "Linux".to_string(),
            release: "6.x".to_string(),
            machine: "x86_64".to_string(),
        }
    }

    fn default_timeout_secs(&self) -> u64 {
        self.default_timeout
    }
}

fn build_controller(
    steps: Vec<DeterministicStep>,
    env: Arc<FakeEnv>,
    config: AgentConfig,
) -> (SessionController, Arc<MemorySessionStore>) {
    let model = Arc::new(DeterministicModel::from_steps(steps));
    let store = Arc::new(MemorySessionStore::new());
    let engine = AgentEngine::new(model, env, ToolRegistry::with_builtins(), config);
    (
        SessionController::new(engine, Arc::clone(&store) as Arc<dyn SessionStore>),
        store,
    )
}

#[test]
fn registry_exposes_only_single_shell_tool() {
    let reg = ToolRegistry::with_builtins();
    assert_eq!(reg.names(), vec!["shell"]);
    let defs = reg.definitions();
    assert_eq!(defs.len(), 1);
    assert_eq!(defs[0].name, "shell");
    assert!(defs[0].description.contains("mna-submit"));
    assert!(defs[0].description.contains("JSON"));
    assert!(defs[0].description.contains("--help"));
}

#[tokio::test]
async fn agent_prompt_exposes_editable_agent_flake_path_and_exports_session() {
    let tmp = TempDir::new().unwrap();
    let (env, commands, _) = FakeEnv::new(vec![
        FakeReply::ok(ExecOutput::from_combined("README.md\n", 0)),
        FakeReply::submit("All done!"),
    ]);
    let (mut ctrl, _store) = build_controller(
        vec![
            DeterministicStep::tool_call("c1", "shell", json!({ "command": "ls -la" })),
            DeterministicStep::tool_call(
                "c2",
                "shell",
                json!({ "command": "mna-submit --summary 'All done!'" }),
            ),
        ],
        Arc::new(env),
        AgentConfig::default(),
    );

    let outcome = ctrl
        .run_turn(Some("Inspect the repo"), None, CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(outcome.status, SessionStatus::Submitted);
    assert_eq!(outcome.summary, "All done!");
    assert_eq!(
        *commands.lock().unwrap(),
        vec!["ls -la", "mna-submit --summary 'All done!'"]
    );

    let record = ctrl.session().unwrap();
    let Message::System { content: sys, .. } = &record.messages[0] else {
        panic!("expected system message");
    };
    assert!(sys.contains(FAKE_AGENT_FLAKE));
    assert!(sys.contains("allowed to inspect and edit"));
    assert!(sys.contains("git+file:///workspace"));
    assert!(sys.contains("Only one tool is exposed"));
    assert!(sys.contains("mna-submit"));
    assert!(sys.contains("mna-tools"));
    assert!(sys.contains("mna-env"));
    assert!(sys.contains("JSON input"));
    assert!(sys.contains("JSON output"));
    assert!(sys.contains("piping"));
    assert!(sys.contains("--help"));

    let exported = tmp.path().join("run.session.json");
    export_session_json(&exported, record).unwrap();
    let imported = import_session_json(&exported).unwrap();
    assert_eq!(imported.status, SessionStatus::Submitted);
    assert_eq!(imported.summary, "All done!");
    assert_eq!(imported.env.agent_flake_nix, FAKE_AGENT_FLAKE);
    assert_eq!(imported.metrics.n_calls, 2);
}

#[tokio::test]
async fn agent_recovers_from_format_errors_and_executes_multiple_calls_sequentially() {
    let (env, commands, _) = FakeEnv::new(vec![
        FakeReply::ok(ExecOutput::from_combined("1\n", 0)),
        FakeReply::submit("done"),
    ]);
    let (mut ctrl, _) = build_controller(
        vec![
            DeterministicStep::text("No tool call here."),
            DeterministicStep::tool_calls(
                "Two calls then submit plus trailing",
                vec![
                    ToolCall {
                        id: "m1".to_string(),
                        name: "shell".to_string(),
                        arguments: json!({ "command": "echo 1" }),
                        thought_signatures: None,
                    },
                    ToolCall {
                        id: "m2".to_string(),
                        name: "shell".to_string(),
                        arguments: json!({ "command": "mna-submit --summary done" }),
                        thought_signatures: None,
                    },
                    ToolCall {
                        id: "m3".to_string(),
                        name: "shell".to_string(),
                        arguments: json!({ "command": "echo should_skip" }),
                        thought_signatures: None,
                    },
                ],
            ),
        ],
        Arc::new(env),
        AgentConfig::default(),
    );

    let res = ctrl
        .run_turn(
            Some("Test sequential tool calls"),
            None,
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(res.status, SessionStatus::Submitted);
    assert_eq!(res.summary, "done");
    assert_eq!(
        *commands.lock().unwrap(),
        vec!["echo 1", "mna-submit --summary done"]
    );

    let msgs = &ctrl.session().unwrap().messages;
    assert!(
        matches!(&msgs[3], Message::User { content, .. } if content.contains("invoke the `shell` tool"))
    );
    assert!(msgs
        .iter()
        .any(|m| matches!(m, Message::Tool { call_id, .. } if call_id == "m1")));
    assert!(msgs
        .iter()
        .any(|m| matches!(m, Message::Tool { call_id, .. } if call_id == "m2")));
    assert!(msgs.iter().any(|m| matches!(
        m,
        Message::Tool { call_id, result, .. } if call_id == "m3" && result.output.contains("Skipped")
    )));
}

#[tokio::test]
async fn agent_recovers_from_timeout() {
    let (env, _, _) = FakeEnv::new(vec![
        FakeReply::err(ExecError::Timeout {
            command: "sleep 10".to_string(),
            timeout_secs: 2,
            partial_output: "partial log".to_string(),
        }),
        FakeReply::submit("recovered"),
    ]);
    let (mut ctrl, _) = build_controller(
        vec![
            DeterministicStep::tool_call("c1", "shell", json!({ "command": "sleep 10" })),
            DeterministicStep::tool_call(
                "c2",
                "shell",
                json!({ "command": "mna-submit --summary recovered" }),
            ),
        ],
        Arc::new(env),
        AgentConfig::default(),
    );

    let res = ctrl
        .run_turn(Some("Handle timeout"), None, CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(res.status, SessionStatus::Submitted);
    assert_eq!(res.summary, "recovered");
    let Message::Tool { result, .. } = &ctrl.session().unwrap().messages[3] else {
        panic!("expected tool message");
    };
    assert!(result.is_error);
    assert!(result.output.contains("timed out after 2 seconds"));
    assert!(result.output.contains("partial log"));
}

#[tokio::test]
async fn agent_recovers_from_env_build_failed_with_source_attribution() {
    let (env, _, _) = FakeEnv::new(vec![
        FakeReply::err(ExecError::EnvBuildFailed {
            source: FlakeSource::Project,
            flake_path: "/workspace/flake.nix".to_string(),
            error: "syntax error, unexpected ';'".to_string(),
            lkg_available: true,
        }),
        FakeReply::ok(ExecOutput {
            stdout: "repaired\n".to_string(),
            env_warning: Some("running in LKG fallback shell".to_string()),
            returncode: 0,
            ..Default::default()
        }),
        FakeReply::submit("fixed"),
    ]);
    let (mut ctrl, _) = build_controller(
        vec![
            DeterministicStep::tool_call("c1", "shell", json!({ "command": "echo first" })),
            DeterministicStep::tool_call("c2", "shell", json!({ "command": "echo fix" })),
            DeterministicStep::tool_call(
                "c3",
                "shell",
                json!({ "command": "mna-submit --summary fixed" }),
            ),
        ],
        Arc::new(env),
        AgentConfig::default(),
    );

    let res = ctrl
        .run_turn(Some("Repair project flake"), None, CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(res.status, SessionStatus::Submitted);
    assert_eq!(res.summary, "fixed");

    let msgs = &ctrl.session().unwrap().messages;
    let Message::Tool { result: r1, .. } = &msgs[3] else {
        panic!("expected tool message");
    };
    assert!(r1.output.contains("project flake"));
    assert!(r1.output.contains("/workspace/flake.nix"));
    assert!(r1.output.contains("syntax error"));

    let Message::Tool { result: r2, .. } = &msgs[5] else {
        panic!("expected tool message");
    };
    assert!(r2.format_for_llm().contains("[Environment Warning]"));
}

#[tokio::test]
async fn agent_enforces_per_turn_step_and_session_cost_limits() {
    let (env_step, _, _) = FakeEnv::new(vec![
        FakeReply::ok(ExecOutput::from_combined("1\n", 0)),
        FakeReply::submit("continued"),
    ]);
    let (mut ctrl_step, _) = build_controller(
        vec![
            DeterministicStep::tool_call("c1", "shell", json!({ "command": "echo 1" })),
            DeterministicStep::tool_call(
                "c2",
                "shell",
                json!({ "command": "mna-submit --summary continued" }),
            ),
        ],
        Arc::new(env_step),
        AgentConfig {
            turn_budget: TurnBudget {
                max_steps: 1,
                wall_time_limit_secs: None,
            },
            ..Default::default()
        },
    );

    let res1 = ctrl_step
        .run_turn(Some("Hit step limit"), None, CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(res1.status, SessionStatus::LimitsExceeded);
    assert!(res1.summary.contains("Step limit reached"));

    // Next turn resets the per-turn step budget!
    let res2 = ctrl_step
        .run_turn(Some("please finish now"), None, CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(res2.status, SessionStatus::Submitted);
    assert_eq!(res2.summary, "continued");

    let (env_cost, _, _) = FakeEnv::new(vec![FakeReply::ok(ExecOutput::from_combined("1\n", 0))]);
    let (mut ctrl_cost, _) = build_controller(
        vec![
            DeterministicStep::tool_call("c1", "shell", json!({ "command": "echo 1" })).with_usage(
                TokenUsage {
                    prompt_tokens: 1_000_000,
                    cached_tokens: 0,
                    completion_tokens: 0,
                },
            ),
        ],
        Arc::new(env_cost),
        AgentConfig {
            turn_budget: TurnBudget {
                max_steps: 10,
                wall_time_limit_secs: None,
            },
            session_budget: SessionBudget {
                max_cost_usd: Some(1.0),
            },
            cost_rates: Some(CostRates {
                input_per_million: 1.5,
                cached_input_per_million: None,
                output_per_million: 0.0,
            }),
            context: ContextConfig::default(),
        },
    );
    let res_cost = ctrl_cost
        .run_turn(Some("Hit cost limit"), None, CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(res_cost.status, SessionStatus::LimitsExceeded);
    assert!(res_cost.summary.contains("Cost limit reached"));
}

#[tokio::test]
async fn agent_caps_command_timeout_by_remaining_wall_time() {
    let (env, _, timeouts) = FakeEnv::new(vec![
        FakeReply::ok(ExecOutput::from_combined("ok\n", 0)),
        FakeReply::submit("done"),
    ]);
    let (mut ctrl, _) = build_controller(
        vec![
            DeterministicStep::tool_call("c1", "shell", json!({ "command": "echo ok" })),
            DeterministicStep::tool_call(
                "c2",
                "shell",
                json!({ "command": "mna-submit --summary done" }),
            ),
        ],
        Arc::new(env),
        AgentConfig {
            turn_budget: TurnBudget {
                max_steps: 10,
                wall_time_limit_secs: Some(300),
            },
            ..Default::default()
        },
    );

    let res = ctrl
        .run_turn(Some("Check timeout cap"), None, CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(res.status, SessionStatus::Submitted);
    let recorded = timeouts.lock().unwrap();
    assert_eq!(recorded.len(), 2);
    assert_eq!(
        recorded[0],
        Some(60),
        "must cap by env default_timeout_secs"
    );
}

#[test]
fn context_policy_compacts_older_tool_outputs_when_near_limit() {
    let big = "x".repeat(600);
    let messages = vec![
        Message::system("sys", 0.0),
        Message::user("task", 1.0),
        Message::tool(
            "t1",
            "shell",
            ToolResult::shell(big.clone(), 0, None, 0, 0),
            2.0,
        ),
        Message::tool(
            "t2",
            "shell",
            ToolResult::shell(big.clone(), 0, None, 0, 0),
            3.0,
        ),
    ];
    let cfg = ContextConfig {
        max_output_chars: 12_000,
        max_context_tokens: Some(1000),
        keep_recent_tool_results: 1,
    };

    let unchanged = prepare_model_messages(&messages, &cfg, 500);
    match &unchanged[2] {
        Message::Tool { result, .. } => assert_eq!(result.output.len(), 600),
        _ => panic!("expected tool message"),
    }

    let compacted = prepare_model_messages(&messages, &cfg, 900);
    match &compacted[2] {
        Message::Tool { result, .. } => {
            assert!(result.output.contains("[compacted earlier tool output"));
        }
        _ => panic!("expected tool message"),
    }
    match &compacted[3] {
        Message::Tool { result, .. } => assert_eq!(result.output.len(), 600),
        _ => panic!("expected tool message"),
    }
}

#[tokio::test]
async fn agent_truncates_long_output_and_rejects_plain_text() {
    let (env, commands, _) = FakeEnv::new(vec![
        FakeReply::ok(ExecOutput::from_combined(
            format!("HEAD-{}-TAIL", "x".repeat(2000)),
            0,
        )),
        FakeReply::submit("done"),
    ]);
    let (mut ctrl, _) = build_controller(
        vec![
            DeterministicStep::text("```bash\necho ignored\n```"),
            DeterministicStep::tool_call("c1", "shell", json!({ "command": "cat big.log" })),
            DeterministicStep::tool_call(
                "c2",
                "shell",
                json!({ "command": "mna-submit --summary done" }),
            ),
        ],
        Arc::new(env),
        AgentConfig {
            context: ContextConfig {
                max_output_chars: 200,
                ..Default::default()
            },
            ..Default::default()
        },
    );

    let res = ctrl
        .run_turn(Some("Read big output"), None, CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(res.status, SessionStatus::Submitted);
    assert_eq!(
        *commands.lock().unwrap(),
        vec!["cat big.log", "mna-submit --summary done"]
    );
    let Message::Tool { result, .. } = &ctrl.session().unwrap().messages[5] else {
        panic!("expected tool message");
    };
    assert!(result.output.contains("HEAD-"));
    assert!(result.output.contains("-TAIL"));
    assert!(result.output.contains("[truncated "));
}

#[test]
fn cli_parses_new_subcommands_and_rejects_removed_flags() {
    let parsed = Cli::try_parse_from(["mna", "run", "hi", "--format", "jsonl"])
        .expect("run with positional task and --format should parse");
    match parsed.command {
        Some(Commands::Run(args)) => {
            assert_eq!(args.format, Some(OutputFormat::Jsonl));
            assert_eq!(args.task.as_deref(), Some("hi"));
        }
        other => panic!("expected Run command, got {other:?}"),
    }

    let env_clean = Cli::try_parse_from(["mna", "env", "clean"]).unwrap();
    assert!(matches!(
        env_clean.command,
        Some(Commands::Env(args)) if matches!(args.command, EnvSubcommand::Clean { .. })
    ));

    let sess_del = Cli::try_parse_from(["mna", "sessions", "delete", "s-1"]).unwrap();
    assert!(matches!(
        sess_del.command,
        Some(Commands::Sessions(args)) if matches!(args.command, SessionsSubcommand::Delete { .. })
    ));

    let tool_help = Cli::try_parse_from(["mna", "tool", "mna-submit", "--help"]).unwrap();
    assert!(matches!(
        tool_help.command,
        Some(Commands::Tool(args))
            if args.name.as_deref() == Some("mna-submit")
                && args.args.iter().any(|a| a == "--help")
    ));

    assert!(Cli::try_parse_from(["mna", "run", "hi", "--yolo"]).is_err());
    assert!(Cli::try_parse_from(["mna", "run", "hi", "--tui"]).is_err());
    assert!(Cli::try_parse_from(["mna", "shell-init"]).is_err());
}
