use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, Context, Result};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use mini_nix_agent_model::{Message, ModelStats, ToolCall};

static SESSION_SEQ: AtomicU64 = AtomicU64::new(0);

fn now_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

pub fn generate_session_id() -> String {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let pid = std::process::id();
    let seq = SESSION_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("s-{millis}-{pid}-{seq}")
}

pub fn default_db_path(agent_dir: &Path) -> PathBuf {
    agent_dir.join("trajectories.db")
}

#[derive(Debug, Clone)]
pub struct LoadedTrajectory {
    pub session_id: Option<String>,
    pub task: String,
    pub project_root: String,
    pub messages: Vec<Message>,
    pub model_stats: ModelStats,
    pub environment: Value,
    pub exit_status: String,
    pub result: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionSummary {
    pub id: String,
    pub task: String,
    pub project_root: String,
    pub exit_status: String,
    pub model_name: String,
    pub n_calls: usize,
    pub cost: f64,
    pub message_count: usize,
    pub created_at: f64,
    pub updated_at: f64,
}

pub struct SqliteTrajectoryStore {
    conn: Connection,
}

impl SqliteTrajectoryStore {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent).with_context(|| {
                format!("failed to create trajectory db dir: {}", parent.display())
            })?;
        }
        let conn = Connection::open(path)
            .with_context(|| format!("failed to open sqlite db: {}", path.display()))?;
        conn.execute_batch(
            r#"
            PRAGMA journal_mode = WAL;
            PRAGMA synchronous = NORMAL;
            PRAGMA foreign_keys = ON;
            PRAGMA busy_timeout = 5000;

            CREATE TABLE IF NOT EXISTS sessions (
                id TEXT PRIMARY KEY,
                task TEXT NOT NULL,
                project_root TEXT NOT NULL DEFAULT '',
                exit_status TEXT NOT NULL DEFAULT 'Running',
                result TEXT NOT NULL DEFAULT '',
                model_stats_json TEXT NOT NULL DEFAULT '{}',
                environment_json TEXT NOT NULL DEFAULT '{}',
                created_at REAL NOT NULL,
                updated_at REAL NOT NULL
            );

            CREATE TABLE IF NOT EXISTS messages (
                session_id TEXT NOT NULL,
                seq INTEGER NOT NULL,
                role TEXT NOT NULL,
                content TEXT NOT NULL,
                timestamp REAL NOT NULL,
                tool_calls_json TEXT,
                tool_call_id TEXT,
                tool_name TEXT,
                extra_json TEXT,
                PRIMARY KEY (session_id, seq),
                FOREIGN KEY (session_id) REFERENCES sessions(id) ON DELETE CASCADE
            );

            CREATE INDEX IF NOT EXISTS idx_sessions_project_updated
                ON sessions(project_root, updated_at DESC);
            CREATE INDEX IF NOT EXISTS idx_sessions_updated
                ON sessions(updated_at DESC);
            "#,
        )
        .context("failed to initialize sqlite trajectory schema")?;

        Ok(Self { conn })
    }

    pub fn create_session<E: Serialize>(
        &self,
        session_id: &str,
        task: &str,
        project_root: &str,
        env_info: &E,
    ) -> Result<()> {
        let now = now_secs();
        let env_json = serde_json::to_string(env_info).context("failed to serialize env_info")?;
        let stats_json = serde_json::to_string(&ModelStats::default())
            .context("failed to serialize default model stats")?;
        self.conn
            .execute(
                r#"
                INSERT INTO sessions (
                    id, task, project_root, exit_status, result,
                    model_stats_json, environment_json, created_at, updated_at
                ) VALUES (?1, ?2, ?3, 'Running', '', ?4, ?5, ?6, ?6)
                "#,
                params![session_id, task, project_root, stats_json, env_json, now],
            )
            .with_context(|| format!("failed to create session '{session_id}'"))?;
        Ok(())
    }

    pub fn append_message(&self, session_id: &str, seq: usize, message: &Message) -> Result<()> {
        let now = now_secs();
        let tool_calls_json = if message.tool_calls.is_empty() {
            None
        } else {
            Some(
                serde_json::to_string(&message.tool_calls)
                    .context("failed to serialize tool_calls")?,
            )
        };
        let extra_json = if message.extra.is_empty() {
            None
        } else {
            Some(serde_json::to_string(&message.extra).context("failed to serialize extra")?)
        };

        self.conn
            .execute(
                r#"
                INSERT OR REPLACE INTO messages (
                    session_id, seq, role, content, timestamp,
                    tool_calls_json, tool_call_id, tool_name, extra_json
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
                "#,
                params![
                    session_id,
                    seq as i64,
                    message.role,
                    message.content,
                    message.timestamp,
                    tool_calls_json,
                    message.tool_call_id,
                    message.tool_name,
                    extra_json
                ],
            )
            .with_context(|| format!("failed to append message {seq} to '{session_id}'"))?;
        self.conn
            .execute(
                "UPDATE sessions SET updated_at = ?2 WHERE id = ?1",
                params![session_id, now],
            )
            .with_context(|| format!("failed to update timestamp for '{session_id}'"))?;
        Ok(())
    }

    pub fn update_stats(&self, session_id: &str, stats: &ModelStats) -> Result<()> {
        let now = now_secs();
        let stats_json = serde_json::to_string(stats).context("failed to serialize model stats")?;
        self.conn
            .execute(
                "UPDATE sessions SET model_stats_json = ?2, updated_at = ?3 WHERE id = ?1",
                params![session_id, stats_json, now],
            )
            .with_context(|| format!("failed to update stats for '{session_id}'"))?;
        Ok(())
    }

    pub fn finish_session(
        &self,
        session_id: &str,
        exit_status: &str,
        result: &str,
        stats: &ModelStats,
    ) -> Result<()> {
        let now = now_secs();
        let stats_json = serde_json::to_string(stats).context("failed to serialize model stats")?;
        self.conn
            .execute(
                r#"
                UPDATE sessions
                SET exit_status = ?2, result = ?3, model_stats_json = ?4, updated_at = ?5
                WHERE id = ?1
                "#,
                params![session_id, exit_status, result, stats_json, now],
            )
            .with_context(|| format!("failed to finish session '{session_id}'"))?;
        Ok(())
    }

    pub fn load_session(&self, session_id: &str) -> Result<LoadedTrajectory> {
        let row: Option<(String, String, String, String, String, String)> = self
            .conn
            .query_row(
                r#"
                SELECT task, project_root, exit_status, result, model_stats_json, environment_json
                FROM sessions WHERE id = ?1
                "#,
                params![session_id],
                |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                    ))
                },
            )
            .optional()
            .with_context(|| format!("failed to query session '{session_id}'"))?;

        let (task, project_root, exit_status, result, stats_json, env_json) =
            row.ok_or_else(|| anyhow!("session not found: {session_id}"))?;

        let model_stats: ModelStats = serde_json::from_str(&stats_json).unwrap_or_default();
        let environment: Value = serde_json::from_str(&env_json).unwrap_or(Value::Null);

        let mut stmt = self
            .conn
            .prepare(
                r#"
                SELECT role, content, timestamp, tool_calls_json, tool_call_id, tool_name, extra_json
                FROM messages
                WHERE session_id = ?1
                ORDER BY seq ASC
                "#,
            )
            .context("failed to prepare messages query")?;

        let messages = stmt
            .query_map(params![session_id], |r| {
                let role: String = r.get(0)?;
                let content: String = r.get(1)?;
                let timestamp: f64 = r.get(2)?;
                let tool_calls_json: Option<String> = r.get(3)?;
                let tool_call_id: Option<String> = r.get(4)?;
                let tool_name: Option<String> = r.get(5)?;
                let extra_json: Option<String> = r.get(6)?;
                let tool_calls: Vec<ToolCall> = tool_calls_json
                    .as_deref()
                    .and_then(|s| serde_json::from_str(s).ok())
                    .unwrap_or_default();
                let extra = extra_json
                    .as_deref()
                    .and_then(|s| serde_json::from_str(s).ok())
                    .unwrap_or_default();
                Ok(Message {
                    role,
                    content,
                    timestamp,
                    tool_calls,
                    tool_call_id,
                    tool_name,
                    extra,
                })
            })
            .context("failed to query session messages")?
            .collect::<std::result::Result<Vec<_>, _>>()
            .context("failed to decode session messages")?;

        Ok(LoadedTrajectory {
            session_id: Some(session_id.to_string()),
            task,
            project_root,
            messages,
            model_stats,
            environment,
            exit_status,
            result,
        })
    }

    pub fn latest_session_id(&self, project_root: Option<&str>) -> Result<Option<String>> {
        let id = match project_root {
            Some(root) => self
                .conn
                .query_row(
                    "SELECT id FROM sessions WHERE project_root = ?1 ORDER BY updated_at DESC LIMIT 1",
                    params![root],
                    |r| r.get(0),
                )
                .optional()?,
            None => self
                .conn
                .query_row(
                    "SELECT id FROM sessions ORDER BY updated_at DESC LIMIT 1",
                    [],
                    |r| r.get(0),
                )
                .optional()?,
        };
        Ok(id)
    }

    pub fn list_sessions(
        &self,
        project_root: Option<&str>,
        limit: usize,
    ) -> Result<Vec<SessionSummary>> {
        let limit = limit.max(1) as i64;
        let map_row = |r: &rusqlite::Row<'_>| -> rusqlite::Result<SessionSummary> {
            let stats_json: String = r.get(4)?;
            let stats: ModelStats = serde_json::from_str(&stats_json).unwrap_or_default();
            let message_count: i64 = r.get(5)?;
            Ok(SessionSummary {
                id: r.get(0)?,
                task: r.get(1)?,
                project_root: r.get(2)?,
                exit_status: r.get(3)?,
                model_name: stats.model_name,
                n_calls: stats.n_calls,
                cost: stats.cost,
                message_count: message_count.max(0) as usize,
                created_at: r.get(6)?,
                updated_at: r.get(7)?,
            })
        };

        let items = match project_root {
            Some(root) => {
                let mut stmt = self.conn.prepare(
                    r#"
                    SELECT s.id, s.task, s.project_root, s.exit_status, s.model_stats_json,
                           (SELECT COUNT(*) FROM messages m WHERE m.session_id = s.id),
                           s.created_at, s.updated_at
                    FROM sessions s
                    WHERE s.project_root = ?1
                    ORDER BY s.updated_at DESC
                    LIMIT ?2
                    "#,
                )?;
                let rows = stmt.query_map(params![root, limit], map_row)?;
                rows.collect::<std::result::Result<Vec<_>, _>>()?
            }
            None => {
                let mut stmt = self.conn.prepare(
                    r#"
                    SELECT s.id, s.task, s.project_root, s.exit_status, s.model_stats_json,
                           (SELECT COUNT(*) FROM messages m WHERE m.session_id = s.id),
                           s.created_at, s.updated_at
                    FROM sessions s
                    ORDER BY s.updated_at DESC
                    LIMIT ?1
                    "#,
                )?;
                let rows = stmt.query_map(params![limit], map_row)?;
                rows.collect::<std::result::Result<Vec<_>, _>>()?
            }
        };
        Ok(items)
    }
}
