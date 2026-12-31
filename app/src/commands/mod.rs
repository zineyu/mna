pub mod env;
pub mod run;
pub mod sessions;

use std::ffi::OsString;
use std::io::{self, IsTerminal};
use std::path::{Path, PathBuf};

use anyhow::{anyhow, Result};

use crate::cli::{Cli, Commands, ToolCmdArgs, TuiArgs};
use crate::env::default_agent_dir;
use crate::store::default_db_path;
use crate::tools::{print_unknown_tool_error, CliToolRegistry};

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
                    "no subcommand provided in non-interactive mode; use `mna run <TASK>` or `--help`"
                ))
            }
        }
        Some(Commands::Run(args)) => run::execute(*args).await,
        Some(Commands::Tui(args)) => crate::tui::execute(*args).await,
        Some(Commands::Env(args)) => env::execute(args).await,
        Some(Commands::Sessions(args)) => sessions::execute(args).await,
        Some(Commands::Tool(args)) => Ok(dispatch_tool(args)),
    }
}

fn dispatch_tool(args: ToolCmdArgs) -> i32 {
    let reg = CliToolRegistry::with_builtins();
    let Some(name) = args.name else {
        println!("Available shell-internal CLI tools (all support JSON I/O, pipes, and --help):");
        for spec in reg.specs() {
            println!("  {:<14} {}", spec.name, spec.description);
        }
        return 0;
    };
    if matches!(name.as_str(), "--help" | "-h" | "help") {
        println!("Usage: mna tool <NAME> [ARGS...]");
        println!();
        println!("Available shell-internal CLI tools (all support JSON I/O, pipes, and --help):");
        for spec in reg.specs() {
            println!("  {:<14} {}", spec.name, spec.description);
        }
        return 0;
    }

    let mut full_args = Vec::with_capacity(args.args.len() + 1);
    full_args.push(OsString::from(&name));
    full_args.extend(args.args);
    if let Some(code) = reg.dispatch(&name, &full_args) {
        code
    } else {
        print_unknown_tool_error(&name);
        2
    }
}
