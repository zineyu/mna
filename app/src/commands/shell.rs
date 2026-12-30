use anyhow::Result;
use owo_colors::OwoColorize;

use crate::cli::{ShellCheckArgs, ShellInitArgs};
use crate::env::{ensure_project_flake_file, Environment, NixEnvironment, NixEnvironmentConfig};

pub fn init(args: ShellInitArgs) -> Result<i32> {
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

pub async fn check(args: ShellCheckArgs) -> Result<i32> {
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
