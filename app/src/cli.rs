use std::path::PathBuf;

use anyhow::Result;
use clap::{Args, Parser, Subcommand, ValueEnum};

use crate::agent::ActionMode;
use crate::env::NixEnvironmentConfig;

#[derive(Parser, Debug)]
#[command(
    name = "mini-nix-agent",
    version,
    about = "Minimal SWE agent powered by a per-project Nix flake.nix merged with the project's flake.nix."
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Commands,
}

#[derive(Subcommand, Debug)]
pub enum Commands {
    /// Run the SWE agent inside the merged Nix flake shell environment
    Run(Box<RunArgs>),
    /// Inspect the resolved Nix flake shell and run a probe command
    ShellCheck(ShellCheckArgs),
    /// Ensure and show the dedicated per-project flake.nix path
    ShellInit(ShellInitArgs),
    /// List or inspect SQLite-stored agent sessions
    Sessions(SessionsArgs),
}

#[derive(ValueEnum, Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ActionModeArg {
    #[default]
    Auto,
    Tools,
    Text,
}

impl From<ActionModeArg> for ActionMode {
    fn from(arg: ActionModeArg) -> Self {
        match arg {
            ActionModeArg::Auto => ActionMode::Auto,
            ActionModeArg::Tools => ActionMode::Tools,
            ActionModeArg::Text => ActionMode::Text,
        }
    }
}

#[derive(Args, Debug)]
pub struct NixShellArgs {
    /// Working directory inside the target git project
    #[arg(long)]
    pub cwd: Option<String>,
    /// Directory storing per-project dedicated flake.nix files and default SQLite database
    #[arg(long, env = "MINI_NIX_AGENT_DIR")]
    pub agent_dir: Option<PathBuf>,
    /// Explicit path override for the dedicated agent flake.nix file or directory
    #[arg(long)]
    pub agent_flake: Option<PathBuf>,
    /// Explicit project flake ref to merge (defaults to <project_root>/flake.nix if present)
    #[arg(long)]
    pub flake: Option<String>,
    /// Project flake devShell attribute name (defaults to 'default')
    #[arg(long)]
    pub devshell: Option<String>,
    /// Disable merging the project's flake.nix
    #[arg(long)]
    pub no_flake: bool,
    /// Nixpkgs flake reference used to evaluate and merge shells
    #[arg(long, default_value = "nixpkgs")]
    pub nixpkgs_flake: String,
    /// Enable isolated/pure Nix shell (--ignore-environment)
    #[arg(long, conflicts_with = "no_pure")]
    pub pure: bool,
    /// Disable isolated/pure Nix shell
    #[arg(long)]
    pub no_pure: bool,
    /// Command timeout in seconds
    #[arg(long, default_value_t = 60)]
    pub timeout: u64,
    /// Nix environment evaluation/materialization timeout in seconds
    #[arg(long, default_value_t = 300)]
    pub env_build_timeout: u64,
}

impl NixShellArgs {
    pub(crate) fn to_config(&self) -> NixEnvironmentConfig {
        NixEnvironmentConfig {
            cwd: self.cwd.clone().unwrap_or_default(),
            agent_dir: self.agent_dir.clone(),
            agent_flake_file: self.agent_flake.clone(),
            flake: self.flake.clone(),
            devshell: self.devshell.clone(),
            disable_flake: self.no_flake,
            nixpkgs_flake: self.nixpkgs_flake.clone(),
            pure: self.pure && !self.no_pure,
            timeout: self.timeout,
            env_build_timeout: self.env_build_timeout,
            ..Default::default()
        }
    }
}

#[derive(Args, Debug)]
pub struct RunArgs {
    /// Task prompt to execute (optional when resuming)
    #[arg(short = 't', long)]
    pub task: Option<String>,
    /// Model name
    #[arg(
        short = 'm',
        long,
        env = "MINI_NIX_AGENT_MODEL",
        default_value = "gpt-4o"
    )]
    pub model: String,
    /// Model provider (genai adapter such as openai, anthropic, gemini, deepseek, ollama, or deterministic; inferred if omitted)
    #[arg(long, env = "MINI_NIX_AGENT_PROVIDER", default_value = "")]
    pub provider: String,
    /// Custom API base URL
    #[arg(long, env = "MINI_NIX_AGENT_BASE_URL")]
    pub base_url: Option<String>,
    /// Environment variable name holding the API key
    #[arg(long)]
    pub api_key_env: Option<String>,
    /// Input token cost per million tokens (USD)
    #[arg(long, default_value_t = 0.0)]
    pub input_cost_per_million: f64,
    /// Output token cost per million tokens (USD)
    #[arg(long, default_value_t = 0.0)]
    pub output_cost_per_million: f64,
    /// Action protocol: auto (native tools + bash-block fallback), tools, or text
    #[arg(long, value_enum, default_value_t = ActionModeArg::Auto)]
    pub action_mode: ActionModeArg,
    /// Disable prompt caching hints
    #[arg(long)]
    pub no_prompt_cache: bool,
    /// Number of most recent observations kept verbatim (0 disables folding)
    #[arg(long, default_value_t = 6)]
    pub keep_recent_observations: usize,
    /// Maximum agent steps
    #[arg(long, default_value_t = 30)]
    pub step_limit: usize,
    /// Maximum API cost in USD
    #[arg(long, default_value_t = 3.0)]
    pub cost_limit: f64,
    /// Run in human shell mode (enter bash commands manually)
    #[arg(long, conflicts_with = "no_interactive")]
    pub human: bool,
    /// Disable interactive UI
    #[arg(long)]
    pub no_interactive: bool,
    /// SQLite database path for incremental trajectory storage
    #[arg(long, env = "MINI_NIX_AGENT_DB")]
    pub db: Option<PathBuf>,
    /// Disable SQLite trajectory persistence
    #[arg(long)]
    pub no_db: bool,
    /// Resume a previous session by SQLite session ID, "latest", or .traj.json path
    #[arg(long)]
    pub resume: Option<String>,
    /// Optional path to also export final trajectory JSON
    #[arg(short = 'o', long)]
    pub output: Option<PathBuf>,
    #[command(flatten)]
    pub nix: NixShellArgs,
}

#[derive(Args, Debug)]
pub struct ShellCheckArgs {
    #[command(flatten)]
    pub nix: NixShellArgs,
    /// Print the generated runtime Nix flake expressions
    #[arg(long)]
    pub show_expr: bool,
    /// Probe command to execute inside the merged Nix shell
    #[arg(
        long,
        default_value = "echo \"nix-shell-ready\" && command -v bash git || true"
    )]
    pub cmd: String,
}

#[derive(Args, Debug)]
pub struct ShellInitArgs {
    /// Working directory inside the target git project
    #[arg(long)]
    pub cwd: Option<String>,
    /// Directory storing per-project dedicated flake.nix files
    #[arg(long, env = "MINI_NIX_AGENT_DIR")]
    pub agent_dir: Option<PathBuf>,
    /// Explicit path override for the dedicated agent flake.nix file or directory
    #[arg(long)]
    pub agent_flake: Option<PathBuf>,
    /// Overwrite existing dedicated flake.nix with the default template
    #[arg(long)]
    pub reset: bool,
    /// Print the contents of the dedicated flake.nix
    #[arg(long)]
    pub print: bool,
}

#[derive(Args, Debug)]
pub struct SessionsArgs {
    #[command(subcommand)]
    pub command: SessionsSubcommand,
}

#[derive(Subcommand, Debug)]
pub enum SessionsSubcommand {
    /// List stored sessions from SQLite
    List {
        #[arg(long, env = "MINI_NIX_AGENT_DB")]
        db: Option<PathBuf>,
        #[arg(long, env = "MINI_NIX_AGENT_DIR")]
        agent_dir: Option<PathBuf>,
        #[arg(long, default_value_t = 20)]
        limit: usize,
    },
    /// Show details and messages of a stored session
    Show {
        id: String,
        #[arg(long, env = "MINI_NIX_AGENT_DB")]
        db: Option<PathBuf>,
        #[arg(long, env = "MINI_NIX_AGENT_DIR")]
        agent_dir: Option<PathBuf>,
    },
}

pub async fn run_cli(cli: Cli) -> Result<i32> {
    crate::commands::dispatch(cli).await
}
