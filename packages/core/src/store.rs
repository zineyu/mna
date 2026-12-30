use std::collections::HashMap;

use anyhow::{anyhow, Result};
use async_trait::async_trait;
use tokio::sync::RwLock;

use crate::message::Message;
use crate::metrics::SessionMetrics;
use crate::now_timestamp;
use crate::session::{SessionRecord, SessionStatus, SessionSummary};

#[async_trait]
pub trait SessionStore: Send + Sync {
    async fn create_session(&self, session: &SessionRecord) -> Result<()>;

    async fn append_message(
        &self,
        session_id: &str,
        seq: usize,
        message: &Message,
        metrics: Option<&SessionMetrics>,
    ) -> Result<()>;

    async fn update_metrics(&self, session_id: &str, metrics: &SessionMetrics) -> Result<()>;

    async fn finish_session(
        &self,
        session_id: &str,
        status: SessionStatus,
        summary: &str,
        metrics: &SessionMetrics,
    ) -> Result<()>;

    async fn load_session(&self, session_id: &str) -> Result<SessionRecord>;

    async fn latest_session_id(&self, project_root: Option<&str>) -> Result<Option<String>>;

    async fn list_sessions(
        &self,
        project_root: Option<&str>,
        limit: usize,
    ) -> Result<Vec<SessionSummary>>;

    async fn delete_session(&self, session_id: &str) -> Result<bool>;
}

#[derive(Debug, Default)]
pub struct MemorySessionStore {
    sessions: RwLock<HashMap<String, SessionRecord>>,
}

impl MemorySessionStore {
    pub fn new() -> Self {
        Self::default()
    }
}

#[async_trait]
impl SessionStore for MemorySessionStore {
    async fn create_session(&self, session: &SessionRecord) -> Result<()> {
        let mut sessions = self.sessions.write().await;
        if sessions.contains_key(&session.id) {
            return Err(anyhow!("session already exists: {}", session.id));
        }
        sessions.insert(session.id.clone(), session.clone());
        Ok(())
    }

    async fn append_message(
        &self,
        session_id: &str,
        seq: usize,
        message: &Message,
        metrics: Option<&SessionMetrics>,
    ) -> Result<()> {
        let mut sessions = self.sessions.write().await;
        let record = sessions
            .get_mut(session_id)
            .ok_or_else(|| anyhow!("session not found: {session_id}"))?;
        match seq.cmp(&record.messages.len()) {
            std::cmp::Ordering::Less => record.messages[seq] = message.clone(),
            std::cmp::Ordering::Equal => record.messages.push(message.clone()),
            std::cmp::Ordering::Greater => {
                return Err(anyhow!(
                    "out-of-order message sequence {seq} for session '{session_id}' (len={})",
                    record.messages.len()
                ));
            }
        }
        if let Some(m) = metrics {
            record.metrics = m.clone();
        }
        record.updated_at = now_timestamp();
        Ok(())
    }

    async fn update_metrics(&self, session_id: &str, metrics: &SessionMetrics) -> Result<()> {
        let mut sessions = self.sessions.write().await;
        let record = sessions
            .get_mut(session_id)
            .ok_or_else(|| anyhow!("session not found: {session_id}"))?;
        record.metrics = metrics.clone();
        record.updated_at = now_timestamp();
        Ok(())
    }

    async fn finish_session(
        &self,
        session_id: &str,
        status: SessionStatus,
        summary: &str,
        metrics: &SessionMetrics,
    ) -> Result<()> {
        let mut sessions = self.sessions.write().await;
        let record = sessions
            .get_mut(session_id)
            .ok_or_else(|| anyhow!("session not found: {session_id}"))?;
        record.status = status;
        record.summary = summary.to_string();
        record.metrics = metrics.clone();
        record.updated_at = now_timestamp();
        Ok(())
    }

    async fn load_session(&self, session_id: &str) -> Result<SessionRecord> {
        let sessions = self.sessions.read().await;
        sessions
            .get(session_id)
            .cloned()
            .ok_or_else(|| anyhow!("session not found: {session_id}"))
    }

    async fn latest_session_id(&self, project_root: Option<&str>) -> Result<Option<String>> {
        let sessions = self.sessions.read().await;
        let latest = sessions
            .values()
            .filter(|s| project_root.is_none_or(|root| s.project_root == root))
            .max_by(|a, b| a.updated_at.total_cmp(&b.updated_at))
            .map(|s| s.id.clone());
        Ok(latest)
    }

    async fn list_sessions(
        &self,
        project_root: Option<&str>,
        limit: usize,
    ) -> Result<Vec<SessionSummary>> {
        let sessions = self.sessions.read().await;
        let mut items: Vec<&SessionRecord> = sessions
            .values()
            .filter(|s| project_root.is_none_or(|root| s.project_root == root))
            .collect();
        items.sort_by(|a, b| b.updated_at.total_cmp(&a.updated_at));
        items.truncate(limit.max(1));
        Ok(items
            .into_iter()
            .map(|s| SessionSummary {
                id: s.id.clone(),
                task: s.task.clone(),
                project_root: s.project_root.clone(),
                status: s.status,
                model_name: s.metrics.model_name.clone(),
                n_calls: s.metrics.n_calls,
                cost_usd: s.metrics.cost_usd,
                message_count: s.messages.len(),
                created_at: s.created_at,
                updated_at: s.updated_at,
            })
            .collect())
    }

    async fn delete_session(&self, session_id: &str) -> Result<bool> {
        let mut sessions = self.sessions.write().await;
        Ok(sessions.remove(session_id).is_some())
    }
}
