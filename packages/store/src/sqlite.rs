use std::path::Path;

use anyhow::{anyhow, Context, Result};
use async_trait::async_trait;
use rusqlite::{params, Connection, OptionalExtension};
use tokio::sync::{mpsc, oneshot};

use mini_nix_agent_core::{
    now_timestamp, EnvSnapshot, Message, SessionMetrics, SessionRecord, SessionStatus,
    SessionStore, SessionSummary,
};

enum StoreRequest {
    CreateSession {
        session: SessionRecord,
        reply: oneshot::Sender<Result<()>>,
    },
    AppendMessage {
        session_id: String,
        seq: usize,
        message: Message,
        metrics: Option<SessionMetrics>,
        reply: oneshot::Sender<Result<()>>,
    },
    UpdateMetrics {
        session_id: String,
        metrics: SessionMetrics,
        reply: oneshot::Sender<Result<()>>,
    },
    FinishSession {
        session_id: String,
        status: SessionStatus,
        summary: String,
        metrics: SessionMetrics,
        reply: oneshot::Sender<Result<()>>,
    },
    LoadSession {
        session_id: String,
        reply: oneshot::Sender<Result<SessionRecord>>,
    },
    LatestSessionId {
        project_root: Option<String>,
        reply: oneshot::Sender<Result<Option<String>>>,
    },
    ListSessions {
        project_root: Option<String>,
        limit: usize,
        reply: oneshot::Sender<Result<Vec<SessionSummary>>>,
    },
    DeleteSession {
        session_id: String,
        reply: oneshot::Sender<Result<bool>>,
    },
}

#[derive(Clone)]
pub struct SqliteStore {
    tx: mpsc::UnboundedSender<StoreRequest>,
}

impl SqliteStore {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("failed to create store db dir: {}", parent.display()))?;
        }
        let conn = Connection::open(path)
            .with_context(|| format!("failed to open sqlite db: {}", path.display()))?;
        init_schema(&conn)?;

        let (tx, rx) = mpsc::unbounded_channel();
        std::thread::Builder::new()
            .name("mna-sqlite-store".to_string())
            .spawn(move || run_actor(&conn, rx))
            .context("failed to spawn sqlite store thread")?;

        Ok(Self { tx })
    }

    async fn call<T>(
        &self,
        build: impl FnOnce(oneshot::Sender<Result<T>>) -> StoreRequest,
    ) -> Result<T> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.tx
            .send(build(reply_tx))
            .map_err(|_| anyhow!("sqlite store actor stopped"))?;
        reply_rx
            .await
            .map_err(|_| anyhow!("sqlite store actor dropped reply"))?
    }
}

#[async_trait]
impl SessionStore for SqliteStore {
    async fn create_session(&self, session: &SessionRecord) -> Result<()> {
        let session = session.clone();
        self.call(|reply| StoreRequest::CreateSession { session, reply })
            .await
    }

    async fn append_message(
        &self,
        session_id: &str,
        seq: usize,
        message: &Message,
        metrics: Option<&SessionMetrics>,
    ) -> Result<()> {
        let session_id = session_id.to_string();
        let message = message.clone();
        let metrics = metrics.cloned();
        self.call(|reply| StoreRequest::AppendMessage {
            session_id,
            seq,
            message,
            metrics,
            reply,
        })
        .await
    }

    async fn update_metrics(&self, session_id: &str, metrics: &SessionMetrics) -> Result<()> {
        let session_id = session_id.to_string();
        let metrics = metrics.clone();
        self.call(|reply| StoreRequest::UpdateMetrics {
            session_id,
            metrics,
            reply,
        })
        .await
    }

    async fn finish_session(
        &self,
        session_id: &str,
        status: SessionStatus,
        summary: &str,
        metrics: &SessionMetrics,
    ) -> Result<()> {
        let session_id = session_id.to_string();
        let summary = summary.to_string();
        let metrics = metrics.clone();
        self.call(|reply| StoreRequest::FinishSession {
            session_id,
            status,
            summary,
            metrics,
            reply,
        })
        .await
    }

    async fn load_session(&self, session_id: &str) -> Result<SessionRecord> {
        let session_id = session_id.to_string();
        self.call(|reply| StoreRequest::LoadSession { session_id, reply })
            .await
    }

    async fn latest_session_id(&self, project_root: Option<&str>) -> Result<Option<String>> {
        let project_root = project_root.map(ToString::to_string);
        self.call(|reply| StoreRequest::LatestSessionId {
            project_root,
            reply,
        })
        .await
    }

    async fn list_sessions(
        &self,
        project_root: Option<&str>,
        limit: usize,
    ) -> Result<Vec<SessionSummary>> {
        let project_root = project_root.map(ToString::to_string);
        self.call(|reply| StoreRequest::ListSessions {
            project_root,
            limit,
            reply,
        })
        .await
    }

    async fn delete_session(&self, session_id: &str) -> Result<bool> {
        let session_id = session_id.to_string();
        self.call(|reply| StoreRequest::DeleteSession { session_id, reply })
            .await
    }
}

fn init_schema(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        r"
        PRAGMA journal_mode = WAL;
        PRAGMA synchronous = NORMAL;
        PRAGMA foreign_keys = ON;
        PRAGMA busy_timeout = 5000;
        PRAGMA user_version = 2;

        CREATE TABLE IF NOT EXISTS sessions (
            id TEXT PRIMARY KEY,
            task TEXT NOT NULL,
            project_root TEXT NOT NULL DEFAULT '',
            status TEXT NOT NULL DEFAULT 'running',
            summary TEXT NOT NULL DEFAULT '',
            provider TEXT NOT NULL DEFAULT '',
            model_name TEXT NOT NULL DEFAULT '',
            n_calls INTEGER NOT NULL DEFAULT 0,
            prompt_tokens INTEGER NOT NULL DEFAULT 0,
            cached_tokens INTEGER NOT NULL DEFAULT 0,
            completion_tokens INTEGER NOT NULL DEFAULT 0,
            cost_usd REAL NOT NULL DEFAULT 0.0,
            env_snapshot_json TEXT NOT NULL DEFAULT '{}',
            created_at REAL NOT NULL,
            updated_at REAL NOT NULL
        );

        CREATE TABLE IF NOT EXISTS messages (
            session_id TEXT NOT NULL,
            seq INTEGER NOT NULL,
            role TEXT NOT NULL,
            timestamp REAL NOT NULL,
            payload_json TEXT NOT NULL,
            PRIMARY KEY (session_id, seq),
            FOREIGN KEY (session_id) REFERENCES sessions(id) ON DELETE CASCADE
        );

        CREATE INDEX IF NOT EXISTS idx_sessions_project_updated
            ON sessions(project_root, updated_at DESC);
        CREATE INDEX IF NOT EXISTS idx_sessions_updated
            ON sessions(updated_at DESC);
        ",
    )
    .context("failed to initialize sqlite store schema")
}

fn run_actor(conn: &Connection, mut rx: mpsc::UnboundedReceiver<StoreRequest>) {
    while let Some(req) = rx.blocking_recv() {
        match req {
            StoreRequest::CreateSession { session, reply } => {
                let _ = reply.send(create_session_sync(conn, &session));
            }
            StoreRequest::AppendMessage {
                session_id,
                seq,
                message,
                metrics,
                reply,
            } => {
                let _ = reply.send(append_message_sync(
                    conn,
                    &session_id,
                    seq,
                    &message,
                    metrics.as_ref(),
                ));
            }
            StoreRequest::UpdateMetrics {
                session_id,
                metrics,
                reply,
            } => {
                let _ = reply.send(update_metrics_sync(conn, &session_id, &metrics));
            }
            StoreRequest::FinishSession {
                session_id,
                status,
                summary,
                metrics,
                reply,
            } => {
                let _ = reply.send(finish_session_sync(
                    conn,
                    &session_id,
                    status,
                    &summary,
                    &metrics,
                ));
            }
            StoreRequest::LoadSession { session_id, reply } => {
                let _ = reply.send(load_session_sync(conn, &session_id));
            }
            StoreRequest::LatestSessionId {
                project_root,
                reply,
            } => {
                let _ = reply.send(latest_session_id_sync(conn, project_root.as_deref()));
            }
            StoreRequest::ListSessions {
                project_root,
                limit,
                reply,
            } => {
                let _ = reply.send(list_sessions_sync(conn, project_root.as_deref(), limit));
            }
            StoreRequest::DeleteSession { session_id, reply } => {
                let _ = reply.send(delete_session_sync(conn, &session_id));
            }
        }
    }
}

fn to_i64(value: usize, label: &str) -> Result<i64> {
    i64::try_from(value).with_context(|| format!("{label} exceeds i64"))
}

fn u64_to_i64(value: u64) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

fn i64_to_u64(value: i64) -> u64 {
    u64::try_from(value.max(0)).unwrap_or(0)
}

fn i64_to_usize(value: i64) -> usize {
    usize::try_from(value.max(0)).unwrap_or(0)
}

fn create_session_sync(conn: &Connection, session: &SessionRecord) -> Result<()> {
    let env_json =
        serde_json::to_string(&session.env).context("failed to serialize EnvSnapshot")?;
    let tx = conn
        .unchecked_transaction()
        .context("failed to start sqlite transaction")?;
    tx.execute(
        r"
        INSERT INTO sessions (
            id, task, project_root, status, summary,
            provider, model_name, n_calls,
            prompt_tokens, cached_tokens, completion_tokens, cost_usd,
            env_snapshot_json, created_at, updated_at
        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)
        ",
        params![
            session.id,
            session.task,
            session.project_root,
            session.status.as_str(),
            session.summary,
            session.metrics.provider,
            session.metrics.model_name,
            to_i64(session.metrics.n_calls, "n_calls")?,
            u64_to_i64(session.metrics.prompt_tokens),
            u64_to_i64(session.metrics.cached_tokens),
            u64_to_i64(session.metrics.completion_tokens),
            session.metrics.cost_usd,
            env_json,
            session.created_at,
            session.updated_at,
        ],
    )
    .with_context(|| format!("failed to create session '{}'", session.id))?;

    for (seq, msg) in session.messages.iter().enumerate() {
        let payload_json =
            serde_json::to_string(msg).context("failed to serialize initial message")?;
        tx.execute(
            r"
            INSERT INTO messages (session_id, seq, role, timestamp, payload_json)
            VALUES (?1, ?2, ?3, ?4, ?5)
            ",
            params![
                session.id,
                to_i64(seq, "message sequence")?,
                msg.role_str(),
                msg.timestamp(),
                payload_json,
            ],
        )
        .with_context(|| {
            format!(
                "failed to insert initial message {seq} for '{}'",
                session.id
            )
        })?;
    }

    tx.commit().context("failed to commit create_session tx")
}

fn append_message_sync(
    conn: &Connection,
    session_id: &str,
    seq: usize,
    message: &Message,
    metrics: Option<&SessionMetrics>,
) -> Result<()> {
    let now = now_timestamp();
    let payload_json = serde_json::to_string(message).context("failed to serialize message")?;
    let tx = conn
        .unchecked_transaction()
        .context("failed to start sqlite transaction")?;

    tx.execute(
        r"
        INSERT OR REPLACE INTO messages (session_id, seq, role, timestamp, payload_json)
        VALUES (?1, ?2, ?3, ?4, ?5)
        ",
        params![
            session_id,
            to_i64(seq, "message sequence")?,
            message.role_str(),
            message.timestamp(),
            payload_json,
        ],
    )
    .with_context(|| format!("failed to append message {seq} to '{session_id}'"))?;

    if let Some(m) = metrics {
        tx.execute(
            r"
            UPDATE sessions
            SET provider = ?2, model_name = ?3, n_calls = ?4,
                prompt_tokens = ?5, cached_tokens = ?6, completion_tokens = ?7,
                cost_usd = ?8, updated_at = ?9
            WHERE id = ?1
            ",
            params![
                session_id,
                m.provider,
                m.model_name,
                to_i64(m.n_calls, "n_calls")?,
                u64_to_i64(m.prompt_tokens),
                u64_to_i64(m.cached_tokens),
                u64_to_i64(m.completion_tokens),
                m.cost_usd,
                now,
            ],
        )
        .with_context(|| format!("failed to update metrics for '{session_id}'"))?;
    } else {
        tx.execute(
            "UPDATE sessions SET updated_at = ?2 WHERE id = ?1",
            params![session_id, now],
        )
        .with_context(|| format!("failed to update timestamp for '{session_id}'"))?;
    }

    tx.commit().context("failed to commit append_message tx")
}

fn update_metrics_sync(
    conn: &Connection,
    session_id: &str,
    metrics: &SessionMetrics,
) -> Result<()> {
    let now = now_timestamp();
    let changed = conn
        .execute(
            r"
            UPDATE sessions
            SET provider = ?2, model_name = ?3, n_calls = ?4,
                prompt_tokens = ?5, cached_tokens = ?6, completion_tokens = ?7,
                cost_usd = ?8, updated_at = ?9
            WHERE id = ?1
            ",
            params![
                session_id,
                metrics.provider,
                metrics.model_name,
                to_i64(metrics.n_calls, "n_calls")?,
                u64_to_i64(metrics.prompt_tokens),
                u64_to_i64(metrics.cached_tokens),
                u64_to_i64(metrics.completion_tokens),
                metrics.cost_usd,
                now,
            ],
        )
        .with_context(|| format!("failed to update metrics for '{session_id}'"))?;
    if changed == 0 {
        return Err(anyhow!("session not found: {session_id}"));
    }
    Ok(())
}

fn finish_session_sync(
    conn: &Connection,
    session_id: &str,
    status: SessionStatus,
    summary: &str,
    metrics: &SessionMetrics,
) -> Result<()> {
    let now = now_timestamp();
    let changed = conn
        .execute(
            r"
            UPDATE sessions
            SET status = ?2, summary = ?3,
                provider = ?4, model_name = ?5, n_calls = ?6,
                prompt_tokens = ?7, cached_tokens = ?8, completion_tokens = ?9,
                cost_usd = ?10, updated_at = ?11
            WHERE id = ?1
            ",
            params![
                session_id,
                status.as_str(),
                summary,
                metrics.provider,
                metrics.model_name,
                to_i64(metrics.n_calls, "n_calls")?,
                u64_to_i64(metrics.prompt_tokens),
                u64_to_i64(metrics.cached_tokens),
                u64_to_i64(metrics.completion_tokens),
                metrics.cost_usd,
                now,
            ],
        )
        .with_context(|| format!("failed to finish session '{session_id}'"))?;
    if changed == 0 {
        return Err(anyhow!("session not found: {session_id}"));
    }
    Ok(())
}

struct SessionRow {
    id: String,
    task: String,
    project_root: String,
    status: String,
    summary: String,
    provider: String,
    model_name: String,
    n_calls: i64,
    prompt_tokens: i64,
    cached_tokens: i64,
    completion_tokens: i64,
    cost_usd: f64,
    env_snapshot_json: String,
    created_at: f64,
    updated_at: f64,
}

fn load_session_sync(conn: &Connection, session_id: &str) -> Result<SessionRecord> {
    let row = conn
        .query_row(
            r"
            SELECT id, task, project_root, status, summary,
                   provider, model_name, n_calls,
                   prompt_tokens, cached_tokens, completion_tokens, cost_usd,
                   env_snapshot_json, created_at, updated_at
            FROM sessions WHERE id = ?1
            ",
            params![session_id],
            |r| {
                Ok(SessionRow {
                    id: r.get(0)?,
                    task: r.get(1)?,
                    project_root: r.get(2)?,
                    status: r.get(3)?,
                    summary: r.get(4)?,
                    provider: r.get(5)?,
                    model_name: r.get(6)?,
                    n_calls: r.get(7)?,
                    prompt_tokens: r.get(8)?,
                    cached_tokens: r.get(9)?,
                    completion_tokens: r.get(10)?,
                    cost_usd: r.get(11)?,
                    env_snapshot_json: r.get(12)?,
                    created_at: r.get(13)?,
                    updated_at: r.get(14)?,
                })
            },
        )
        .optional()
        .with_context(|| format!("failed to query session '{session_id}'"))?
        .ok_or_else(|| anyhow!("session not found: {session_id}"))?;

    let status: SessionStatus = row.status.parse()?;
    let env: EnvSnapshot = serde_json::from_str(&row.env_snapshot_json).unwrap_or_default();

    let mut stmt = conn
        .prepare("SELECT payload_json FROM messages WHERE session_id = ?1 ORDER BY seq ASC")
        .context("failed to prepare messages query")?;
    let payloads = stmt
        .query_map(params![session_id], |r| r.get::<_, String>(0))
        .context("failed to query session messages")?
        .collect::<std::result::Result<Vec<_>, _>>()
        .context("failed to read session message rows")?;
    let messages = payloads
        .into_iter()
        .map(|s| serde_json::from_str::<Message>(&s).context("failed to decode message payload"))
        .collect::<Result<Vec<_>>>()?;

    Ok(SessionRecord {
        id: row.id,
        task: row.task,
        project_root: row.project_root,
        status,
        summary: row.summary,
        metrics: SessionMetrics {
            provider: row.provider,
            model_name: row.model_name,
            n_calls: i64_to_usize(row.n_calls),
            prompt_tokens: i64_to_u64(row.prompt_tokens),
            cached_tokens: i64_to_u64(row.cached_tokens),
            completion_tokens: i64_to_u64(row.completion_tokens),
            cost_usd: row.cost_usd,
        },
        env,
        messages,
        created_at: row.created_at,
        updated_at: row.updated_at,
    })
}

fn latest_session_id_sync(conn: &Connection, project_root: Option<&str>) -> Result<Option<String>> {
    let id = match project_root {
        Some(root) => conn
            .query_row(
                "SELECT id FROM sessions WHERE project_root = ?1 ORDER BY updated_at DESC LIMIT 1",
                params![root],
                |r| r.get(0),
            )
            .optional()?,
        None => conn
            .query_row(
                "SELECT id FROM sessions ORDER BY updated_at DESC LIMIT 1",
                [],
                |r| r.get(0),
            )
            .optional()?,
    };
    Ok(id)
}

fn list_sessions_sync(
    conn: &Connection,
    project_root: Option<&str>,
    limit: usize,
) -> Result<Vec<SessionSummary>> {
    let limit = i64::try_from(limit.max(1)).unwrap_or(i64::MAX);
    let map_row = |r: &rusqlite::Row<'_>| -> rusqlite::Result<SessionSummary> {
        let status_raw: String = r.get(3)?;
        let status = status_raw.parse().unwrap_or(SessionStatus::Error);
        Ok(SessionSummary {
            id: r.get(0)?,
            task: r.get(1)?,
            project_root: r.get(2)?,
            status,
            model_name: r.get(4)?,
            n_calls: i64_to_usize(r.get(5)?),
            cost_usd: r.get(6)?,
            message_count: i64_to_usize(r.get(7)?),
            created_at: r.get(8)?,
            updated_at: r.get(9)?,
        })
    };

    let items = if let Some(root) = project_root {
        let mut stmt = conn.prepare(
            r"
            SELECT s.id, s.task, s.project_root, s.status, s.model_name,
                   s.n_calls, s.cost_usd,
                   (SELECT COUNT(*) FROM messages m WHERE m.session_id = s.id),
                   s.created_at, s.updated_at
            FROM sessions s
            WHERE s.project_root = ?1
            ORDER BY s.updated_at DESC
            LIMIT ?2
            ",
        )?;
        let rows = stmt.query_map(params![root, limit], map_row)?;
        rows.collect::<std::result::Result<Vec<_>, _>>()?
    } else {
        let mut stmt = conn.prepare(
            r"
            SELECT s.id, s.task, s.project_root, s.status, s.model_name,
                   s.n_calls, s.cost_usd,
                   (SELECT COUNT(*) FROM messages m WHERE m.session_id = s.id),
                   s.created_at, s.updated_at
            FROM sessions s
            ORDER BY s.updated_at DESC
            LIMIT ?1
            ",
        )?;
        let rows = stmt.query_map(params![limit], map_row)?;
        rows.collect::<std::result::Result<Vec<_>, _>>()?
    };
    Ok(items)
}

fn delete_session_sync(conn: &Connection, session_id: &str) -> Result<bool> {
    let deleted = conn
        .execute("DELETE FROM sessions WHERE id = ?1", params![session_id])
        .with_context(|| format!("failed to delete session '{session_id}'"))?;
    Ok(deleted > 0)
}
