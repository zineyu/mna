pub mod json;
pub mod sqlite;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use mini_nix_agent_model::{Message, ModelStats};

pub use json::{load_trajectory_json, save_trajectory};
pub use sqlite::SqliteTrajectoryStore;

static SESSION_SEQ: AtomicU64 = AtomicU64::new(0);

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
