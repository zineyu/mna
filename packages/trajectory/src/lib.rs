use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde_json::{json, Map, Value};

use mini_nix_agent_agent::ExitStatus;
use mini_nix_agent_model::{Message, ModelStats};

const VERSION: &str = env!("CARGO_PKG_VERSION");

pub fn save_trajectory(
    path: &Path,
    messages: &[Message],
    model_stats: &ModelStats,
    env_vars: &Map<String, Value>,
    exit_status: ExitStatus,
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
            "exit_status": exit_status.as_str(),
            "result": result,
            "model_stats": model_stats,
            "environment": env_vars,
        }
    });

    let serialized = serde_json::to_string_pretty(&payload).context("failed to serialize JSON")?;
    std::fs::write(path, format!("{serialized}\n"))
        .with_context(|| format!("failed to write trajectory file: {}", path.display()))?;

    Ok(path.to_path_buf())
}
