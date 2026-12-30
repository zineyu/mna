use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use mini_nix_agent::agent::{Agent, AgentConfig, ExitStatus};
use mini_nix_agent::env::{EnvSnapshot, Environment, ExecError, ExecOptions, ExecOutput};
use mini_nix_agent::events::EventConsumer;
use mini_nix_agent::model::{
    DeterministicModel, DeterministicStep, Message, ModelStats, Role, ToolCall,
};
use mini_nix_agent::trajectory::{load_trajectory_json, save_trajectory, SqliteTrajectoryStore};
use serde_json::json;
use tempfile::TempDir;

struct StaticEnv {
    responses: Mutex<VecDeque<Result<ExecOutput, ExecError>>>,
}

impl StaticEnv {
    fn new(responses: Vec<Result<ExecOutput, ExecError>>) -> Self {
        Self {
            responses: Mutex::new(VecDeque::from(responses)),
        }
    }

    fn info() -> EnvSnapshot {
        EnvSnapshot {
            cwd: "/workspace".to_string(),
            project_root: "/workspace".to_string(),
            is_git_project: true,
            agent_flake_nix: "/tmp/agent/flake.nix".to_string(),
            project_flake_uri: "none".to_string(),
            devshell_attr: "default".to_string(),
            nix_pure: false,
            env_type: "nix".to_string(),
            system: "Linux".to_string(),
            release: "6.x".to_string(),
            machine: "x86_64".to_string(),
        }
    }
}

#[async_trait]
impl Environment for StaticEnv {
    async fn execute_streaming(
        &self,
        _command: &str,
        _opts: ExecOptions<'_>,
    ) -> Result<ExecOutput, ExecError> {
        self.responses
            .lock()
            .unwrap()
            .pop_front()
            .expect("StaticEnv ran out of responses")
    }

    fn env_snapshot(&self) -> EnvSnapshot {
        Self::info()
    }
}

#[test]
fn sqlite_store_incremental_persist_list_and_load() {
    let tmp = TempDir::new().unwrap();
    let db_path = tmp.path().join("trajectories.db");
    let store = SqliteTrajectoryStore::open(&db_path).unwrap();
    let env_info = StaticEnv::info();

    store
        .create_session("s-1", "Fix tests", "/workspace", &env_info)
        .unwrap();
    store
        .append_message("s-1", 0, &Message::text(Role::System, "sys", 1.0))
        .unwrap();
    store
        .append_message("s-1", 1, &Message::text(Role::User, "Fix tests", 2.0))
        .unwrap();
    store
        .append_message(
            "s-1",
            2,
            &Message {
                role: Role::Assistant,
                content: "running".to_string(),
                timestamp: 3.0,
                tool_calls: vec![ToolCall {
                    id: "tc_1".to_string(),
                    name: "bash".to_string(),
                    arguments: json!({ "command": "cargo test" }),
                    thought_signatures: Some(vec!["sig_tc".to_string()]),
                }],
                tool_call_id: None,
                tool_name: None,
                reasoning_content: Some("thinking".to_string()),
                thought_signatures: vec!["sig_turn".to_string()],
                extra: serde_json::Map::default(),
            },
        )
        .unwrap();
    let stats = ModelStats {
        provider: "openai".to_string(),
        model_name: "gpt-4o".to_string(),
        n_calls: 1,
        prompt_tokens: 100,
        cached_tokens: 40,
        completion_tokens: 20,
        cost: 0.01,
    };
    store.update_stats("s-1", &stats).unwrap();

    let latest = store.latest_session_id(Some("/workspace")).unwrap();
    assert_eq!(latest.as_deref(), Some("s-1"));

    let listed = store.list_sessions(Some("/workspace"), 10).unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].id, "s-1");
    assert_eq!(listed[0].exit_status, "Running");
    assert_eq!(listed[0].message_count, 3);
    assert_eq!(listed[0].n_calls, 1);

    let loaded = store.load_session("s-1").unwrap();
    assert_eq!(loaded.messages.len(), 3);
    assert_eq!(loaded.messages[2].tool_calls[0].id, "tc_1");
    assert_eq!(
        loaded.messages[2].tool_calls[0].thought_signatures,
        Some(vec!["sig_tc".to_string()])
    );
    assert_eq!(
        loaded.messages[2].reasoning_content.as_deref(),
        Some("thinking")
    );
    assert_eq!(loaded.messages[2].thought_signatures, vec!["sig_turn"]);
    assert_eq!(loaded.model_stats.cached_tokens, 40);

    store
        .finish_session("s-1", "Submitted", "done", &stats)
        .unwrap();
    let finished = store.load_session("s-1").unwrap();
    assert_eq!(finished.exit_status, "Submitted");
    assert_eq!(finished.result, "done");
}

#[tokio::test]
async fn sqlite_resume_recovers_interrupted_tool_call_and_finishes() {
    let tmp = TempDir::new().unwrap();
    let db_path = tmp.path().join("trajectories.db");
    let store = Arc::new(Mutex::new(SqliteTrajectoryStore::open(&db_path).unwrap()));
    let env_info = StaticEnv::info();

    // Seed an interrupted session ending with an unanswered assistant tool call.
    {
        let guard = store.lock().unwrap();
        guard
            .create_session("s-interrupted", "Resume me", "/workspace", &env_info)
            .unwrap();
        guard
            .append_message("s-interrupted", 0, &Message::text(Role::System, "sys", 1.0))
            .unwrap();
        guard
            .append_message(
                "s-interrupted",
                1,
                &Message::text(Role::User, "Resume me", 2.0),
            )
            .unwrap();
        guard
            .append_message(
                "s-interrupted",
                2,
                &Message {
                    role: Role::Assistant,
                    content: String::new(),
                    timestamp: 3.0,
                    tool_calls: vec![ToolCall {
                        id: "orphan_1".to_string(),
                        name: "bash".to_string(),
                        arguments: json!({ "command": "sleep 999" }),
                        thought_signatures: None,
                    }],
                    tool_call_id: None,
                    tool_name: None,
                    reasoning_content: None,
                    thought_signatures: Vec::new(),
                    extra: serde_json::Map::default(),
                },
            )
            .unwrap();
        guard
            .update_stats(
                "s-interrupted",
                &ModelStats {
                    provider: "deterministic".to_string(),
                    model_name: "deterministic".to_string(),
                    n_calls: 1,
                    prompt_tokens: 0,
                    cached_tokens: 0,
                    completion_tokens: 0,
                    cost: 0.1,
                },
            )
            .unwrap();
    }

    let loaded = store.lock().unwrap().load_session("s-interrupted").unwrap();
    let (event_tx, event_rx) = tokio::sync::mpsc::unbounded_channel();
    let consumer = tokio::spawn(
        EventConsumer::new(
            false,
            Some((Arc::clone(&store), "s-interrupted".to_string())),
        )
        .run(event_rx),
    );
    let model = Box::new(DeterministicModel::from_steps(
        vec![
            DeterministicStep::text("unused step 0"),
            DeterministicStep::tool_call("final_1", "submit", json!({ "summary": "resumed ok" })),
        ],
        0.1,
    ));
    let env = Box::new(StaticEnv::new(vec![]));
    let mut agent = Agent::new(model, env, AgentConfig::default()).with_events(event_tx);

    let res = agent
        .resume(&loaded.task, None, loaded.messages, &loaded.model_stats)
        .await
        .unwrap();
    consumer.await.unwrap();
    assert_eq!(res.exit_status, ExitStatus::Submitted);
    assert_eq!(res.result, "resumed ok");

    store
        .lock()
        .unwrap()
        .finish_session(
            "s-interrupted",
            res.exit_status.as_str(),
            &res.result,
            &agent.model.stats(),
        )
        .unwrap();

    let after = store.lock().unwrap().load_session("s-interrupted").unwrap();
    assert_eq!(after.exit_status, "Submitted");
    assert_eq!(after.messages[3].role, Role::Tool);
    assert_eq!(after.messages[3].tool_call_id.as_deref(), Some("orphan_1"));
    assert!(after.messages[3].content.contains("interrupted"));
    assert_eq!(after.model_stats.n_calls, 2);
}

#[test]
fn load_legacy_traj_json_round_trip() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("legacy.traj.json");
    let messages = vec![
        Message::text(Role::System, "sys", 1.0),
        Message::text(Role::User, "task prompt", 2.0),
    ];
    let stats = ModelStats {
        provider: "openai".to_string(),
        model_name: "gpt-4o".to_string(),
        n_calls: 3,
        prompt_tokens: 300,
        cached_tokens: 0,
        completion_tokens: 90,
        cost: 0.05,
    };
    save_trajectory(
        &path,
        &messages,
        &stats,
        &StaticEnv::info(),
        "Submitted",
        "done",
    )
    .unwrap();

    let loaded = load_trajectory_json(&path).unwrap();
    assert_eq!(loaded.messages.len(), 2);
    assert_eq!(loaded.task, "task prompt");
    assert_eq!(loaded.project_root, "/workspace");
    assert_eq!(loaded.model_stats.n_calls, 3);
    assert_eq!(loaded.exit_status, "Submitted");
}
