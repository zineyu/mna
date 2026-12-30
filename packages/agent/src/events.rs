use mini_nix_agent_env::{ExecOutput, OutputStream};
use mini_nix_agent_model::{Message, ModelStats};

use crate::ExitStatus;

pub enum AgentEvent {
    AssistantResponse(String),
    MessageRecorded {
        seq: usize,
        message: Message,
    },
    ModelStatsUpdated(ModelStats),
    CommandStart(String),
    OutputChunk {
        stream: OutputStream,
        chunk: String,
    },
    CommandFinished(ExecOutput),
    EnvBuildFailed(String),
    Finished {
        exit_status: ExitStatus,
        result: String,
    },
}
