pub mod env;
pub mod events;
pub mod message;
pub mod metrics;
pub mod session;
pub mod store;

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

pub use env::{EnvHealth, EnvSnapshot, FlakeSource, OutputStream};
pub use events::RuntimeEvent;
pub use message::{Message, ToolCall, ToolDefinition, ToolMetadata, ToolResult};
pub use metrics::{default_cost_rates, CostRates, SessionMetrics, TokenUsage};
pub use session::{SessionRecord, SessionStatus, SessionSummary};
pub use store::{MemorySessionStore, SessionStore};
pub use tokio_util::sync::CancellationToken;

static SESSION_SEQ: AtomicU64 = AtomicU64::new(0);

pub fn now_timestamp() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64())
}

pub fn generate_session_id() -> String {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis());
    let pid = std::process::id();
    let seq = SESSION_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("s-{millis}-{pid}-{seq}")
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn message_tagged_enum_round_trips_json() {
        let msgs = vec![
            Message::system("sys prompt", 1.0),
            Message::user("fix bug", 2.0),
            Message::assistant(
                "checking",
                Some("need to inspect".to_string()),
                vec!["sig1".to_string()],
                vec![ToolCall {
                    id: "tc1".to_string(),
                    name: "shell".to_string(),
                    arguments: json!({ "command": "ls" }),
                    thought_signatures: Some(vec!["sig_tc".to_string()]),
                }],
                Some(TokenUsage {
                    prompt_tokens: 100,
                    cached_tokens: 25,
                    completion_tokens: 10,
                }),
                3.0,
            ),
            Message::tool(
                "tc1",
                "shell",
                ToolResult::shell("README.md\n", 0, None, 0, 0),
                4.0,
            ),
        ];

        let encoded = serde_json::to_string(&msgs).unwrap();
        let decoded: Vec<Message> = serde_json::from_str(&encoded).unwrap();
        assert_eq!(msgs, decoded);
        assert_eq!(decoded[0].role_str(), "system");
        assert_eq!(decoded[1].role_str(), "user");
        assert_eq!(decoded[2].role_str(), "assistant");
        assert_eq!(decoded[3].role_str(), "tool");
        assert!((decoded[3].timestamp() - 4.0).abs() < f64::EPSILON);

        let raw: serde_json::Value = serde_json::from_str(&encoded).unwrap();
        assert_eq!(raw[0]["role"], "system");
        assert_eq!(raw[3]["result"]["metadata"]["kind"], "shell");
        assert_eq!(raw[3]["result"]["metadata"]["exit_code"], 0);

        let legacy = json!({
            "output": "old output",
            "is_error": false,
            "metadata": {
                "kind": "bash",
                "exit_code": 0,
                "truncated_stdout_bytes": 0,
                "truncated_stderr_bytes": 0
            }
        });
        let legacy_decoded: ToolResult = serde_json::from_value(legacy).unwrap();
        assert_eq!(
            legacy_decoded.metadata,
            ToolMetadata::Shell {
                exit_code: 0,
                env_warning: None,
                truncated_stdout_bytes: 0,
                truncated_stderr_bytes: 0,
                submitted: false,
            }
        );
    }

    #[test]
    fn tool_result_format_for_llm() {
        let ok = ToolResult::shell("hello\n", 0, None, 0, 0);
        assert_eq!(
            ok.format_for_llm(),
            "<returncode>0</returncode>\n<output>\nhello\n\n</output>\n"
        );

        let warn = ToolResult::shell("ok", 1, Some("fallback active".to_string()), 0, 0);
        let formatted = warn.format_for_llm();
        assert!(formatted.contains("<returncode>1</returncode>"));
        assert!(formatted.contains("[Environment Warning]\nfallback active"));

        let submitted = ToolResult::shell_submitted("{\"ok\":true}\n", 0, None, 0, 0);
        assert!(!submitted.is_error);
        assert!(submitted
            .format_for_llm()
            .contains("<returncode>0</returncode>"));
        assert!(matches!(
            submitted.metadata,
            ToolMetadata::Shell {
                submitted: true,
                ..
            }
        ));
        assert!(warn.is_error);
    }

    #[test]
    fn cost_rates_and_metrics_compute_correctly() {
        let rates = CostRates {
            input_per_million: 2.0,
            cached_input_per_million: Some(0.5),
            output_per_million: 10.0,
        };
        let usage = TokenUsage {
            prompt_tokens: 1_000_000,
            cached_tokens: 400_000,
            completion_tokens: 100_000,
        };
        // 600k uncached * 2 + 400k cached * 0.5 + 100k out * 10 = 1.2 + 0.2 + 1.0 = 2.4
        assert!((rates.compute(usage) - 2.4).abs() < 1e-9);
        assert!(!rates.is_zero());
        assert!(CostRates::default().is_zero());

        let mut metrics = SessionMetrics::default();
        let cost = metrics.record_call(usage, &rates);
        assert!((cost - 2.4).abs() < 1e-9);
        assert_eq!(metrics.n_calls, 1);
        assert_eq!(metrics.prompt_tokens, 1_000_000);
        assert_eq!(metrics.cached_tokens, 400_000);
        assert_eq!(metrics.completion_tokens, 100_000);
        assert!((metrics.cost_usd - 2.4).abs() < 1e-9);

        assert!(default_cost_rates("gpt-4o").is_some());
        assert!(default_cost_rates("claude-sonnet-4-20250514").is_some());
        assert!(default_cost_rates("unknown-local-model").is_none());
    }

    #[test]
    fn session_status_display_and_from_str() {
        for status in [
            SessionStatus::Running,
            SessionStatus::Submitted,
            SessionStatus::LimitsExceeded,
            SessionStatus::Cancelled,
            SessionStatus::Error,
        ] {
            let s = status.to_string();
            assert_eq!(s.parse::<SessionStatus>().unwrap(), status);
            assert_eq!(status.is_terminal(), status != SessionStatus::Running);
        }
        assert_eq!(
            "LimitsExceeded".parse::<SessionStatus>().unwrap(),
            SessionStatus::LimitsExceeded
        );
        assert_eq!(
            "UserExited".parse::<SessionStatus>().unwrap(),
            SessionStatus::Cancelled
        );
        assert!("bogus".parse::<SessionStatus>().is_err());
    }

    #[tokio::test]
    async fn memory_session_store_crud() {
        let store = MemorySessionStore::new();
        let rec1 = SessionRecord {
            id: "s-1".to_string(),
            task: "first".to_string(),
            project_root: "/repo-a".to_string(),
            status: SessionStatus::Running,
            summary: String::new(),
            metrics: SessionMetrics {
                provider: "openai".to_string(),
                model_name: "gpt-4o".to_string(),
                ..Default::default()
            },
            env: EnvSnapshot::default(),
            messages: vec![Message::system("sys", 1.0)],
            created_at: 10.0,
            updated_at: 10.0,
        };
        store.create_session(&rec1).await.unwrap();
        assert!(store.create_session(&rec1).await.is_err());

        let metrics = SessionMetrics {
            provider: "openai".to_string(),
            model_name: "gpt-4o".to_string(),
            n_calls: 1,
            prompt_tokens: 50,
            cached_tokens: 0,
            completion_tokens: 10,
            cost_usd: 0.01,
        };
        store
            .append_message("s-1", 1, &Message::user("hi", 11.0), Some(&metrics))
            .await
            .unwrap();
        let loaded = store.load_session("s-1").await.unwrap();
        assert_eq!(loaded.messages.len(), 2);
        assert_eq!(loaded.metrics.n_calls, 1);

        let rec2 = SessionRecord {
            id: "s-2".to_string(),
            project_root: "/repo-b".to_string(),
            updated_at: loaded.updated_at + 10.0,
            ..rec1.clone()
        };
        store.create_session(&rec2).await.unwrap();
        assert_eq!(
            store.latest_session_id(Some("/repo-a")).await.unwrap(),
            Some("s-1".to_string())
        );
        assert_eq!(
            store.latest_session_id(None).await.unwrap(),
            Some("s-2".to_string())
        );

        let list = store.list_sessions(None, 10).await.unwrap();
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].id, "s-2");
        assert_eq!(list[1].message_count, 2);

        store
            .finish_session("s-1", SessionStatus::Submitted, "done", &metrics)
            .await
            .unwrap();
        let done = store.load_session("s-1").await.unwrap();
        assert_eq!(done.status, SessionStatus::Submitted);
        assert_eq!(done.summary, "done");

        assert!(store.delete_session("s-1").await.unwrap());
        assert!(!store.delete_session("s-1").await.unwrap());
        assert!(store.load_session("s-1").await.is_err());
    }
}
