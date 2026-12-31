use std::io::{self, BufRead, IsTerminal, Write};
use std::sync::Arc;

use anyhow::{anyhow, Result};
use owo_colors::OwoColorize;

use crate::agent::{AgentEngine, ResumeTarget, SessionController, ToolRegistry};
use crate::cli::{OutputFormat, RunArgs};
use crate::commands::resolve_db_path;
use crate::config::{load_config_for_nix_args, resolve_run_config};
use crate::core::{
    default_cost_rates, CancellationToken, MemorySessionStore, SessionStatus, SessionStore,
};
use crate::env::{Environment, NixEnvironment};
use crate::events::CliEventRenderer;
use crate::model::create_model;
use crate::store::{export_session_json, import_session_json, SqliteStore};

async fn read_task_from_stdin() -> Result<String> {
    tokio::task::spawn_blocking(|| -> Result<String> {
        print!("Task: ");
        io::stdout().flush()?;
        let mut buf = String::new();
        io::stdin().lock().read_line(&mut buf)?;
        Ok(buf.trim().to_string())
    })
    .await?
}

fn spawn_cancel_listener() -> CancellationToken {
    let token = CancellationToken::new();
    let cloned = token.clone();
    tokio::spawn(async move {
        #[cfg(unix)]
        {
            use tokio::signal::unix::{signal, SignalKind};
            if let Ok(mut sigterm) = signal(SignalKind::terminate()) {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {}
                    _ = sigterm.recv() => {}
                }
            } else {
                let _ = tokio::signal::ctrl_c().await;
            }
        }
        #[cfg(not(unix))]
        {
            let _ = tokio::signal::ctrl_c().await;
        }
        cloned.cancel();
    });
    token
}

fn print_summary_banner(format: OutputFormat, status: SessionStatus, summary: &str) {
    if format == OutputFormat::Jsonl {
        return;
    }
    let header = format!("=== Finished ({status}) ===");
    if format == OutputFormat::Pretty {
        match status {
            SessionStatus::Submitted => println!("{}", header.green().bold()),
            SessionStatus::LimitsExceeded | SessionStatus::Cancelled => {
                println!("{}", header.yellow().bold());
            }
            SessionStatus::Error | SessionStatus::Running => println!("{}", header.red().bold()),
        }
    } else {
        println!("{header}");
    }
    if summary.is_empty() {
        println!("<empty>");
    } else {
        println!("{summary}");
    }
}

#[allow(clippy::too_many_lines)]
pub async fn execute(args: RunArgs) -> Result<i32> {
    let common = &args.common;
    let format = args.format.unwrap_or_else(|| {
        if io::stdout().is_terminal() {
            OutputFormat::Pretty
        } else {
            OutputFormat::Plain
        }
    });

    let file_cfg = load_config_for_nix_args(&common.nix)?;
    let resolved = resolve_run_config(&file_cfg, common);
    let model_cfg = resolved.model;
    let agent_cfg = resolved.agent;

    if let Some(limit) = agent_cfg.session_budget.max_cost_usd {
        if agent_cfg.cost_rates.is_none() && default_cost_rates(&model_cfg.model_name).is_none() {
            eprintln!(
                "warning: cost limit is set to ${limit:.2} but model '{}' has no default pricing; pass --input-cost-per-million/--output-cost-per-million to enforce cost limits",
                model_cfg.model_name
            );
        }
    }

    let env_impl = NixEnvironment::new(resolved.nix);
    env_impl.ensure_and_resolve(None)?;
    let env: Arc<dyn Environment> = Arc::new(env_impl);

    let store: Arc<dyn SessionStore> = if common.no_db {
        Arc::new(MemorySessionStore::new())
    } else {
        let db_path = resolve_db_path(common.db.clone(), common.nix.agent_dir.as_deref());
        Arc::new(SqliteStore::open(&db_path)?)
    };

    let model = create_model(model_cfg)?;
    let tools = std::env::current_exe().ok().map_or_else(
        ToolRegistry::with_builtins,
        ToolRegistry::with_shell_dispatcher,
    );
    let engine = AgentEngine::new(model, env, tools, agent_cfg);
    let mut controller = SessionController::new(engine, store);

    let follow_up = if let Some(target_raw) = common.resume.as_deref() {
        let target = ResumeTarget::parse(target_raw);
        let resumed = controller
            .load_resumed(&target, import_session_json)
            .await?;
        if resumed.status == SessionStatus::Submitted && args.task.is_none() {
            return Err(anyhow!(
                "session '{}' is already submitted; pass a follow-up task to continue it",
                resumed.id
            ));
        }
        if !common.no_db && format != OutputFormat::Jsonl {
            if format == OutputFormat::Pretty {
                println!("{} {}", "Session ID:".dimmed(), resumed.id.dimmed());
            } else {
                println!("Session ID: {}", resumed.id);
            }
        }
        args.task.clone()
    } else {
        let task = match args.task.clone() {
            Some(t) => t,
            None => read_task_from_stdin().await?,
        };
        let created = controller.start_new(&task).await?;
        if !common.no_db && format != OutputFormat::Jsonl {
            if format == OutputFormat::Pretty {
                println!("{} {}", "Session ID:".dimmed(), created.id.dimmed());
            } else {
                println!("Session ID: {}", created.id);
            }
        }
        None
    };

    let (event_tx, event_rx) = tokio::sync::mpsc::unbounded_channel();
    let renderer = tokio::spawn(CliEventRenderer::new(format).run(event_rx));
    let cancel = spawn_cancel_listener();

    let run_outcome = controller
        .run_turn(follow_up.as_deref(), Some(event_tx), cancel)
        .await;
    let _ = renderer.await;

    if let (Some(out_path), Some(record)) = (&common.output, controller.session()) {
        match export_session_json(out_path, record) {
            Ok(saved) => {
                if run_outcome.is_ok() && format != OutputFormat::Jsonl {
                    println!("Saved session to {}", saved.display());
                } else if run_outcome.is_err() {
                    eprintln!("Saved error session to {}", saved.display());
                }
            }
            Err(err) => eprintln!("warning: failed to export session: {err:#}"),
        }
    }

    match run_outcome {
        Ok(outcome) => {
            print_summary_banner(format, outcome.status, &outcome.summary);
            let exit_code = match outcome.status {
                SessionStatus::Submitted => 0,
                SessionStatus::LimitsExceeded => 2,
                SessionStatus::Cancelled => 130,
                SessionStatus::Error | SessionStatus::Running => 1,
            };
            Ok(exit_code)
        }
        Err(err) => Err(err),
    }
}
