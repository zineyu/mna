use std::sync::Arc;

use async_trait::async_trait;
use mini_nix_agent::agent::{
    AgentConfig, AgentEngine, ResumeTarget, SessionController, ToolRegistry,
};
use mini_nix_agent::core::{
    CancellationToken, EnvSnapshot, Message, SessionMetrics, SessionRecord, SessionStatus,
    SessionStore, ToolCall,
};
use mini_nix_agent::env::{Environment, ExecError, ExecOptions, ExecOutput};
use mini_nix_agent::model::{DeterministicModel, DeterministicStep};
use mini_nix_agent::store::{
    default_db_path, export_session_json, import_session_json, SqliteStore,
};
use serde_json::json;
use tempfile::TempDir;

struct StaticEnv;

impl StaticEnv {
    fn snapshot() -> EnvSnapshot {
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
        panic!("StaticEnv should not execute commands in this test")
    }

    fn env_snapshot(&self) -> EnvSnapshot {
        Self::snapshot()
    }
}

#[tokio::test]
async fn session_controller_resumes_interrupted_tool_call_and_round_trips_json() {
    let tmp = TempDir::new().unwrap();
    let store: Arc<dyn SessionStore> =
        Arc::new(SqliteStore::open(&default_db_path(tmp.path())).unwrap());

    let seeded = SessionRecord {
        id: "s-interrupted".to_string(),
        task: "Resume me".to_string(),
        project_root: "/workspace".to_string(),
        status: SessionStatus::Running,
        summary: String::new(),
        metrics: SessionMetrics {
            provider: "deterministic".to_string(),
            model_name: "deterministic".to_string(),
            n_calls: 1,
            prompt_tokens: 10,
            cached_tokens: 0,
            completion_tokens: 5,
            cost_usd: 0.1,
        },
        env: StaticEnv::snapshot(),
        messages: vec![
            Message::system("sys", 1.0),
            Message::user("Resume me", 2.0),
            Message::assistant(
                "",
                None,
                Vec::new(),
                vec![ToolCall {
                    id: "orphan_1".to_string(),
                    name: "bash".to_string(),
                    arguments: json!({ "command": "sleep 999" }),
                    thought_signatures: None,
                }],
                None,
                3.0,
            ),
        ],
        created_at: 1.0,
        updated_at: 3.0,
    };
    store.create_session(&seeded).await.unwrap();

    let model = Arc::new(DeterministicModel::from_steps(vec![
        DeterministicStep::tool_call("final_1", "submit", json!({ "summary": "resumed ok" })),
    ]));
    let engine = AgentEngine::new(
        model,
        Arc::new(StaticEnv),
        ToolRegistry::with_builtins(),
        AgentConfig::default(),
    );
    let mut controller = SessionController::new(engine, Arc::clone(&store));
    controller
        .load_resumed(&ResumeTarget::Latest, import_session_json)
        .await
        .unwrap();

    let outcome = controller
        .run_turn(None, None, CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(outcome.status, SessionStatus::Submitted);
    assert_eq!(outcome.summary, "resumed ok");

    let after = store.load_session("s-interrupted").await.unwrap();
    assert_eq!(after.status, SessionStatus::Submitted);
    assert_eq!(after.summary, "resumed ok");
    assert_eq!(after.metrics.n_calls, 2);
    match &after.messages[3] {
        Message::Tool {
            call_id, result, ..
        } => {
            assert_eq!(call_id, "orphan_1");
            assert!(result.is_error);
            assert!(result.output.contains("interrupted"));
        }
        other => panic!("expected repaired tool message, got {other:?}"),
    }

    let json_path = tmp.path().join("exported.session.json");
    export_session_json(&json_path, &after).unwrap();
    let imported = import_session_json(&json_path).unwrap();
    assert_eq!(imported.task, "Resume me");
    assert_eq!(imported.summary, "resumed ok");
    assert_eq!(imported.status, SessionStatus::Submitted);
    assert_eq!(imported.messages.len(), after.messages.len());
}
