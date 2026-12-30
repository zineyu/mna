use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use mini_nix_agent::agent::{AgentConfig, DefaultAgent, ExitStatus};
use mini_nix_agent::env::{Environment, ExecError, ExecOutput};
use mini_nix_agent::model::{DeterministicModel, ModelConfig};
use mini_nix_agent::trajectory::save_trajectory;
use serde_json::{json, Map, Value};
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

impl Environment for FakeEnv {
    fn execute(
        &self,
        command: &str,
        _cwd: Option<&str>,
        _timeout: Option<u64>,
    ) -> Result<ExecOutput, ExecError> {
        self.commands.lock().unwrap().push(command.to_string());
        self.responses
            .lock()
            .unwrap()
            .pop_front()
            .expect("FakeEnv ran out of responses")
    }

    fn template_vars(&self) -> Map<String, Value> {
        let mut vars = Map::new();
        vars.insert("cwd".into(), json!("/workspace"));
        vars.insert("project_root".into(), json!("/workspace"));
        vars.insert("is_git_project".into(), json!(true));
        vars.insert("agent_flake_nix".into(), json!(FAKE_AGENT_FLAKE));
        vars.insert("project_flake_uri".into(), json!("git+file:///workspace"));
        vars.insert("devshell_attr".into(), json!("default"));
        vars.insert("nix_pure".into(), json!(false));
        vars.insert("env_type".into(), json!("nix"));
        vars.insert("system".into(), json!("Linux"));
        vars.insert("release".into(), json!("6.x"));
        vars.insert("machine".into(), json!("x86_64"));
        vars
    }
}

fn det_model(outputs: Vec<&str>, cost_per_call: f64) -> Box<DeterministicModel> {
    Box::new(DeterministicModel::new(ModelConfig {
        provider: "deterministic".to_string(),
        model_name: "deterministic".to_string(),
        outputs: outputs.into_iter().map(ToString::to_string).collect(),
        cost_per_call,
        ..Default::default()
    }))
}

#[tokio::test(flavor = "multi_thread")]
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
        Ok(ExecOutput {
            output: "README.md\n".to_string(),
            returncode: 0,
        }),
        Ok(ExecOutput {
            output: "COMPLETE_TASK_AND_SUBMIT_FINAL_OUTPUT\nAll done!\n".to_string(),
            returncode: 0,
        }),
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
        &agent.env.template_vars(),
        run_res.exit_status,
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

#[tokio::test(flavor = "multi_thread")]
async fn agent_recovers_from_format_errors() {
    let model = det_model(
        vec![
            "No code block here.",
            "Two blocks:\n```bash\necho 1\n```\n```bash\necho 2\n```",
            "Submitting.\n```bash\necho COMPLETE_TASK_AND_SUBMIT_FINAL_OUTPUT\n```",
        ],
        0.0,
    );
    let (env, commands) = FakeEnv::new(vec![Ok(ExecOutput {
        output: "COMPLETE_TASK_AND_SUBMIT_FINAL_OUTPUT\n".to_string(),
        returncode: 0,
    })]);

    let mut agent = DefaultAgent::new(model, Box::new(env), AgentConfig::default());
    let res = agent.run("Test format errors").await.unwrap();
    assert_eq!(res.exit_status, ExitStatus::Submitted);
    assert_eq!(commands.lock().unwrap().len(), 1);
    assert!(agent.messages[3].content.contains("0 bash code block(s)"));
    assert!(agent.messages[5].content.contains("2 bash code block(s)"));
}

#[tokio::test(flavor = "multi_thread")]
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
        Ok(ExecOutput {
            output: "COMPLETE_TASK_AND_SUBMIT_FINAL_OUTPUT\nrecovered\n".to_string(),
            returncode: 0,
        }),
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

#[tokio::test(flavor = "multi_thread")]
async fn agent_enforces_step_and_cost_limits() {
    let cfg_step = AgentConfig {
        step_limit: 1,
        ..Default::default()
    };
    let model_step = det_model(vec!["```bash\necho 1\n```", "```bash\necho 2\n```"], 0.0);
    let (env_step, _) = FakeEnv::new(vec![Ok(ExecOutput {
        output: "1\n".to_string(),
        returncode: 0,
    })]);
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
    let (env_cost, _) = FakeEnv::new(vec![Ok(ExecOutput {
        output: "1\n".to_string(),
        returncode: 0,
    })]);
    let mut agent_cost = DefaultAgent::new(model_cost, Box::new(env_cost), cfg_cost);
    let res_cost = agent_cost.run("Hit cost limit").await.unwrap();
    assert_eq!(res_cost.exit_status, ExitStatus::LimitsExceeded);
    assert!(res_cost.result.contains("Cost limit reached"));
}

#[tokio::test(flavor = "multi_thread")]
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
        Ok(ExecOutput {
            output: long_output,
            returncode: 0,
        }),
        Ok(ExecOutput {
            output: "COMPLETE_TASK_AND_SUBMIT_FINAL_OUTPUT\n".to_string(),
            returncode: 0,
        }),
    ]);

    let mut agent = DefaultAgent::new(model, Box::new(env), cfg);
    let res = agent.run("Read big output").await.unwrap();
    assert_eq!(res.exit_status, ExitStatus::Submitted);
    let obs = &agent.messages[3].content;
    assert!(obs.contains("HEAD-"));
    assert!(obs.contains("-TAIL"));
    assert!(obs.contains("[truncated "));
}
