use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use mini_nix_agent_core::SessionRecord;

const VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Debug, Serialize, Deserialize)]
struct ExportEnvelope {
    version: String,
    session: SessionRecord,
}

pub fn export_session_json(path: &Path, record: &SessionRecord) -> Result<PathBuf> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("failed to create directory: {}", parent.display()))?;
    }
    let envelope = ExportEnvelope {
        version: VERSION.to_string(),
        session: record.clone(),
    };
    let serialized = serde_json::to_string_pretty(&envelope).context("failed to serialize JSON")?;
    std::fs::write(path, format!("{serialized}\n"))
        .with_context(|| format!("failed to write session file: {}", path.display()))?;
    Ok(path.to_path_buf())
}

pub fn import_session_json(path: &Path) -> Result<SessionRecord> {
    let raw = std::fs::read_to_string(path)
        .with_context(|| format!("failed to read session file: {}", path.display()))?;
    let envelope: ExportEnvelope = serde_json::from_str(&raw)
        .with_context(|| format!("failed to parse session JSON: {}", path.display()))?;
    Ok(envelope.session)
}
