use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{anyhow, Result};
use mini_nix_agent_core::{
    generate_session_id, now_timestamp, CancellationToken, Message, RuntimeEvent, SessionMetrics,
    SessionRecord, SessionStatus, SessionStore, ToolResult,
};
use tokio::sync::mpsc::UnboundedSender;

use crate::engine::{AgentEngine, TurnOutcome};
use crate::prompts;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResumeTarget {
    SessionId(String),
    Latest,
    JsonFile(PathBuf),
}

impl ResumeTarget {
    pub fn parse(raw: &str) -> Self {
        let path = Path::new(raw);
        if path.is_file() {
            Self::JsonFile(path.to_path_buf())
        } else if raw == "latest" {
            Self::Latest
        } else {
            Self::SessionId(raw.to_string())
        }
    }
}

pub struct SessionController {
    engine: AgentEngine,
    store: Arc<dyn SessionStore>,
    record: Option<SessionRecord>,
}

impl SessionController {
    pub fn new(engine: AgentEngine, store: Arc<dyn SessionStore>) -> Self {
        Self {
            engine,
            store,
            record: None,
        }
    }

    pub fn session(&self) -> Option<&SessionRecord> {
        self.record.as_ref()
    }

    pub fn engine(&self) -> &AgentEngine {
        &self.engine
    }

    pub fn store(&self) -> &Arc<dyn SessionStore> {
        &self.store
    }

    pub async fn start_new(&mut self, task: &str) -> Result<&SessionRecord> {
        let env = self.engine.env().env_snapshot();
        let desc = self.engine.model().descriptor();
        let now = now_timestamp();
        let id = generate_session_id();
        let sys_msg = Message::system(prompts::render_system_prompt(&env), now);
        let user_msg = Message::user(task, now);
        let record = SessionRecord {
            id,
            task: task.to_string(),
            project_root: env.project_root.clone(),
            status: SessionStatus::Running,
            summary: String::new(),
            metrics: SessionMetrics {
                provider: desc.provider.clone(),
                model_name: desc.model_name.clone(),
                ..Default::default()
            },
            env,
            messages: vec![sys_msg, user_msg],
            created_at: now,
            updated_at: now,
        };
        self.store.create_session(&record).await?;
        Ok(self.record.insert(record))
    }

    pub async fn load_resumed<F>(
        &mut self,
        target: &ResumeTarget,
        import_json: F,
    ) -> Result<&SessionRecord>
    where
        F: FnOnce(&Path) -> Result<SessionRecord>,
    {
        let record = match target {
            ResumeTarget::JsonFile(path) => {
                let mut imported = import_json(path)?;
                if imported.id.is_empty() || self.store.load_session(&imported.id).await.is_ok() {
                    imported.id = generate_session_id();
                }
                imported.status = SessionStatus::Running;
                imported.updated_at = now_timestamp();
                self.store.create_session(&imported).await?;
                imported
            }
            ResumeTarget::Latest => {
                let project_root = self.engine.env().env_snapshot().project_root;
                let id = match self.store.latest_session_id(Some(&project_root)).await? {
                    Some(id) => id,
                    None => self
                        .store
                        .latest_session_id(None)
                        .await?
                        .ok_or_else(|| anyhow!("no sessions found in store"))?,
                };
                self.store.load_session(&id).await?
            }
            ResumeTarget::SessionId(id) => self.store.load_session(id).await?,
        };
        Ok(self.record.insert(record))
    }

    async fn repair_dangling_turn(&mut self, has_follow_up: bool) -> Result<()> {
        let Some(record) = self.record.as_mut() else {
            return Ok(());
        };
        let Some(last) = record.messages.last().cloned() else {
            return Ok(());
        };
        if let Message::Assistant { tool_calls, .. } = last {
            if !tool_calls.is_empty() {
                for tc in tool_calls {
                    let msg = Message::tool(
                        tc.id,
                        tc.name,
                        ToolResult::error(
                            "Previous session was interrupted before this tool call finished. Please check current state and retry if needed.",
                        ),
                        now_timestamp(),
                    );
                    let seq = record.messages.len();
                    record.messages.push(msg);
                    record.updated_at = now_timestamp();
                    self.store
                        .append_message(&record.id, seq, &record.messages[seq], None)
                        .await?;
                }
            } else if !has_follow_up {
                let msg = Message::user(
                    "Previous session was interrupted before your action executed. Please continue the task.",
                    now_timestamp(),
                );
                let seq = record.messages.len();
                record.messages.push(msg);
                record.updated_at = now_timestamp();
                self.store
                    .append_message(&record.id, seq, &record.messages[seq], None)
                    .await?;
            }
        }
        Ok(())
    }

    pub async fn run_turn(
        &mut self,
        prompt: Option<&str>,
        events: Option<UnboundedSender<RuntimeEvent>>,
        cancel: CancellationToken,
    ) -> Result<TurnOutcome> {
        if self.record.is_none() {
            let task = prompt.unwrap_or("");
            self.start_new(task).await?;
        } else {
            self.repair_dangling_turn(prompt.is_some()).await?;
            if let Some(text) = prompt {
                let Some(record) = self.record.as_mut() else {
                    return Err(anyhow!("session record missing"));
                };
                let msg = Message::user(text, now_timestamp());
                let seq = record.messages.len();
                record.messages.push(msg);
                record.updated_at = now_timestamp();
                self.store
                    .append_message(&record.id, seq, &record.messages[seq], None)
                    .await?;
            }
        }

        if let Some(tx) = &events {
            let _ = tx.send(RuntimeEvent::TurnStarted);
        }

        let Some(record) = self.record.as_mut() else {
            return Err(anyhow!("session record missing"));
        };
        record.status = SessionStatus::Running;
        let run_res = self
            .engine
            .run_turn(record, Some(&self.store), events.as_ref(), cancel)
            .await;

        match run_res {
            Ok(outcome) => {
                record.status = outcome.status;
                record.summary.clone_from(&outcome.summary);
                record.updated_at = now_timestamp();
                let _ = self
                    .store
                    .finish_session(
                        &record.id,
                        outcome.status,
                        &outcome.summary,
                        &record.metrics,
                    )
                    .await;
                if let Some(tx) = &events {
                    let _ = tx.send(RuntimeEvent::TurnFinished {
                        status: outcome.status,
                        summary: outcome.summary.clone(),
                    });
                }
                Ok(outcome)
            }
            Err(err) => {
                let msg = format!("{err:#}");
                record.status = SessionStatus::Error;
                record.summary.clone_from(&msg);
                record.updated_at = now_timestamp();
                let _ = self
                    .store
                    .finish_session(&record.id, SessionStatus::Error, &msg, &record.metrics)
                    .await;
                if let Some(tx) = &events {
                    let _ = tx.send(RuntimeEvent::TurnFinished {
                        status: SessionStatus::Error,
                        summary: msg,
                    });
                }
                Err(err)
            }
        }
    }
}
