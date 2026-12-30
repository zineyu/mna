use anyhow::Result;
use owo_colors::OwoColorize;

use crate::cli::{SessionsArgs, SessionsSubcommand};
use crate::commands::resolve_db_path;
use crate::trajectory::SqliteTrajectoryStore;

pub fn execute(args: SessionsArgs) -> Result<i32> {
    match args.command {
        SessionsSubcommand::List {
            db,
            agent_dir,
            limit,
        } => {
            let db_path = resolve_db_path(db, agent_dir.as_deref());
            let store = SqliteTrajectoryStore::open(&db_path)?;
            let sessions = store.list_sessions(None, limit)?;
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
                    s.exit_status,
                    s.message_count,
                    s.n_calls,
                    s.cost,
                    preview
                );
            }
            Ok(0)
        }
        SessionsSubcommand::Show { id, db, agent_dir } => {
            let db_path = resolve_db_path(db, agent_dir.as_deref());
            let store = SqliteTrajectoryStore::open(&db_path)?;
            let loaded = store.load_session(&id)?;
            println!("{} {}", "Session:".bold(), id);
            println!("{} {}", "Task:".bold(), loaded.task);
            println!("{} {}", "Project:".bold(), loaded.project_root);
            println!("{} {}", "Status:".bold(), loaded.exit_status);
            println!(
                "{} calls={} prompt={} cached={} completion={} cost=${:.4}",
                "Stats:".bold(),
                loaded.model_stats.n_calls,
                loaded.model_stats.prompt_tokens,
                loaded.model_stats.cached_tokens,
                loaded.model_stats.completion_tokens,
                loaded.model_stats.cost
            );
            for (i, msg) in loaded.messages.iter().enumerate() {
                println!("--- [{i}] {} ---", msg.role.cyan().bold());
                if !msg.content.is_empty() {
                    println!("{}", msg.content);
                }
                if !msg.tool_calls.is_empty() {
                    println!("tool_calls: {}", serde_json::to_string(&msg.tool_calls)?);
                }
            }
            Ok(0)
        }
    }
}
