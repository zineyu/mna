pub mod run;
pub mod sessions;
pub mod shell;

use std::path::{Path, PathBuf};

use anyhow::Result;

use crate::cli::{Cli, Commands};
use crate::env::default_agent_dir;
use crate::store::default_db_path;

pub(crate) fn resolve_db_path(explicit: Option<PathBuf>, agent_dir: Option<&Path>) -> PathBuf {
    explicit.unwrap_or_else(|| {
        let dir = agent_dir.map_or_else(default_agent_dir, Path::to_path_buf);
        default_db_path(&dir)
    })
}

pub async fn dispatch(cli: Cli) -> Result<i32> {
    match cli.command {
        Commands::Run(args) => run::execute(*args).await,
        Commands::Tui(args) => crate::tui::execute(*args).await,
        Commands::ShellCheck(args) => shell::check(args).await,
        Commands::ShellInit(args) => shell::init(args),
        Commands::Sessions(args) => sessions::execute(args).await,
    }
}
