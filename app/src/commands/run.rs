use std::io::{self, BufRead, Write};
use std::sync::Arc;

use anyhow::{anyhow, Result};
use owo_colors::OwoColorize;

use crate::agent::{AgentEngine, ResumeTarget, SessionController, ToolRegistry};
use crate::cli::RunArgs;
use crate::commands::resolve_db_path;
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

#[allow(clippy::too_many_lines)]
pub async fn execute(args: RunArgs) -> Result<i32> {
    if args.tui {
        return crate::tui::execute(args.into_tui_args()).await;
    }

    let common = &args.common;
    let model_cfg = common.to_model_config();
    let agent_cfg = common.to_agent_config();

    if agent_cfg.session_budget.max_cost_usd.is_some()
        && agent_cfg.cost_rates.is_none()
        && default_cost_rates(&model_cfg.model_name).is_none()
    {
        eprintln!(
            "warning: --cost-limit is set to ${:.2} but model '{}' has no default pricing; pass --input-cost-per-million/--output-cost-per-million to enforce cost limits",
            common.cost_limit, model_cfg.model_name
        );
    }

    let env_impl = NixEnvironment::new(common.nix.to_config());
    env_impl.ensure_and_resolve(None)?;
    let env: Arc<dyn Environment> = Arc::new(env_impl);

    let store: Arc<dyn SessionStore> = if common.no_db {
        Arc::new(MemorySessionStore::new())
    } else {
        let db_path = resolve_db_path(common.db.clone(), common.nix.agent_dir.as_deref());
        Arc::new(SqliteStore::open(&db_path)?)
    };

    let model = create_model(model_cfg)?;
    let engine = AgentEngine::new(model, env, ToolRegistry::with_builtins(), agent_cfg);
    let mut controller = SessionController::new(engine, store);

    let follow_up = if let Some(target_raw) = common.resume.as_deref() {
        let target = ResumeTarget::parse(target_raw);
        let resumed = controller
            .load_resumed(&target, import_session_json)
            .await?;
        if resumed.status == SessionStatus::Submitted && args.task.is_none() {
            return Err(anyhow!(
                "session '{}' is already submitted; pass -t <follow-up message> to continue it",
                resumed.id
            ));
        }
        if !common.no_db {
            println!("{} {}", "Session ID:".dimmed(), resumed.id.dimmed());
        }
        args.task.clone()
    } else {
        let task = match args.task.clone() {
            Some(t) => t,
            None => read_task_from_stdin().await?,
        };
        let created = controller.start_new(&task).await?;
        if !common.no_db {
            println!("{} {}", "Session ID:".dimmed(), created.id.dimmed());
        }
        None
    };

    let (event_tx, event_rx) = tokio::sync::mpsc::unbounded_channel();
    let renderer = tokio::spawn(CliEventRenderer::new(!args.no_interactive).run(event_rx));
    let cancel = spawn_cancel_listener();

    let run_outcome = controller
        .run_turn(follow_up.as_deref(), Some(event_tx), cancel)
        .await;
    let _ = renderer.await;

    if let (Some(out_path), Some(record)) = (&common.output, controller.session()) {
        match export_session_json(out_path, record) {
            Ok(saved) => {
                if run_outcome.is_ok() {
                    println!(
                        "{}",
                        format!("Saved session to {}", saved.display()).dimmed()
                    );
                } else {
                    eprintln!(
                        "{}",
                        format!("Saved error session to {}", saved.display()).dimmed()
                    );
                }
            }
            Err(err) => eprintln!("warning: failed to export session: {err:#}"),
        }
    }

    match run_outcome {
        Ok(outcome) => {
            let header = format!("=== Finished ({}) ===", outcome.status);
            let exit_code = match outcome.status {
                SessionStatus::Submitted => {
                    println!("{}", header.green().bold());
                    0
                }
                SessionStatus::LimitsExceeded => {
                    println!("{}", header.yellow().bold());
                    2
                }
                SessionStatus::Cancelled => {
                    println!("{}", header.yellow().bold());
                    130
                }
                SessionStatus::Error | SessionStatus::Running => {
                    println!("{}", header.red().bold());
                    1
                }
            };
            if outcome.summary.is_empty() {
                println!("<empty>");
            } else {
                println!("{}", outcome.summary);
            }
            Ok(exit_code)
        }
        Err(err) => Err(err),
    }
}
