use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use clap::Parser;
use mini_nix_agent::agent::{Agent, AgentConfig, ExitStatus};
use mini_nix_agent::cli::{Cli, Commands};
use mini_nix_agent::env::{EnvInfo, Environment, ExecError, ExecOptions, ExecOutput, FlakeSource};
use mini_nix_agent::model::{DeterministicModel, DeterministicStep, Role, ToolCall};
use mini_nix_agent::trajectory::save_trajectory;
use serde_json::{json, Value};
use tempfile::TempDir;

const FAKE_AGENT_FLAKE: &str = "/workspace/.mini-nix-agent/flake.nix";

struct FakeEnv {
    responses: Mutex<VecDeque<Result<ExecOutput, ExecError>>>,
    commands: Arc<Mutex<Vec<String>>>,
    lkg_flags: Arc<Mutex<Vec<bool>>>,
}

type SharedVec<T> = Arc<Mutex<Vec<T>>>;

impl FakeEnv {
    fn new(
        responses: Vec<Result<ExecOutput, ExecError>>,
    ) -> (Self, SharedVec<String>, SharedVec<bool>) {
        let commands = Arc::new(Mutex::new(Vec::new()));
        let lkg_flags = Arc::new(Mutex::new(Vec::new()));
        (
            Self {
                responses: Mutex::new(VecDeque::from(responses)),
                commands: Arc::clone(&commands),
                lkg_flags: Arc::clone(&lkg_flags),
            },
            commands,
            lkg_flags,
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
        self.lkg_flags.lock().unwrap().push(opts.allow_lkg_fallback);
        self.responses
            .lock()
            .unwrap()
            .pop_front()
            .expect("FakeEnv ran out of responses")
    }

    fn env_info(&self) -> EnvInfo {
        EnvInfo {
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
}

fn det_steps_model(steps: Vec<DeterministicStep>, cost_per_call: f64) -> Box<DeterministicModel> {
    Box::new(DeterministicModel::from_steps(steps, cost_per_call))
}

#[tokio::test]
async fn agent_prompt_exposes_editable_agent_flake_path_and_saves_trajectory() {
    let tmp = TempDir::new().unwrap();
    let model = det_steps_model(
        vec![
            DeterministicStep::tool_call("c1", "bash", json!({ "command": "ls -la" })),
            DeterministicStep::tool_call("c2", "submit", json!({ "summary": "All done!" })),
        ],
        0.1,
    );
    let (env, commands, _) = FakeEnv::new(vec![Ok(ExecOutput::from_combined("README.md\n", 0))]);

    let mut agent = Agent::new(model, Box::new(env), AgentConfig::default());
    let run_res = agent.run("Inspect the repo").await.unwrap();
    assert_eq!(run_res.exit_status, ExitStatus::Submitted);
    assert_eq!(run_res.result, "All done!");
    assert_eq!(*commands.lock().unwrap(), vec!["ls -la"]);

    let sys = &agent.messages[0].content;
    assert!(sys.contains(FAKE_AGENT_FLAKE));
    assert!(sys.contains("allowed to inspect and edit"));
    assert!(sys.contains("git+file:///workspace"));

    let traj_path = tmp.path().join("run.traj.json");
    save_trajectory(
        &traj_path,
        &agent.messages,
        &agent.model.stats(),
        &agent.env.env_info(),
        run_res.exit_status.as_str(),
        &run_res.result,
    )
    .unwrap();
    let data: Value = serde_json::from_str(&std::fs::read_to_string(&traj_path).unwrap()).unwrap();
    assert_eq!(data["info"]["exit_status"], "Submitted");
    assert_eq!(
        data["info"]["environment"]["agent_flake_nix"],
        FAKE_AGENT_FLAKE
    );
    assert_eq!(data["info"]["model_stats"]["n_calls"], 2);
}

#[tokio::test]
async fn agent_recovers_from_format_errors_and_executes_multiple_calls_sequentially() {
    let model = det_steps_model(
        vec![
            DeterministicStep::text("No tool call here."),
            DeterministicStep::tool_calls(
                "Two calls then submit plus trailing",
                vec![
                    ToolCall {
                        id: "m1".to_string(),
                        name: "bash".to_string(),
                        arguments: json!({ "command": "echo 1" }),
                        thought_signatures: None,
                    },
                    ToolCall {
                        id: "m2".to_string(),
                        name: "submit".to_string(),
                        arguments: json!({ "summary": "done" }),
                        thought_signatures: None,
                    },
                    ToolCall {
                        id: "m3".to_string(),
                        name: "bash".to_string(),
                        arguments: json!({ "command": "echo should_skip" }),
                        thought_signatures: None,
                    },
                ],
            ),
        ],
        0.0,
    );
    let (env, commands, _) = FakeEnv::new(vec![Ok(ExecOutput::from_combined("1\n", 0))]);

    let mut agent = Agent::new(model, Box::new(env), AgentConfig::default());
    let res = agent.run("Test sequential tool calls").await.unwrap();
    assert_eq!(res.exit_status, ExitStatus::Submitted);
    assert_eq!(res.result, "done");
    assert_eq!(*commands.lock().unwrap(), vec!["echo 1"]);
    assert!(agent.messages[3]
        .content
        .contains("invoke at least one tool call"));
    assert!(agent
        .messages
        .iter()
        .any(|m| m.role == Role::Tool && m.tool_call_id.as_deref() == Some("m1")));
    assert!(agent
        .messages
        .iter()
        .any(|m| m.role == Role::Tool && m.tool_call_id.as_deref() == Some("m2")));
    let m3 = agent
        .messages
        .iter()
        .find(|m| m.tool_call_id.as_deref() == Some("m3"))
        .unwrap();
    assert!(m3.content.contains("Skipped"));
}

#[tokio::test]
async fn agent_recovers_from_timeout() {
    let model = det_steps_model(
        vec![
            DeterministicStep::tool_call("c1", "bash", json!({ "command": "sleep 10" })),
            DeterministicStep::tool_call("c2", "submit", json!({ "summary": "recovered" })),
        ],
        0.0,
    );
    let (env, _, _) = FakeEnv::new(vec![Err(ExecError::Timeout {
        command: "sleep 10".to_string(),
        timeout_secs: 2,
        partial_output: "partial log".to_string(),
    })]);

    let mut agent = Agent::new(model, Box::new(env), AgentConfig::default());
    let res = agent.run("Handle timeout").await.unwrap();
    assert_eq!(res.exit_status, ExitStatus::Submitted);
    assert_eq!(res.result, "recovered");
    assert!(agent.messages[3]
        .content
        .contains("timed out after 2 seconds"));
    assert!(agent.messages[3].content.contains("partial log"));
}

#[tokio::test]
async fn agent_recovers_from_env_build_failed_with_source_attribution_and_lkg_flag() {
    let model = det_steps_model(
        vec![
            DeterministicStep::tool_call("c1", "bash", json!({ "command": "echo first" })),
            DeterministicStep::tool_call("c2", "bash", json!({ "command": "echo fix" })),
            DeterministicStep::tool_call("c3", "bash", json!({ "command": "echo ok" })),
            DeterministicStep::tool_call("c4", "submit", json!({ "summary": "fixed" })),
        ],
        0.0,
    );
    let (env, _, lkg_flags) = FakeEnv::new(vec![
        Err(ExecError::EnvBuildFailed {
            source: FlakeSource::Project,
            flake_path: "/workspace/flake.nix".to_string(),
            error: "syntax error, unexpected ';'".to_string(),
            lkg_available: true,
        }),
        Ok(ExecOutput {
            stdout: "repaired\n".to_string(),
            env_warning: Some("running in LKG fallback shell".to_string()),
            returncode: 0,
            ..Default::default()
        }),
        Ok(ExecOutput::from_combined("ok\n", 0)),
    ]);

    let mut agent = Agent::new(model, Box::new(env), AgentConfig::default());
    let res = agent.run("Repair project flake").await.unwrap();
    assert_eq!(res.exit_status, ExitStatus::Submitted);
    assert_eq!(*lkg_flags.lock().unwrap(), vec![false, true, true]);
    assert!(agent.messages[3].content.contains("project flake"));
    assert!(agent.messages[3].content.contains("/workspace/flake.nix"));
    assert!(agent.messages[3].content.contains("syntax error"));
    assert!(agent.messages[5].content.contains("[Environment Warning]"));
    assert_eq!(res.result, "fixed");
}

#[tokio::test]
async fn agent_enforces_step_and_cost_limits_without_polluting_history() {
    let cfg_step = AgentConfig {
        step_limit: 1,
        ..Default::default()
    };
    let model_step = det_steps_model(
        vec![
            DeterministicStep::tool_call("c1", "bash", json!({ "command": "echo 1" })),
            DeterministicStep::tool_call("c2", "bash", json!({ "command": "echo 2" })),
        ],
        0.0,
    );
    let (env_step, _, _) = FakeEnv::new(vec![Ok(ExecOutput::from_combined("1\n", 0))]);
    let mut agent_step = Agent::new(model_step, Box::new(env_step), cfg_step);
    let res_step = agent_step.run("Hit step limit").await.unwrap();
    assert_eq!(res_step.exit_status, ExitStatus::LimitsExceeded);
    assert!(res_step.result.contains("Step limit reached"));
    assert!(agent_step
        .messages
        .iter()
        .all(|m| !m.content.contains("Step limit reached")));

    let saved_msgs = agent_step.messages.clone();
    let saved_stats = agent_step.model.stats();
    let model_resume = det_steps_model(
        vec![
            DeterministicStep::text("unused"),
            DeterministicStep::tool_call("s1", "submit", json!({ "summary": "continued" })),
        ],
        0.0,
    );
    let (env_resume, _, _) = FakeEnv::new(vec![]);
    let mut agent_resume = Agent::new(
        model_resume,
        Box::new(env_resume),
        AgentConfig {
            step_limit: 5,
            ..Default::default()
        },
    );
    let res_resume = agent_resume
        .resume(
            "Hit step limit",
            Some("please finish now"),
            saved_msgs,
            &saved_stats,
        )
        .await
        .unwrap();
    assert_eq!(res_resume.exit_status, ExitStatus::Submitted);
    assert_eq!(res_resume.result, "continued");
    assert!(agent_resume
        .messages
        .iter()
        .any(|m| m.role == Role::User && m.content == "please finish now"));

    let cfg_cost = AgentConfig {
        step_limit: 10,
        cost_limit: 1.0,
        ..Default::default()
    };
    let model_cost = det_steps_model(
        vec![
            DeterministicStep::tool_call("c1", "bash", json!({ "command": "echo 1" })),
            DeterministicStep::tool_call("c2", "bash", json!({ "command": "echo 2" })),
        ],
        1.5,
    );
    let (env_cost, _, _) = FakeEnv::new(vec![Ok(ExecOutput::from_combined("1\n", 0))]);
    let mut agent_cost = Agent::new(model_cost, Box::new(env_cost), cfg_cost);
    let res_cost = agent_cost.run("Hit cost limit").await.unwrap();
    assert_eq!(res_cost.exit_status, ExitStatus::LimitsExceeded);
    assert!(res_cost.result.contains("Cost limit reached"));
    assert!(agent_cost
        .messages
        .iter()
        .all(|m| !m.content.contains("Cost limit reached")));
}

#[tokio::test]
async fn agent_truncates_long_output() {
    let cfg = AgentConfig {
        max_output_chars: 200,
        ..Default::default()
    };
    let long_output = format!("HEAD-{}-TAIL", "x".repeat(2000));
    let model = det_steps_model(
        vec![
            DeterministicStep::tool_call("c1", "bash", json!({ "command": "cat big.log" })),
            DeterministicStep::tool_call("c2", "submit", json!({ "summary": "done" })),
        ],
        0.0,
    );
    let (env, _, _) = FakeEnv::new(vec![Ok(ExecOutput::from_combined(long_output, 0))]);

    let mut agent = Agent::new(model, Box::new(env), cfg);
    let res = agent.run("Read big output").await.unwrap();
    assert_eq!(res.exit_status, ExitStatus::Submitted);
    let obs = &agent.messages[3].content;
    assert!(obs.contains("HEAD-"));
    assert!(obs.contains("-TAIL"));
    assert!(obs.contains("[truncated "));
}

#[tokio::test]
async fn agent_rejects_plain_text_and_requires_tool_call() {
    let model = det_steps_model(
        vec![
            DeterministicStep::text("```bash\necho ignored\n```"),
            DeterministicStep::tool_call("t1", "submit", json!({ "summary": "used tool" })),
        ],
        0.0,
    );
    let (env, commands, _) = FakeEnv::new(vec![]);
    let mut agent = Agent::new(model, Box::new(env), AgentConfig::default());
    let res = agent.run("Enforce tools").await.unwrap();
    assert_eq!(res.exit_status, ExitStatus::Submitted);
    assert_eq!(res.result, "used tool");
    assert!(commands.lock().unwrap().is_empty());
    assert!(agent.messages[3]
        .content
        .contains("invoke at least one tool call"));
}

#[test]
fn cli_allows_no_interactive_without_yolo_and_rejects_removed_flags() {
    let parsed = Cli::try_parse_from(["mini-nix-agent", "run", "-t", "hi", "--no-interactive"])
        .expect("--no-interactive should parse without --yolo");
    match parsed.command {
        Commands::Run(args) => {
            assert!(args.no_interactive);
            assert_eq!(args.task.as_deref(), Some("hi"));
        }
        other => panic!("expected Run command, got {other:?}"),
    }

    assert!(Cli::try_parse_from(["mini-nix-agent", "run", "-t", "hi", "--yolo"]).is_err());
    assert!(Cli::try_parse_from([
        "mini-nix-agent",
        "run",
        "-t",
        "hi",
        "--keep-recent-observations",
        "4"
    ])
    .is_err());
    assert!(Cli::try_parse_from([
        "mini-nix-agent",
        "run",
        "-t",
        "hi",
        "--nixpkgs-flake",
        "nixpkgs"
    ])
    .is_err());
}
