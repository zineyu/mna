use std::path::PathBuf;

use anyhow::Result;
use clap::{Args, Parser, Subcommand, ValueEnum};

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum OutputFormat {
    Pretty,
    Plain,
    Jsonl,
}

#[derive(Parser, Debug)]
#[command(
    name = "mna",
    version,
    about = "Minimal agent powered by a per-project Nix flake.nix merged with the project's flake.nix."
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Option<Commands>,
}

#[derive(Subcommand, Debug)]
pub enum Commands {
    /// Run the agent inside the merged Nix flake shell environment
    Run(Box<RunArgs>),
    /// Launch the interactive terminal UI
    Tui(Box<TuiArgs>),
    /// Manage the Nix flake shell environment and cache
    Env(EnvArgs),
    /// List, inspect, export, or delete SQLite-stored agent sessions
    Sessions(SessionsArgs),
    /// Run a built-in shell-internal Unix-style CLI tool (e.g. mna-submit, mna-tools, mna-env)
    Tool(ToolCmdArgs),
}

#[derive(Args, Debug)]
#[command(disable_help_flag = true)]
pub struct ToolCmdArgs {
    /// Tool name to invoke (omit or pass --help to list available tools)
    #[arg(value_name = "NAME")]
    pub name: Option<String>,
    /// Arguments forwarded verbatim to the CLI tool
    #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
    pub args: Vec<std::ffi::OsString>,
}

#[derive(Args, Debug, Default, Clone)]
pub struct NixShellArgs {
    /// Working directory inside the target git project
    #[arg(long)]
    pub cwd: Option<String>,
    /// Directory storing global config, cache, and default SQLite database
    #[arg(long, env = "mna_DIR")]
    pub agent_dir: Option<PathBuf>,
    /// Explicit path override for the dedicated agent flake.nix file or directory
    #[arg(long)]
    pub agent_flake: Option<PathBuf>,
    /// Explicit project flake ref to merge (defaults to `<project_root>/flake.nix` if present)
    #[arg(long)]
    pub flake: Option<String>,
    /// Project flake devShell attribute name (defaults to 'default')
    #[arg(long)]
    pub devshell: Option<String>,
    /// Disable merging the project's flake.nix
    #[arg(long)]
    pub no_flake: bool,
    /// Enable isolated/pure Nix shell (env filtering + `IN_NIX_SHELL=pure`)
    #[arg(long, conflicts_with = "no_pure")]
    pub pure: bool,
    /// Disable isolated/pure Nix shell
    #[arg(long)]
    pub no_pure: bool,
    /// Command timeout in seconds
    #[arg(long)]
    pub timeout: Option<u64>,
    /// Nix environment evaluation/materialization timeout in seconds
    #[arg(long)]
    pub env_build_timeout: Option<u64>,
}

#[derive(Args, Debug, Default, Clone)]
pub struct CommonRunArgs {
    /// Model name (defaults to config or gpt-4o)
    #[arg(short = 'm', long, env = "mna_MODEL")]
    pub model: Option<String>,
    /// Model provider (genai adapter such as openai, anthropic, gemini, deepseek, ollama; inferred if omitted)
    #[arg(long, env = "mna_PROVIDER")]
    pub provider: Option<String>,
    /// Custom API base URL
    #[arg(long, env = "mna_BASE_URL")]
    pub base_url: Option<String>,
    /// Environment variable name holding the API key
    #[arg(long)]
    pub api_key_env: Option<String>,
    /// Input token cost per million tokens (USD)
    #[arg(long)]
    pub input_cost_per_million: Option<f64>,
    /// Cached input token cost per million tokens (USD; defaults to input cost)
    #[arg(long)]
    pub cached_input_cost_per_million: Option<f64>,
    /// Output token cost per million tokens (USD)
    #[arg(long)]
    pub output_cost_per_million: Option<f64>,
    /// Disable prompt caching hints
    #[arg(long)]
    pub no_prompt_cache: bool,
    /// Disable streaming model responses
    #[arg(long)]
    pub no_stream: bool,
    /// Maximum agent steps per turn
    #[arg(long)]
    pub step_limit: Option<usize>,
    /// Maximum cumulative session API cost in USD (0 disables limit)
    #[arg(long)]
    pub cost_limit: Option<f64>,
    /// Maximum wall-clock time limit per turn in seconds
    #[arg(long)]
    pub wall_time_limit: Option<u64>,
    /// SQLite database path for incremental session storage
    #[arg(long, env = "mna_DB")]
    pub db: Option<PathBuf>,
    /// Disable SQLite persistence (use in-memory store)
    #[arg(long)]
    pub no_db: bool,
    /// Resume a previous session by SQLite session ID, "latest", or JSON file path
    #[arg(long)]
    pub resume: Option<String>,
    /// Optional path to export final session JSON
    #[arg(short = 'o', long)]
    pub output: Option<PathBuf>,
    #[command(flatten)]
    pub nix: NixShellArgs,
}

#[derive(Args, Debug, Default, Clone)]
pub struct TuiArgs {
    /// Initial task prompt to execute on launch (optional)
    #[arg(value_name = "TASK")]
    pub task: Option<String>,
    #[command(flatten)]
    pub common: CommonRunArgs,
}

#[derive(Args, Debug, Default, Clone)]
pub struct RunArgs {
    /// Task prompt to execute (optional when resuming or reading stdin)
    #[arg(value_name = "TASK")]
    pub task: Option<String>,
    /// Output format (defaults to pretty on TTY, plain otherwise)
    #[arg(long, value_enum)]
    pub format: Option<OutputFormat>,
    #[command(flatten)]
    pub common: CommonRunArgs,
}

#[derive(Args, Debug)]
pub struct EnvArgs {
    #[command(subcommand)]
    pub command: EnvSubcommand,
}

#[derive(Subcommand, Debug)]
pub enum EnvSubcommand {
    /// Ensure and show the dedicated per-project flake.nix path
    Init {
        #[arg(long)]
        cwd: Option<String>,
        #[arg(long)]
        agent_flake: Option<PathBuf>,
        #[arg(long)]
        reset: bool,
        #[arg(long)]
        print: bool,
    },
    /// Inspect the resolved Nix flake shell and run a probe command
    Check {
        #[command(flatten)]
        nix: NixShellArgs,
        /// Print the generated runtime Nix flake expressions
        #[arg(long)]
        show_expr: bool,
        /// Probe command to execute inside the merged Nix shell
        #[arg(
            long,
            default_value = "echo \"nix-shell-ready\" && command -v bash git || true"
        )]
        cmd: String,
    },
    /// Remove cached dev-env scripts and JSON evaluations for the current project
    Clean {
        #[arg(long)]
        cwd: Option<String>,
        #[arg(long, env = "mna_DIR")]
        agent_dir: Option<PathBuf>,
    },
}

#[derive(Args, Debug)]
pub struct SessionsArgs {
    #[command(subcommand)]
    pub command: SessionsSubcommand,
}

#[derive(Subcommand, Debug)]
pub enum SessionsSubcommand {
    /// List stored sessions from SQLite (defaults to current project)
    List {
        #[arg(long, env = "mna_DB")]
        db: Option<PathBuf>,
        #[arg(long, env = "mna_DIR")]
        agent_dir: Option<PathBuf>,
        /// Show sessions across all projects
        #[arg(long)]
        all: bool,
        #[arg(long, default_value_t = 20)]
        limit: usize,
    },
    /// Show details and messages of a stored session
    Show {
        id: String,
        #[arg(long, env = "mna_DB")]
        db: Option<PathBuf>,
        #[arg(long, env = "mna_DIR")]
        agent_dir: Option<PathBuf>,
    },
    /// Export a stored session to JSON
    Export {
        id: String,
        #[arg(short = 'o', long)]
        output: PathBuf,
        #[arg(long, env = "mna_DB")]
        db: Option<PathBuf>,
        #[arg(long, env = "mna_DIR")]
        agent_dir: Option<PathBuf>,
    },
    /// Delete a stored session from SQLite
    Delete {
        id: String,
        #[arg(long, env = "mna_DB")]
        db: Option<PathBuf>,
        #[arg(long, env = "mna_DIR")]
        agent_dir: Option<PathBuf>,
    },
}

pub async fn run_cli(cli: Cli) -> Result<i32> {
    crate::commands::dispatch(cli).await
}
