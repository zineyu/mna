use std::sync::Arc;

use anyhow::Result;
use async_trait::async_trait;

use crate::ExitStatus;
use mini_nix_agent_env::{ExecOutput, OutputStream};
use mini_nix_agent_model::{Message, ModelStats};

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
    MessageRecorded {
        seq: usize,
        message: &'a Message,
    },
    ModelStatsUpdated(&'a ModelStats),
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

pub struct CompositeEventSink {
    sinks: Vec<Arc<dyn EventSink>>,
}

impl CompositeEventSink {
    pub fn new(sinks: Vec<Arc<dyn EventSink>>) -> Self {
        Self { sinks }
    }
}

impl EventSink for CompositeEventSink {
    fn on_event(&self, event: AgentEvent<'_>) {
        for sink in &self.sinks {
            match &event {
                AgentEvent::AssistantResponse(s) => sink.on_event(AgentEvent::AssistantResponse(s)),
                AgentEvent::MessageRecorded { seq, message } => {
                    sink.on_event(AgentEvent::MessageRecorded { seq: *seq, message });
                }
                AgentEvent::ModelStatsUpdated(stats) => {
                    sink.on_event(AgentEvent::ModelStatsUpdated(stats));
                }
                AgentEvent::CommandStart(cmd) => sink.on_event(AgentEvent::CommandStart(cmd)),
                AgentEvent::OutputChunk { stream, chunk } => {
                    sink.on_event(AgentEvent::OutputChunk {
                        stream: *stream,
                        chunk,
                    });
                }
                AgentEvent::CommandFinished(out) => sink.on_event(AgentEvent::CommandFinished(out)),
                AgentEvent::EnvBuildFailed(err) => sink.on_event(AgentEvent::EnvBuildFailed(err)),
                AgentEvent::SideCommandFinished(out) => {
                    sink.on_event(AgentEvent::SideCommandFinished(out));
                }
                AgentEvent::SideCommandError(err) => {
                    sink.on_event(AgentEvent::SideCommandError(err));
                }
                AgentEvent::Finished {
                    exit_status,
                    result,
                } => sink.on_event(AgentEvent::Finished {
                    exit_status: *exit_status,
                    result,
                }),
            }
        }
    }
}
