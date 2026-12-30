pub mod config;
pub mod context;
pub mod hooks;
pub mod prompts;
pub mod protocol;
pub mod runner;

pub use config::{ActionMode, AgentConfig, AgentRunResult, ExitStatus, StepError};
pub use context::build_model_context;
pub use hooks::{
    AgentEvent, CompositeEventSink, EventSink, HumanAction, HumanInput, NoopEventSink,
    NoopHumanInput,
};
pub use protocol::{
    builtin_tools, check_submission, now_timestamp, truncate_output, SUBMISSION_MARKER,
};
pub use runner::Agent;
