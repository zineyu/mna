use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use mini_nix_agent::agent::{
    check_submission, ActionPolicy, AgentConfig, DefaultAgent, ExitStatus, NoopEventSink,
    PolicyDecision,
};
use mini_nix_agent::cli::{run_cli, Cli, Commands, NixShellArgs, RunArgs};
use mini_nix_agent::env::{EnvInfo, Environment, ExecError, ExecOutput, OutputChunkCallback};
use mini_nix_agent::model::{DeterministicModel, DeterministicModelConfig};
use mini_nix_agent::trajectory::save_trajectory;
use serde_json::Value;
use tempfile::TempDir;

const FAKE_AGENT_FLAKE: &str = "/tmp/mini-nix-agent/projects/demo-12345678/flake.nix";

struct FakeEnv {
    responses: Mutex<VecDeque<Result<ExecOutput, ExecError>>>,
    commands: Arc<Mutex<Vec<String>>>,
}

impl FakeEnv {
    fn new(responses: Vec<Result<ExecOutput, ExecError>>) -> (Self, Arc<Mutex<Vec<String>>>) {
        let commands = Arc::new(Mutex::new(Vec::new()));
        (
            Self {
                responses: Mutex::new(VecDeque::from(responses)),
                commands: Arc::clone(&commands),
            },
            commands,
        )
    }
}

#[async_trait]
impl Environment for FakeEnv {
    async fn execute_streaming(
        &self,
        command: &str,
        _cwd: Option<&str>,
        _timeout: Option<u64>,
        _on_chunk: Option<OutputChunkCallback>,
    ) -> Result<ExecOutput, ExecError> {
        self.commands.lock().unwrap().push(command.to_string());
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

fn det_model(outputs: Vec<&str>, cost_per_call: f64) -> Box<DeterministicModel> {
    Box::new(DeterministicModel::new(DeterministicModelConfig {
        model_name: "deterministic".to_string(),
        outputs: outputs.into_iter().map(ToString::to_string).collect(),
        cost_per_call,
    }))
}

#[tokio::test]
async fn agent_prompt_exposes_editable_agent_flake_path_and_saves_trajectory() {
    let tmp = TempDir::new().unwrap();
    let model = det_model(
        vec![
            "Inspecting repo.\n```bash\nls -la\n```",
            "Done.\n```bash\necho COMPLETE_TASK_AND_SUBMIT_FINAL_OUTPUT && echo 'All done!'\n```",
        ],
        0.1,
    );
    let (env, commands) = FakeEnv::new(vec![
        Ok(ExecOutput::from_combined("README.md\n", 0)),
        Ok(ExecOutput::from_combined(
            "COMPLETE_TASK_AND_SUBMIT_FINAL_OUTPUT\nAll done!\n",
            0,
        )),
    ]);

    let mut agent = DefaultAgent::new(model, Box::new(env), AgentConfig::default());
    let run_res = agent.run("Inspect the repo").await.unwrap();
    assert_eq!(run_res.exit_status, ExitStatus::Submitted);
    assert!(run_res.result.contains("All done!"));
    assert_eq!(
        *commands.lock().unwrap(),
        vec![
            "ls -la",
            "echo COMPLETE_TASK_AND_SUBMIT_FINAL_OUTPUT && echo 'All done!'"
        ]
    );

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
async fn agent_recovers_from_format_errors() {
    let model = det_model(
        vec![
            "No code block here.",
            "Two blocks:\n```bash\necho 1\n```\n```bash\necho 2\n```",
            "Submitting.\n```bash\necho COMPLETE_TASK_AND_SUBMIT_FINAL_OUTPUT\n```",
        ],
        0.0,
    );
    let (env, commands) = FakeEnv::new(vec![Ok(ExecOutput::from_combined(
        "COMPLETE_TASK_AND_SUBMIT_FINAL_OUTPUT\n",
        0,
    ))]);

    let mut agent = DefaultAgent::new(model, Box::new(env), AgentConfig::default());
    let res = agent.run("Test format errors").await.unwrap();
    assert_eq!(res.exit_status, ExitStatus::Submitted);
    assert_eq!(commands.lock().unwrap().len(), 1);
    assert!(agent.messages[3].content.contains("0 bash code block(s)"));
    assert!(agent.messages[5].content.contains("2 bash code block(s)"));
}

#[tokio::test]
async fn agent_recovers_from_timeout() {
    let model = det_model(
        vec![
            "```bash\nsleep 10\n```",
            "```bash\necho COMPLETE_TASK_AND_SUBMIT_FINAL_OUTPUT && echo recovered\n```",
        ],
        0.0,
    );
    let (env, _) = FakeEnv::new(vec![
        Err(ExecError::Timeout {
            command: "sleep 10".to_string(),
            timeout_secs: 2,
            partial_output: "partial log".to_string(),
        }),
        Ok(ExecOutput::from_combined(
            "COMPLETE_TASK_AND_SUBMIT_FINAL_OUTPUT\nrecovered\n",
            0,
        )),
    ]);

    let mut agent = DefaultAgent::new(model, Box::new(env), AgentConfig::default());
    let res = agent.run("Handle timeout").await.unwrap();
    assert_eq!(res.exit_status, ExitStatus::Submitted);
    assert!(res.result.contains("recovered"));
    assert!(agent.messages[3]
        .content
        .contains("timed out after 2 seconds"));
    assert!(agent.messages[3].content.contains("partial log"));
}

#[tokio::test]
async fn agent_recovers_from_env_build_failed() {
    let model = det_model(
        vec![
            "```bash\necho first\n```",
            "```bash\necho fix\n```",
            "```bash\necho COMPLETE_TASK_AND_SUBMIT_FINAL_OUTPUT && echo fixed\n```",
        ],
        0.0,
    );
    let (env, _) = FakeEnv::new(vec![
        Err(ExecError::EnvBuildFailed {
            error: "syntax error, unexpected ';'".to_string(),
            lkg_available: true,
        }),
        Ok(ExecOutput {
            stdout: "repaired\n".to_string(),
            env_warning: Some("running in LKG fallback shell".to_string()),
            returncode: 0,
            ..Default::default()
        }),
        Ok(ExecOutput::from_combined(
            "COMPLETE_TASK_AND_SUBMIT_FINAL_OUTPUT\nfixed\n",
            0,
        )),
    ]);

    let mut agent = DefaultAgent::new(model, Box::new(env), AgentConfig::default());
    let res = agent.run("Repair flake").await.unwrap();
    assert_eq!(res.exit_status, ExitStatus::Submitted);
    assert!(agent.messages[3].content.contains("syntax error"));
    assert!(agent.messages[3].content.contains("last-known-good"));
    assert!(agent.messages[5].content.contains("[Environment Warning]"));
    assert!(agent.messages[5].content.contains("LKG fallback shell"));
    assert!(res.result.contains("fixed"));
}

#[tokio::test]
async fn agent_enforces_step_and_cost_limits() {
    let cfg_step = AgentConfig {
        step_limit: 1,
        ..Default::default()
    };
    let model_step = det_model(vec!["```bash\necho 1\n```", "```bash\necho 2\n```"], 0.0);
    let (env_step, _) = FakeEnv::new(vec![Ok(ExecOutput::from_combined("1\n", 0))]);
    let mut agent_step = DefaultAgent::new(model_step, Box::new(env_step), cfg_step);
    let res_step = agent_step.run("Hit step limit").await.unwrap();
    assert_eq!(res_step.exit_status, ExitStatus::LimitsExceeded);
    assert!(res_step.result.contains("Step limit reached"));

    let cfg_cost = AgentConfig {
        step_limit: 10,
        cost_limit: 1.0,
        ..Default::default()
    };
    let model_cost = det_model(vec!["```bash\necho 1\n```", "```bash\necho 2\n```"], 1.5);
    let (env_cost, _) = FakeEnv::new(vec![Ok(ExecOutput::from_combined("1\n", 0))]);
    let mut agent_cost = DefaultAgent::new(model_cost, Box::new(env_cost), cfg_cost);
    let res_cost = agent_cost.run("Hit cost limit").await.unwrap();
    assert_eq!(res_cost.exit_status, ExitStatus::LimitsExceeded);
    assert!(res_cost.result.contains("Cost limit reached"));
}

#[tokio::test]
async fn agent_truncates_long_output() {
    let cfg = AgentConfig {
        max_output_chars: 200,
        ..Default::default()
    };
    let long_output = format!("HEAD-{}-TAIL", "x".repeat(2000));
    let model = det_model(
        vec![
            "```bash\ncat big.log\n```",
            "```bash\necho COMPLETE_TASK_AND_SUBMIT_FINAL_OUTPUT\n```",
        ],
        0.0,
    );
    let (env, _) = FakeEnv::new(vec![
        Ok(ExecOutput::from_combined(long_output, 0)),
        Ok(ExecOutput::from_combined(
            "COMPLETE_TASK_AND_SUBMIT_FINAL_OUTPUT\n",
            0,
        )),
    ]);

    let mut agent = DefaultAgent::new(model, Box::new(env), cfg);
    let res = agent.run("Read big output").await.unwrap();
    assert_eq!(res.exit_status, ExitStatus::Submitted);
    let obs = &agent.messages[3].content;
    assert!(obs.contains("HEAD-"));
    assert!(obs.contains("-TAIL"));
    assert!(obs.contains("[truncated "));
}

#[test]
fn submission_ignores_stderr_and_hook_output() {
    let with_noisy_hook_and_stderr = ExecOutput {
        stdout: "COMPLETE_TASK_AND_SUBMIT_FINAL_OUTPUT\nall good\n".to_string(),
        stderr: "warning: something\n".to_string(),
        hook_output: "Welcome to devShell!\n".to_string(),
        env_warning: Some("fallback warning".to_string()),
        returncode: 0,
        ..Default::default()
    };
    assert_eq!(
        check_submission(&with_noisy_hook_and_stderr).as_deref(),
        Some("all good\n")
    );

    let marker_only_in_stderr = ExecOutput {
        stdout: "normal output\n".to_string(),
        stderr: "COMPLETE_TASK_AND_SUBMIT_FINAL_OUTPUT\n".to_string(),
        returncode: 0,
        ..Default::default()
    };
    assert!(check_submission(&marker_only_in_stderr).is_none());
}

struct ScriptedPolicy {
    reviews: VecDeque<PolicyDecision>,
    confirm_replies: VecDeque<Option<String>>,
}

#[async_trait]
impl ActionPolicy for ScriptedPolicy {
    async fn review_action(&mut self, action: &str) -> anyhow::Result<PolicyDecision> {
        Ok(self
            .reviews
            .pop_front()
            .unwrap_or_else(|| PolicyDecision::Execute(action.to_string())))
    }

    async fn confirm_submission(&mut self, _summary: &str) -> anyhow::Result<Option<String>> {
        Ok(self.confirm_replies.pop_front().unwrap_or(None))
    }
}

#[tokio::test]
async fn agent_policy_skip_side_command_and_confirm_exit() {
    let model = det_model(
        vec![
            "```bash\nrm -rf bad\n```",
            "```bash\necho COMPLETE_TASK_AND_SUBMIT_FINAL_OUTPUT && echo draft\n```",
            "```bash\necho COMPLETE_TASK_AND_SUBMIT_FINAL_OUTPUT && echo final\n```",
        ],
        0.0,
    );
    let (env, commands) = FakeEnv::new(vec![
        // Side command runs out-of-band before approving the submit command.
        Ok(ExecOutput::from_combined("side ok\n", 0)),
        Ok(ExecOutput::from_combined(
            "COMPLETE_TASK_AND_SUBMIT_FINAL_OUTPUT\ndraft\n",
            0,
        )),
        Ok(ExecOutput::from_combined(
            "COMPLETE_TASK_AND_SUBMIT_FINAL_OUTPUT\nfinal\n",
            0,
        )),
    ]);
    let policy = ScriptedPolicy {
        reviews: VecDeque::from([
            PolicyDecision::Skip("Do not delete".to_string()),
            PolicyDecision::RunSideCommand("pwd".to_string()),
            PolicyDecision::Execute(
                "echo COMPLETE_TASK_AND_SUBMIT_FINAL_OUTPUT && echo draft".to_string(),
            ),
            PolicyDecision::Execute(
                "echo COMPLETE_TASK_AND_SUBMIT_FINAL_OUTPUT && echo final".to_string(),
            ),
        ]),
        confirm_replies: VecDeque::from([Some("Please double check".to_string()), None]),
    };

    let mut agent = DefaultAgent::with_hooks(
        model,
        Box::new(env),
        AgentConfig::default(),
        Box::new(policy),
        Arc::new(NoopEventSink),
    );
    let res = agent.run("Test policy").await.unwrap();
    assert_eq!(res.exit_status, ExitStatus::Submitted);
    assert!(res.result.contains("final"));
    assert_eq!(
        *commands.lock().unwrap(),
        vec![
            "pwd",
            "echo COMPLETE_TASK_AND_SUBMIT_FINAL_OUTPUT && echo draft",
            "echo COMPLETE_TASK_AND_SUBMIT_FINAL_OUTPUT && echo final",
        ]
    );
    assert!(agent.messages[3].content.contains("Do not delete"));
    assert!(agent
        .messages
        .iter()
        .any(|m| m.content == "Please double check"));
}

#[tokio::test]
async fn cli_no_interactive_requires_yolo() {
    let cli = Cli {
        command: Commands::Run(RunArgs {
            task: Some("hi".to_string()),
            model: "gpt-4o".to_string(),
            provider: "deterministic".to_string(),
            base_url: None,
            api_key_env: None,
            input_cost_per_million: 0.0,
            output_cost_per_million: 0.0,
            step_limit: 5,
            cost_limit: 1.0,
            yolo: false,
            human: false,
            no_interactive: true,
            output: None,
            nix: NixShellArgs {
                cwd: None,
                agent_dir: None,
                agent_flake: None,
                flake: None,
                devshell: None,
                no_flake: true,
                nixpkgs_flake: "nixpkgs".to_string(),
                pure: false,
                no_pure: false,
                timeout: 60,
                env_build_timeout: 300,
            },
        }),
    };
    let err = run_cli(cli).await.unwrap_err();
    assert!(err.to_string().contains("--no-interactive requires --yolo"));
}
