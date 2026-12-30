use anyhow::Result;
use async_trait::async_trait;

use crate::ExitStatus;
use mini_nix_agent_env::{ExecOutput, OutputStream};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PolicyDecision {
    Execute(String),
    RunSideCommand(String),
    Skip(String),
    Exit(String),
}

#[async_trait]
pub trait ActionPolicy: Send {
    /// Optionally provide the next action directly (e.g., human shell mode).
    /// Return `Ok(None)` to query the model as usual.
    async fn next_human_action(&mut self) -> Result<Option<PolicyDecision>> {
        Ok(None)
    }

    /// Review a model-proposed command before execution.
    async fn review_action(&mut self, action: &str) -> Result<PolicyDecision>;

    /// Optionally ask the user whether to accept submission or continue with follow-up text.
    /// Return `Ok(None)` to accept submission, or `Ok(Some(follow_up))` to keep going.
    async fn confirm_submission(&mut self, _summary: &str) -> Result<Option<String>> {
        Ok(None)
    }
}

#[derive(Debug, Default)]
pub struct YoloPolicy;

#[async_trait]
impl ActionPolicy for YoloPolicy {
    async fn review_action(&mut self, action: &str) -> Result<PolicyDecision> {
        Ok(PolicyDecision::Execute(action.to_string()))
    }
}

pub enum AgentEvent<'a> {
    AssistantResponse(&'a str),
    CommandStart(&'a str),
    OutputChunk {
        stream: OutputStream,
        chunk: &'a str,
    },
    CommandFinished(&'a ExecOutput),
    EnvBuildFailed(&'a str),
    SideCommandFinished(&'a ExecOutput),
    SideCommandError(&'a str),
    Finished {
        exit_status: ExitStatus,
        result: &'a str,
    },
}

pub trait EventSink: Send + Sync {
    fn on_event(&self, _event: AgentEvent<'_>) {}
}

#[derive(Debug, Default)]
pub struct NoopEventSink;

impl EventSink for NoopEventSink {}
