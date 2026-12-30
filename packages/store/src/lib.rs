pub mod json;
pub mod sqlite;

use std::path::{Path, PathBuf};

pub use json::{export_session_json, import_session_json};
pub use sqlite::SqliteStore;

pub fn default_db_path(agent_dir: &Path) -> PathBuf {
    agent_dir.join("sessions.db")
}
