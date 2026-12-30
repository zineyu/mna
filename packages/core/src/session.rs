use std::fmt;
use std::str::FromStr;

use anyhow::anyhow;
use serde::{Deserialize, Serialize};

use crate::env::EnvSnapshot;
use crate::message::Message;
use crate::metrics::SessionMetrics;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionStatus {
    Running,
    Submitted,
    LimitsExceeded,
    Cancelled,
    Error,
}

impl SessionStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Submitted => "submitted",
            Self::LimitsExceeded => "limits_exceeded",
            Self::Cancelled => "cancelled",
            Self::Error => "error",
        }
    }

    pub fn is_terminal(self) -> bool {
        !matches!(self, Self::Running)
    }
}

impl fmt::Display for SessionStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for SessionStatus {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value.to_ascii_lowercase().as_str() {
            "running" => Ok(Self::Running),
            "submitted" => Ok(Self::Submitted),
            "limits_exceeded" | "limitsexceeded" => Ok(Self::LimitsExceeded),
            "cancelled" | "canceled" | "user_exited" | "userexited" => Ok(Self::Cancelled),
            "error" => Ok(Self::Error),
            other => Err(anyhow!("unsupported session status: {other}")),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionRecord {
    pub id: String,
    pub task: String,
    pub project_root: String,
    pub status: SessionStatus,
    pub summary: String,
    pub metrics: SessionMetrics,
    pub env: EnvSnapshot,
    pub messages: Vec<Message>,
    pub created_at: f64,
    pub updated_at: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionSummary {
    pub id: String,
    pub task: String,
    pub project_root: String,
    pub status: SessionStatus,
    pub model_name: String,
    pub n_calls: usize,
    pub cost_usd: f64,
    pub message_count: usize,
    pub created_at: f64,
    pub updated_at: f64,
}
