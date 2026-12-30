pub mod env;
pub mod run;
pub mod sessions;

use std::io::{self, IsTerminal};
use std::path::{Path, PathBuf};

use anyhow::{anyhow, Result};

use crate::cli::{Cli, Commands, TuiArgs};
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
        None => {
            if io::stdin().is_terminal() && io::stdout().is_terminal() {
                crate::tui::execute(TuiArgs::default()).await
            } else {
                Err(anyhow!(
                    "no subcommand provided in non-interactive mode; use `mini-nix-agent run <TASK>` or `--help`"
                ))
            }
        }
        Some(Commands::Run(args)) => run::execute(*args).await,
        Some(Commands::Tui(args)) => crate::tui::execute(*args).await,
        Some(Commands::Env(args)) => env::execute(args).await,
        Some(Commands::Sessions(args)) => sessions::execute(args).await,
    }
}
