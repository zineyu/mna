use std::io::{self, BufRead, Write};
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{bail, Result};
use clap::{Args, Parser, Subcommand};
use owo_colors::OwoColorize;

use crate::agent::{AgentConfig, AgentMode, DefaultAgent, ExitStatus};
use crate::env::{ensure_project_flake_file, Environment, NixEnvironment, NixEnvironmentConfig};
use crate::interactive::{CliEventSink, CliInteractivePolicy};
use crate::model::{create_model, ModelConfig};
use crate::trajectory::save_trajectory;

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
    Run(RunArgs),
    /// Inspect the resolved Nix flake shell and run a probe command
    ShellCheck(ShellCheckArgs),
    /// Ensure and show the dedicated per-project flake.nix path
    ShellInit(ShellInitArgs),
}

#[derive(Args, Debug)]
pub struct NixShellArgs {
    /// Working directory inside the target git project
    #[arg(long)]
    pub cwd: Option<String>,
    /// Directory storing per-project dedicated flake.nix files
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
            timeout: self.timeout,
            env_build_timeout: self.env_build_timeout,
            ..Default::default()
        }
    }
}

#[derive(Args, Debug)]
pub struct RunArgs {
    /// Task prompt to execute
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
    /// Path to save trajectory JSON
    #[arg(short = 'o', long)]
    pub output: Option<PathBuf>,
    #[command(flatten)]
    pub nix: NixShellArgs,
}

#[derive(Args, Debug)]
pub struct ShellCheckArgs {
    #[command(flatten)]
    pub nix: NixShellArgs,
    /// Print the generated runtime Nix merge expression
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

pub async fn run_cli(cli: Cli) -> Result<i32> {
    match cli.command {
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
            println!("{} {}", "CWD:".bold(), resolved.exec_cwd.display());
            println!(
                "{} {}",
                "Cached dev-env:".bold(),
                mat.dev_env_script.display()
            );

            if args.show_expr {
                println!("{}", "--- Merged Nix Expression ---".dimmed());
                println!("{}", mat.merge_expr);
                println!("{}", "-----------------------------".dimmed());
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
                ..Default::default()
            };
            let agent_cfg = AgentConfig {
                step_limit: args.step_limit,
                cost_limit: args.cost_limit,
                mode,
                ..Default::default()
            };

            let task = match args.task {
                Some(t) => t,
                None => {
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

            let model = create_model(model_cfg)?;
            let env: Box<dyn Environment> = Box::new(NixEnvironment::new(args.nix.to_config()));

            let mut agent = if args.no_interactive {
                DefaultAgent::new(model, env, agent_cfg)
            } else {
                let confirm_exit = agent_cfg.confirm_exit;
                DefaultAgent::with_hooks(
                    model,
                    env,
                    agent_cfg,
                    Box::new(CliInteractivePolicy::new(mode, confirm_exit)),
                    Arc::new(CliEventSink),
                )
            };

            match agent.run(&task).await {
                Ok(run_res) => {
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
                        let stats = agent.model.stats();
                        let env_info = agent.env.env_info();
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
                    if let Some(out_path) = args.output {
                        let stats = agent.model.stats();
                        let env_info = agent.env.env_info();
                        let msg = format!("{err:#}");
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
