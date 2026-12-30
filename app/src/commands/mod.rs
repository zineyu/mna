pub mod run;
pub mod sessions;
pub mod shell;

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::{anyhow, Result};

use crate::cli::{Cli, Commands};
use crate::env::default_agent_dir;
use crate::trajectory::{
    default_db_path, load_trajectory_json, LoadedTrajectory, SqliteTrajectoryStore,
};

pub(crate) fn resolve_db_path(explicit: Option<PathBuf>, agent_dir: Option<&Path>) -> PathBuf {
    explicit.unwrap_or_else(|| {
        let dir = agent_dir.map_or_else(default_agent_dir, Path::to_path_buf);
        default_db_path(&dir)
    })
}

pub(crate) fn load_resume_target(
    target: &str,
    store: Option<&Arc<Mutex<SqliteTrajectoryStore>>>,
    project_root: &str,
) -> Result<LoadedTrajectory> {
    let as_path = Path::new(target);
    if as_path.is_file() {
        return load_trajectory_json(as_path);
    }
    let store_arc = store.ok_or_else(|| {
        anyhow!("cannot resume SQLite session '{target}' when --no-db is specified")
    })?;
    let guard = store_arc
        .lock()
        .map_err(|_| anyhow!("trajectory store mutex poisoned"))?;
    let session_id = if target == "latest" {
        guard
            .latest_session_id(Some(project_root))?
            .or(guard.latest_session_id(None)?)
            .ok_or_else(|| anyhow!("no sessions found in SQLite store"))?
    } else {
        target.to_string()
    };
    guard.load_session(&session_id)
}

pub async fn dispatch(cli: Cli) -> Result<i32> {
    match cli.command {
        Commands::Run(args) => run::execute(*args).await,
        Commands::Tui(args) => crate::tui::execute(*args).await,
        Commands::ShellCheck(args) => shell::check(args).await,
        Commands::ShellInit(args) => shell::init(args),
        Commands::Sessions(args) => sessions::execute(args),
    }
}
