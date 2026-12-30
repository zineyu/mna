pub mod store;

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::Serialize;
use serde_json::{json, Value};

use mini_nix_agent_model::{Message, ModelStats};

pub use store::{
    default_db_path, generate_session_id, LoadedTrajectory, SessionSummary, SqliteTrajectoryStore,
};

const VERSION: &str = env!("CARGO_PKG_VERSION");

pub fn save_trajectory<E: Serialize>(
    path: &Path,
    messages: &[Message],
    model_stats: &ModelStats,
    env_info: &E,
    exit_status: &str,
    result: &str,
) -> Result<PathBuf> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("failed to create directory: {}", parent.display()))?;
    }

    let payload = json!({
        "messages": messages,
        "info": {
            "version": VERSION,
            "exit_status": exit_status,
            "result": result,
            "model_stats": model_stats,
            "environment": env_info,
        }
    });

    let serialized = serde_json::to_string_pretty(&payload).context("failed to serialize JSON")?;
    std::fs::write(path, format!("{serialized}\n"))
        .with_context(|| format!("failed to write trajectory file: {}", path.display()))?;

    Ok(path.to_path_buf())
}

pub fn load_trajectory_json(path: &Path) -> Result<LoadedTrajectory> {
    let raw = std::fs::read_to_string(path)
        .with_context(|| format!("failed to read trajectory file: {}", path.display()))?;
    let payload: Value = serde_json::from_str(&raw)
        .with_context(|| format!("failed to parse trajectory JSON: {}", path.display()))?;

    let messages: Vec<Message> = payload
        .get("messages")
        .cloned()
        .map(serde_json::from_value)
        .transpose()
        .context("failed to parse trajectory messages")?
        .unwrap_or_default();

    let info = payload.get("info").cloned().unwrap_or(Value::Null);
    let model_stats: ModelStats = info
        .get("model_stats")
        .cloned()
        .map(serde_json::from_value)
        .transpose()
        .unwrap_or(None)
        .unwrap_or_default();
    let environment = info.get("environment").cloned().unwrap_or(Value::Null);
    let project_root = environment
        .get("project_root")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let exit_status = info
        .get("exit_status")
        .and_then(Value::as_str)
        .unwrap_or("Unknown")
        .to_string();
    let result = info
        .get("result")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let task = messages
        .iter()
        .find(|m| m.role == "user")
        .map(|m| m.content.clone())
        .unwrap_or_default();

    Ok(LoadedTrajectory {
        session_id: None,
        task,
        project_root,
        messages,
        model_stats,
        environment,
        exit_status,
        result,
    })
}
