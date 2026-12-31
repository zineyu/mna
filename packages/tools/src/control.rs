use std::path::Path;

use anyhow::{Context, Result};
use mna_core::{EnvSnapshot, SessionStatus};
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const ENV_SUBMIT_FILE: &str = "MNA_SUBMIT_FILE";
pub const ENV_SNAPSHOT_FILE: &str = "MNA_ENV_SNAPSHOT_FILE";
pub const ENV_TOOL_BIN_OVERRIDE: &str = "MNA_TOOL_BIN";
pub const ENV_TOOLS_BIN_INTERNAL: &str = "__MNA_TOOLS_BIN";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SubmitPayload {
    pub status: SessionStatus,
    pub summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

fn atomic_write_json<T: Serialize>(path: &Path, value: &T, tmp_prefix: &str) -> Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)
        .with_context(|| format!("failed to create directory {}", parent.display()))?;

    let tmp_path = parent.join(format!(".{tmp_prefix}.{}.tmp", std::process::id()));
    let encoded = serde_json::to_vec(value).context("failed to serialize JSON payload")?;
    std::fs::write(&tmp_path, encoded)
        .with_context(|| format!("failed to write temp file {}", tmp_path.display()))?;
    if let Err(err) = std::fs::rename(&tmp_path, path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err).with_context(|| format!("failed to move temp file to {}", path.display()));
    }
    Ok(())
}

pub fn write_submit_payload(path: &Path, payload: &SubmitPayload) -> Result<()> {
    atomic_write_json(path, payload, "mna-submit")
}

pub fn read_submit_payload(path: &Path) -> Result<Option<SubmitPayload>> {
    if !path.is_file() {
        return Ok(None);
    }
    let raw = std::fs::read_to_string(path)
        .with_context(|| format!("failed to read submit payload {}", path.display()))?;
    let payload: SubmitPayload = serde_json::from_str(&raw)
        .with_context(|| format!("failed to parse submit payload {}", path.display()))?;
    Ok(Some(payload))
}

pub fn write_env_snapshot(path: &Path, snapshot: &EnvSnapshot) -> Result<()> {
    atomic_write_json(path, snapshot, "mna-env-snapshot")
}

pub fn read_env_snapshot(path: &Path) -> Result<Option<EnvSnapshot>> {
    if !path.is_file() {
        return Ok(None);
    }
    let raw = std::fs::read_to_string(path)
        .with_context(|| format!("failed to read env snapshot {}", path.display()))?;
    let snapshot: EnvSnapshot = serde_json::from_str(&raw)
        .with_context(|| format!("failed to parse env snapshot {}", path.display()))?;
    Ok(Some(snapshot))
}
