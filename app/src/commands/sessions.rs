use anyhow::Result;
use owo_colors::OwoColorize;

use crate::cli::{SessionsArgs, SessionsSubcommand};
use crate::commands::resolve_db_path;
use crate::core::{Message, SessionStore};
use crate::env::detect_project_root;
use crate::store::{export_session_json, SqliteStore};

#[allow(clippy::too_many_lines)]
pub async fn execute(args: SessionsArgs) -> Result<i32> {
    match args.command {
        SessionsSubcommand::List {
            db,
            agent_dir,
            all,
            limit,
        } => {
            let db_path = resolve_db_path(db, agent_dir.as_deref());
            let store = SqliteStore::open(&db_path)?;
            let project_filter = if all {
                None
            } else {
                let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
                Some(detect_project_root(&cwd).0.display().to_string())
            };
            let sessions = store
                .list_sessions(project_filter.as_deref(), limit)
                .await?;
            if sessions.is_empty() {
                println!("No sessions found in {}", db_path.display());
                return Ok(0);
            }
            for s in sessions {
                let preview: String = s
                    .task
                    .chars()
                    .take(60)
                    .map(|c| if c == '\n' { ' ' } else { c })
                    .collect();
                println!(
                    "{}  [{}]  msgs={} calls={} cost=${:.4}  {}",
                    s.id.bold(),
                    s.status,
                    s.message_count,
                    s.n_calls,
                    s.cost_usd,
                    preview
                );
            }
            Ok(0)
        }
        SessionsSubcommand::Show { id, db, agent_dir } => {
            let db_path = resolve_db_path(db, agent_dir.as_deref());
            let store = SqliteStore::open(&db_path)?;
            let record = store.load_session(&id).await?;
            println!("{} {}", "Session:".bold(), record.id);
            println!("{} {}", "Task:".bold(), record.task);
            println!("{} {}", "Project:".bold(), record.project_root);
            println!("{} {}", "Status:".bold(), record.status);
            println!(
                "{} calls={} prompt={} cached={} completion={} cost=${:.4}",
                "Stats:".bold(),
                record.metrics.n_calls,
                record.metrics.prompt_tokens,
                record.metrics.cached_tokens,
                record.metrics.completion_tokens,
                record.metrics.cost_usd
            );
            for (i, msg) in record.messages.iter().enumerate() {
                println!("--- [{i}] {} ---", msg.role_str().cyan().bold());
                match msg {
                    Message::System { content, .. } | Message::User { content, .. } => {
                        println!("{content}");
                    }
                    Message::Assistant {
                        content,
                        reasoning,
                        tool_calls,
                        ..
                    } => {
                        if let Some(rc) = reasoning {
                            println!("{} {rc}", "reasoning:".dimmed());
                        }
                        if !content.is_empty() {
                            println!("{content}");
                        }
                        if !tool_calls.is_empty() {
                            println!("tool_calls: {}", serde_json::to_string(tool_calls)?);
                        }
                    }
                    Message::Tool {
                        call_id,
                        tool_name,
                        result,
                        ..
                    } => {
                        println!(
                            "tool={tool_name} call_id={call_id} error={}",
                            result.is_error
                        );
                        if !result.output.is_empty() {
                            println!("{}", result.output);
                        }
                    }
                }
            }
            Ok(0)
        }
        SessionsSubcommand::Export {
            id,
            output,
            db,
            agent_dir,
        } => {
            let db_path = resolve_db_path(db, agent_dir.as_deref());
            let store = SqliteStore::open(&db_path)?;
            let record = store.load_session(&id).await?;
            let saved = export_session_json(&output, &record)?;
            println!("Exported session '{}' to {}", id, saved.display());
            Ok(0)
        }
        SessionsSubcommand::Delete { id, db, agent_dir } => {
            let db_path = resolve_db_path(db, agent_dir.as_deref());
            let store = SqliteStore::open(&db_path)?;
            if store.delete_session(&id).await? {
                println!("Deleted session '{id}'");
                Ok(0)
            } else {
                eprintln!("Session not found: {id}");
                Ok(1)
            }
        }
    }
}
