use anyhow::Result;
use owo_colors::OwoColorize;

use crate::cli::{EnvArgs, EnvSubcommand};
use crate::config::{load_config_for_nix_args, resolve_nix_config};
use crate::env::{ensure_project_flake_file, Environment, NixEnvironment, NixEnvironmentConfig};

pub async fn execute(args: EnvArgs) -> Result<i32> {
    match args.command {
        EnvSubcommand::Init {
            cwd,
            agent_flake,
            reset,
            print,
        } => init(cwd, agent_flake, reset, print),
        EnvSubcommand::Check {
            nix,
            show_expr,
            cmd,
        } => check(nix, show_expr, cmd).await,
        EnvSubcommand::Clean { cwd, agent_dir } => clean(cwd, agent_dir),
    }
}

fn init(
    cwd: Option<String>,
    agent_flake: Option<std::path::PathBuf>,
    reset: bool,
    print: bool,
) -> Result<i32> {
    let env = NixEnvironment::new(NixEnvironmentConfig {
        cwd: cwd.unwrap_or_default(),
        agent_flake_file: agent_flake,
        ..Default::default()
    });
    let resolved = env.resolve_shell(None);
    let created =
        ensure_project_flake_file(&resolved.agent_flake_nix, &resolved.project_root, reset)?;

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
            if reset {
                "reset to default"
            } else {
                "created"
            }
        } else {
            "already exists"
        }
    );
    if print || created {
        let content = std::fs::read_to_string(&resolved.agent_flake_nix)?;
        println!("{}", "--- flake.nix ---".dimmed());
        print!("{content}");
    }
    Ok(0)
}

async fn check(nix: crate::cli::NixShellArgs, show_expr: bool, cmd: String) -> Result<i32> {
    let file_cfg = load_config_for_nix_args(&nix)?;
    let env = NixEnvironment::new(resolve_nix_config(&file_cfg, &nix));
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

    if show_expr {
        println!("{}", "--- Flake Shell Expressions ---".dimmed());
        println!("{}", mat.merge_expr);
        println!("{}", "-------------------------------".dimmed());
    }

    let out = env.execute(&cmd, None, None).await?;
    println!("{} {}", "Return code:".bold(), out.returncode);
    let combined = out.combined_output();
    print!("{combined}");
    if !combined.ends_with('\n') {
        println!();
    }
    Ok(out.returncode)
}

fn clean(cwd: Option<String>, agent_dir: Option<std::path::PathBuf>) -> Result<i32> {
    let env = NixEnvironment::new(NixEnvironmentConfig {
        cwd: cwd.unwrap_or_default(),
        agent_dir,
        ..Default::default()
    });
    let resolved = env.resolve_shell(None);
    let removed = env.clean_cache(None)?;
    println!(
        "{} {} (removed {removed} cache entries)",
        "Project root:".bold(),
        resolved.project_root.display()
    );
    Ok(0)
}
