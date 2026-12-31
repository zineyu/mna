use mna_core::{
    EnvSnapshot, Message, SessionMetrics, SessionRecord, SessionStatus, SessionStore, TokenUsage,
    ToolCall, ToolMetadata, ToolResult,
};
use mna_store::{default_db_path, export_session_json, import_session_json, SqliteStore};
use serde_json::json;
use tempfile::TempDir;

fn sample_env(root: &str) -> EnvSnapshot {
    EnvSnapshot {
        cwd: root.to_string(),
        project_root: root.to_string(),
        is_git_project: true,
        agent_flake_nix: format!("{root}/.mna/flake.nix"),
        project_flake_uri: "none".to_string(),
        devshell_attr: "default".to_string(),
        nix_pure: false,
        env_type: "nix".to_string(),
        system: "Linux".to_string(),
        release: "6.x".to_string(),
        machine: "x86_64".to_string(),
    }
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn sqlite_store_atomic_lifecycle_and_delete_cascade() {
    let tmp = TempDir::new().unwrap();
    let db_path = default_db_path(tmp.path());
    let store = SqliteStore::open(&db_path).unwrap();

    let rec = SessionRecord {
        id: "s-1".to_string(),
        task: "Fix tests".to_string(),
        project_root: "/workspace-a".to_string(),
        status: SessionStatus::Running,
        summary: String::new(),
        metrics: SessionMetrics {
            provider: "openai".to_string(),
            model_name: "gpt-4o".to_string(),
            ..Default::default()
        },
        env: sample_env("/workspace-a"),
        messages: vec![
            Message::system("sys prompt", 1.0),
            Message::user("Fix tests", 2.0),
        ],
        created_at: 10.0,
        updated_at: 10.0,
    };
    store.create_session(&rec).await.unwrap();

    let usage = TokenUsage {
        prompt_tokens: 120,
        cached_tokens: 40,
        completion_tokens: 30,
    };
    let assistant = Message::assistant(
        "running tests",
        Some("need cargo test".to_string()),
        vec!["sig-turn".to_string()],
        vec![ToolCall {
            id: "tc-1".to_string(),
            name: "shell".to_string(),
            arguments: json!({ "command": "cargo test" }),
            thought_signatures: Some(vec!["sig-tc".to_string()]),
        }],
        Some(usage),
        3.0,
    );
    let metrics = SessionMetrics {
        provider: "openai".to_string(),
        model_name: "gpt-4o".to_string(),
        n_calls: 1,
        prompt_tokens: 120,
        cached_tokens: 40,
        completion_tokens: 30,
        cost_usd: 0.015,
    };
    store
        .append_message("s-1", 2, &assistant, Some(&metrics))
        .await
        .unwrap();

    let tool_msg = Message::tool(
        "tc-1",
        "shell",
        ToolResult::shell("ok\n", 0, Some("fallback warning".to_string()), 10, 0),
        4.0,
    );
    store
        .append_message("s-1", 3, &tool_msg, None)
        .await
        .unwrap();

    let loaded = store.load_session("s-1").await.unwrap();
    assert_eq!(loaded.messages.len(), 4);
    assert_eq!(loaded.status, SessionStatus::Running);
    assert_eq!(loaded.metrics.n_calls, 1);
    assert_eq!(loaded.metrics.cached_tokens, 40);
    assert_eq!(loaded.messages[2], assistant);
    assert_eq!(loaded.messages[3], tool_msg);
    match &loaded.messages[3] {
        Message::Tool { result, .. } => match &result.metadata {
            ToolMetadata::Shell {
                exit_code,
                env_warning,
                truncated_stdout_bytes,
                submitted,
                ..
            } => {
                assert_eq!(*exit_code, 0);
                assert_eq!(env_warning.as_deref(), Some("fallback warning"));
                assert_eq!(*truncated_stdout_bytes, 10);
                assert!(!*submitted);
            }
            other @ ToolMetadata::Generic { .. } => {
                panic!("expected shell metadata, got {other:?}")
            }
        },
        other => panic!("expected tool message, got {other:?}"),
    }

    let other = SessionRecord {
        id: "s-2".to_string(),
        project_root: "/workspace-b".to_string(),
        messages: vec![Message::user("other task", 5.0)],
        created_at: loaded.updated_at + 10.0,
        updated_at: loaded.updated_at + 10.0,
        ..rec.clone()
    };
    store.create_session(&other).await.unwrap();

    assert_eq!(
        store
            .latest_session_id(Some("/workspace-a"))
            .await
            .unwrap()
            .as_deref(),
        Some("s-1")
    );
    assert_eq!(
        store.latest_session_id(None).await.unwrap().as_deref(),
        Some("s-2")
    );

    let list_a = store.list_sessions(Some("/workspace-a"), 10).await.unwrap();
    assert_eq!(list_a.len(), 1);
    assert_eq!(list_a[0].id, "s-1");
    assert_eq!(list_a[0].message_count, 4);
    assert_eq!(list_a[0].n_calls, 1);
    assert!((list_a[0].cost_usd - 0.015).abs() < 1e-9);

    store
        .finish_session("s-1", SessionStatus::Submitted, "all fixed", &metrics)
        .await
        .unwrap();
    let finished = store.load_session("s-1").await.unwrap();
    assert_eq!(finished.status, SessionStatus::Submitted);
    assert_eq!(finished.summary, "all fixed");

    assert!(store.delete_session("s-1").await.unwrap());
    assert!(!store.delete_session("s-1").await.unwrap());
    assert!(store.load_session("s-1").await.is_err());

    let exported_path = tmp.path().join("exported.session.json");
    export_session_json(&exported_path, &finished).unwrap();
    let imported = import_session_json(&exported_path).unwrap();
    assert_eq!(imported.id, finished.id);
    assert_eq!(imported.status, SessionStatus::Submitted);
    assert_eq!(imported.summary, "all fixed");
    assert_eq!(imported.messages, finished.messages);
}

#[tokio::test]
async fn sqlite_store_handles_concurrent_appends() {
    let tmp = TempDir::new().unwrap();
    let store = SqliteStore::open(&default_db_path(tmp.path())).unwrap();
    let rec = SessionRecord {
        id: "s-conc".to_string(),
        task: "concurrent".to_string(),
        project_root: "/workspace".to_string(),
        status: SessionStatus::Running,
        summary: String::new(),
        metrics: SessionMetrics::default(),
        env: sample_env("/workspace"),
        messages: Vec::new(),
        created_at: 1.0,
        updated_at: 1.0,
    };
    store.create_session(&rec).await.unwrap();

    let mut handles = Vec::new();
    for seq in 0..20usize {
        let store_clone = store.clone();
        handles.push(tokio::spawn(async move {
            #[allow(clippy::cast_precision_loss)]
            let ts = seq as f64;
            store_clone
                .append_message(
                    "s-conc",
                    seq,
                    &Message::user(format!("msg-{seq}"), ts),
                    None,
                )
                .await
                .unwrap();
        }));
    }
    for h in handles {
        h.await.unwrap();
    }

    let loaded = store.load_session("s-conc").await.unwrap();
    assert_eq!(loaded.messages.len(), 20);
    for (i, msg) in loaded.messages.iter().enumerate() {
        match msg {
            Message::User { content, .. } => assert_eq!(content, &format!("msg-{i}")),
            other => panic!("unexpected message: {other:?}"),
        }
    }
}
