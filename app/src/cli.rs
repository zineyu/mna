use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::{anyhow, bail, Result};
use clap::{Args, Parser, Subcommand, ValueEnum};
use owo_colors::OwoColorize;

use crate::agent::{
    ActionMode, AgentConfig, AgentMode, CompositeEventSink, DefaultAgent, EventSink, ExitStatus,
};
use crate::env::{
    default_agent_dir, ensure_project_flake_file, Environment, NixEnvironment,
    NixEnvironmentConfig, SandboxMode,
};
use crate::interactive::{CliEventSink, CliInteractivePolicy, SqliteTrajectorySink};
use crate::model::{create_model, ModelConfig};
use crate::trajectory::{
    default_db_path, generate_session_id, load_trajectory_json, save_trajectory, LoadedTrajectory,
    SqliteTrajectoryStore,
};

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
pub enum SandboxArg {
    #[default]
    None,
    Auto,
    Bwrap,
    SandboxExec,
}

impl From<SandboxArg> for SandboxMode {
    fn from(arg: SandboxArg) -> Self {
        match arg {
            SandboxArg::None => SandboxMode::None,
            SandboxArg::Auto => SandboxMode::Auto,
            SandboxArg::Bwrap => SandboxMode::Bwrap,
            SandboxArg::SandboxExec => SandboxMode::SandboxExec,
        }
    }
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
    /// OS process sandbox backend (none, auto, bwrap, sandbox-exec)
    #[arg(long, value_enum, default_value_t = SandboxArg::None)]
    pub sandbox: SandboxArg,
    /// Disable network access inside OS sandbox (supported by bwrap and sandbox-exec)
    #[arg(long)]
    pub sandbox_no_net: bool,
    /// Command timeout in seconds
    #[arg(long, default_value_t = 60)]
    pub timeout: u64,
    /// Nix environment evaluation/materialization timeout in seconds
    #[arg(long, default_value_t = 300)]
    pub env_build_timeout: u64,
}

impl NixShellArgs {
    fn to_config(&self) -> NixEnvironmentConfig {
        NixEnvironmentConfig {
            cwd: self.cwd.clone().unwrap_or_default(),
            agent_dir: self.agent_dir.clone(),
            agent_flake_file: self.agent_flake.clone(),
            flake: self.flake.clone(),
            devshell: self.devshell.clone(),
            disable_flake: self.no_flake,
            nixpkgs_flake: self.nixpkgs_flake.clone(),
            pure: self.pure && !self.no_pure,
            sandbox: self.sandbox.into(),
            sandbox_allow_network: !self.sandbox_no_net,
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
    /// Run without interactive confirmation
    #[arg(long)]
    pub yolo: bool,
    /// Run in human shell mode (enter bash commands manually)
    #[arg(long, conflicts_with_all = ["yolo", "no_interactive"])]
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

fn resolve_db_path(explicit: Option<PathBuf>, agent_dir: Option<&Path>) -> PathBuf {
    explicit.unwrap_or_else(|| {
        let dir = agent_dir
            .map(Path::to_path_buf)
            .unwrap_or_else(default_agent_dir);
        default_db_path(&dir)
    })
}

fn load_resume_target(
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

pub async fn run_cli(cli: Cli) -> Result<i32> {
    match cli.command {
        Commands::Sessions(args) => match args.command {
            SessionsSubcommand::List {
                db,
                agent_dir,
                limit,
            } => {
                let db_path = resolve_db_path(db, agent_dir.as_deref());
                let store = SqliteTrajectoryStore::open(&db_path)?;
                let sessions = store.list_sessions(None, limit)?;
                if sessions.is_empty() {
                    println!("No sessions found in {}", db_path.display());
                    return Ok(0);
                }
                for s in sessions {
                    let preview: String = s
                        .task
                        .chars()
                        .take(60)
                        .map(|c| if c == '\n' { ' ' } else { c })
                        .collect();
                    println!(
                        "{}  [{}]  msgs={} calls={} cost=${:.4}  {}",
                        s.id.bold(),
                        s.exit_status,
                        s.message_count,
                        s.n_calls,
                        s.cost,
                        preview
                    );
                }
                Ok(0)
            }
            SessionsSubcommand::Show { id, db, agent_dir } => {
                let db_path = resolve_db_path(db, agent_dir.as_deref());
                let store = SqliteTrajectoryStore::open(&db_path)?;
                let loaded = store.load_session(&id)?;
                println!("{} {}", "Session:".bold(), id);
                println!("{} {}", "Task:".bold(), loaded.task);
                println!("{} {}", "Project:".bold(), loaded.project_root);
                println!("{} {}", "Status:".bold(), loaded.exit_status);
                println!(
                    "{} calls={} prompt={} cached={} completion={} cost=${:.4}",
                    "Stats:".bold(),
                    loaded.model_stats.n_calls,
                    loaded.model_stats.prompt_tokens,
                    loaded.model_stats.cached_tokens,
                    loaded.model_stats.completion_tokens,
                    loaded.model_stats.cost
                );
                for (i, msg) in loaded.messages.iter().enumerate() {
                    println!("--- [{i}] {} ---", msg.role.cyan().bold());
                    if !msg.content.is_empty() {
                        println!("{}", msg.content);
                    }
                    if !msg.tool_calls.is_empty() {
                        println!("tool_calls: {}", serde_json::to_string(&msg.tool_calls)?);
                    }
                }
                Ok(0)
            }
        },
        Commands::ShellInit(args) => {
            let env = NixEnvironment::new(NixEnvironmentConfig {
                cwd: args.cwd.unwrap_or_default(),
                agent_dir: args.agent_dir,
                agent_flake_file: args.agent_flake,
                ..Default::default()
            });
            let resolved = env.resolve_shell(None);
            let created = ensure_project_flake_file(
                &resolved.agent_flake_nix,
                &resolved.project_root,
                args.reset,
            )?;

            println!(
                "{} {}",
                "Project root:".bold(),
                resolved.project_root.display()
            );
            println!("{} {}", "Git project:".bold(), resolved.is_git_project);
            println!(
                "{} {}",
                "Dedicated flake.nix:".bold(),
                resolved.agent_flake_nix.display()
            );
            println!(
                "{} {}",
                "Status:".bold(),
                if created {
                    if args.reset {
                        "reset to default"
                    } else {
                        "created"
                    }
                } else {
                    "already exists"
                }
            );
            if args.print || created {
                let content = std::fs::read_to_string(&resolved.agent_flake_nix)?;
                println!("{}", "--- flake.nix ---".dimmed());
                print!("{content}");
            }
            Ok(0)
        }
        Commands::ShellCheck(args) => {
            let env = NixEnvironment::new(args.nix.to_config());
            let mat = env.materialize(None).await?;
            let resolved = &mat.resolved;

            println!(
                "{} {}",
                "Project root:".bold(),
                resolved.project_root.display()
            );
            println!("{} {}", "Git project:".bold(), resolved.is_git_project);
            println!(
                "{} {}",
                "Dedicated flake.nix:".bold(),
                resolved.agent_flake_nix.display()
            );
            println!(
                "{} {}",
                "Project flake:".bold(),
                resolved.project_flake_uri.as_deref().unwrap_or("none")
            );
            if let Some(attr) = resolved.devshell_attr.as_deref() {
                println!("{} {}", "Project devShell:".bold(), attr);
            }
            println!("{} {}", "Pure:".bold(), env.config.pure);
            println!("{} {}", "Sandbox:".bold(), env.config.sandbox.as_str());
            println!("{} {}", "CWD:".bold(), resolved.exec_cwd.display());
            println!(
                "{} {}",
                "Cached dev-env:".bold(),
                mat.dev_env_script.display()
            );

            if args.show_expr {
                println!("{}", "--- Flake Shell Expressions ---".dimmed());
                println!("{}", mat.merge_expr);
                println!("{}", "-------------------------------".dimmed());
            }

            let out = env.execute(&args.cmd, None, None).await?;
            println!("{} {}", "Return code:".bold(), out.returncode);
            let combined = out.combined_output();
            print!("{combined}");
            if !combined.ends_with('\n') {
                println!();
            }
            Ok(out.returncode)
        }
        Commands::Run(args) => {
            if args.no_interactive && !args.yolo {
                bail!(
                    "--no-interactive requires --yolo; refusing to run without confirmation policy"
                );
            }

            let mode = if args.human {
                AgentMode::Human
            } else if args.yolo {
                AgentMode::Yolo
            } else {
                AgentMode::Confirm
            };

            let model_cfg = ModelConfig {
                provider: args.provider,
                model_name: args.model,
                base_url: args.base_url,
                api_key_env: args.api_key_env,
                input_cost_per_million: args.input_cost_per_million,
                output_cost_per_million: args.output_cost_per_million,
                prompt_caching: !args.no_prompt_cache,
                ..Default::default()
            };
            let agent_cfg = AgentConfig {
                action_mode: args.action_mode.into(),
                step_limit: args.step_limit,
                cost_limit: args.cost_limit,
                keep_recent_observations: args.keep_recent_observations,
                mode,
                ..Default::default()
            };

            let env_impl = NixEnvironment::new(args.nix.to_config());
            let env_info = env_impl.env_info();

            let store = if args.no_db {
                None
            } else {
                let db_path = resolve_db_path(args.db, args.nix.agent_dir.as_deref());
                Some(Arc::new(Mutex::new(SqliteTrajectoryStore::open(&db_path)?)))
            };

            let resumed = match args.resume.as_deref() {
                Some(target) => Some(load_resume_target(
                    target,
                    store.as_ref(),
                    &env_info.project_root,
                )?),
                None => None,
            };

            let task = match (&args.task, &resumed) {
                (Some(t), _) => t.clone(),
                (None, Some(r)) => r.task.clone(),
                (None, None) => {
                    tokio::task::spawn_blocking(|| -> Result<String> {
                        print!("Task: ");
                        io::stdout().flush()?;
                        let mut buf = String::new();
                        io::stdin().lock().read_line(&mut buf)?;
                        Ok(buf.trim().to_string())
                    })
                    .await??
                }
            };

            let session_id = if let Some(ref store_arc) = store {
                let sid = resumed
                    .as_ref()
                    .and_then(|r| r.session_id.clone())
                    .unwrap_or_else(generate_session_id);
                if resumed
                    .as_ref()
                    .and_then(|r| r.session_id.as_ref())
                    .is_none()
                {
                    let guard = store_arc
                        .lock()
                        .map_err(|_| anyhow!("trajectory store mutex poisoned"))?;
                    guard.create_session(&sid, &task, &env_info.project_root, &env_info)?;
                    if let Some(ref r) = resumed {
                        for (seq, msg) in r.messages.iter().enumerate() {
                            guard.append_message(&sid, seq, msg)?;
                        }
                        guard.update_stats(&sid, &r.model_stats)?;
                    }
                }
                println!("{} {}", "Session ID:".dimmed(), sid.dimmed());
                Some(sid)
            } else {
                None
            };

            let mut sinks: Vec<Arc<dyn EventSink>> = Vec::new();
            if !args.no_interactive {
                sinks.push(Arc::new(CliEventSink));
            }
            if let (Some(store_arc), Some(sid)) = (store.as_ref(), session_id.as_ref()) {
                sinks.push(Arc::new(SqliteTrajectorySink::new(
                    Arc::clone(store_arc),
                    sid.clone(),
                )));
            }
            let sink: Arc<dyn EventSink> = Arc::new(CompositeEventSink::new(sinks));

            let model = create_model(model_cfg)?;
            let env: Box<dyn Environment> = Box::new(env_impl);

            let confirm_exit = agent_cfg.confirm_exit;
            let mut agent = if args.no_interactive {
                DefaultAgent::with_hooks(
                    model,
                    env,
                    agent_cfg,
                    Box::new(crate::agent::YoloPolicy),
                    sink,
                )
            } else {
                DefaultAgent::with_hooks(
                    model,
                    env,
                    agent_cfg,
                    Box::new(CliInteractivePolicy::new(mode, confirm_exit)),
                    sink,
                )
            };

            let run_outcome = match resumed {
                Some(r) => agent.resume(&task, r.messages, &r.model_stats).await,
                None => agent.run(&task).await,
            };

            match run_outcome {
                Ok(run_res) => {
                    let stats = agent.model.stats();
                    if let (Some(store_arc), Some(sid)) = (store.as_ref(), session_id.as_ref()) {
                        if let Ok(guard) = store_arc.lock() {
                            let _ = guard.finish_session(
                                sid,
                                run_res.exit_status.as_str(),
                                &run_res.result,
                                &stats,
                            );
                        }
                    }

                    println!(
                        "{}",
                        format!("=== Finished ({}) ===", run_res.exit_status.as_str())
                            .green()
                            .bold()
                    );
                    if run_res.result.is_empty() {
                        println!("<empty>");
                    } else {
                        println!("{}", run_res.result);
                    }

                    if let Some(out_path) = args.output {
                        let saved = save_trajectory(
                            &out_path,
                            &agent.messages,
                            &stats,
                            &env_info,
                            run_res.exit_status.as_str(),
                            &run_res.result,
                        )?;
                        println!(
                            "{}",
                            format!("Saved trajectory to {}", saved.display()).dimmed()
                        );
                    }

                    Ok(0)
                }
                Err(err) => {
                    let stats = agent.model.stats();
                    let msg = format!("{err:#}");
                    if let (Some(store_arc), Some(sid)) = (store.as_ref(), session_id.as_ref()) {
                        if let Ok(guard) = store_arc.lock() {
                            let _ =
                                guard.finish_session(sid, ExitStatus::Error.as_str(), &msg, &stats);
                        }
                    }
                    if let Some(out_path) = args.output {
                        if let Ok(saved) = save_trajectory(
                            &out_path,
                            &agent.messages,
                            &stats,
                            &env_info,
                            ExitStatus::Error.as_str(),
                            &msg,
                        ) {
                            eprintln!(
                                "{}",
                                format!("Saved error trajectory to {}", saved.display()).dimmed()
                            );
                        }
                    }
                    Err(err)
                }
            }
        }
    }
}
