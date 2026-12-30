use std::io::{self, BufRead, Write};
use std::sync::{Arc, Mutex};

use anyhow::{anyhow, Result};
use owo_colors::OwoColorize;

use crate::agent::{Agent, ExitStatus};
use crate::cli::RunArgs;
use crate::commands::{load_resume_target, resolve_db_path};
use crate::core::CancellationToken;
use crate::env::{Environment, NixEnvironment};
use crate::events::EventConsumer;
use crate::model::create_model;
use crate::trajectory::{generate_session_id, save_trajectory, SqliteTrajectoryStore};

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
    if common.cost_limit > 0.0
        && common.input_cost_per_million == 0.0
        && common.output_cost_per_million == 0.0
    {
        eprintln!(
            "warning: --cost-limit is set to ${:.2} but token costs are 0; pass --input-cost-per-million/--output-cost-per-million to enforce cost limits",
            common.cost_limit
        );
    }

    let model_cfg = common.to_model_config();
    let agent_cfg = common.to_agent_config();

    let env_impl = NixEnvironment::new(common.nix.to_config());
    env_impl.ensure_and_resolve(None)?;
    let env_info = env_impl.env_snapshot();

    let store = if common.no_db {
        None
    } else {
        let db_path = resolve_db_path(common.db.clone(), common.nix.agent_dir.as_deref());
        Some(Arc::new(Mutex::new(SqliteTrajectoryStore::open(&db_path)?)))
    };

    let resumed = match common.resume.as_deref() {
        Some(target) => Some(load_resume_target(
            target,
            store.as_ref(),
            &env_info.project_root,
        )?),
        None => None,
    };

    if let Some(ref r) = resumed {
        if r.exit_status == "Submitted" && args.task.is_none() {
            return Err(anyhow!(
                "session '{}' is already Submitted; pass -t <follow-up message> to continue it",
                r.session_id.as_deref().unwrap_or("file")
            ));
        }
    }

    let follow_up = if resumed.is_some() {
        args.task.clone()
    } else {
        None
    };

    let task = match (&args.task, &resumed) {
        (Some(t), None) => t.clone(),
        (_, Some(r)) => r.task.clone(),
        (None, None) => read_task_from_stdin().await?,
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

    let (event_tx, event_rx) = tokio::sync::mpsc::unbounded_channel();
    let trajectory = match (store.as_ref(), session_id.as_ref()) {
        (Some(store_arc), Some(sid)) => Some((Arc::clone(store_arc), sid.clone())),
        _ => None,
    };
    let event_consumer =
        tokio::spawn(EventConsumer::new(!args.no_interactive, trajectory).run(event_rx));

    let model = create_model(model_cfg)?;
    let env: Box<dyn Environment> = Box::new(env_impl);
    let cancel_rx = spawn_cancel_listener();

    let mut agent = Agent::new(model, env, agent_cfg)
        .with_events(event_tx)
        .with_cancel(cancel_rx);

    let run_outcome = match resumed {
        Some(r) => {
            agent
                .resume(&task, follow_up.as_deref(), r.messages, &r.model_stats)
                .await
        }
        None => agent.run(&task).await,
    };
    let _ = event_consumer.await;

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

            let header = format!("=== Finished ({}) ===", run_res.exit_status.as_str());
            let exit_code = match run_res.exit_status {
                ExitStatus::Submitted => {
                    println!("{}", header.green().bold());
                    0
                }
                ExitStatus::LimitsExceeded => {
                    println!("{}", header.yellow().bold());
                    2
                }
                ExitStatus::UserExited => {
                    println!("{}", header.yellow().bold());
                    130
                }
                ExitStatus::Error => {
                    println!("{}", header.red().bold());
                    1
                }
            };
            if run_res.result.is_empty() {
                println!("<empty>");
            } else {
                println!("{}", run_res.result);
            }

            if let Some(out_path) = &common.output {
                let saved = save_trajectory(
                    out_path,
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

            Ok(exit_code)
        }
        Err(err) => {
            let stats = agent.model.stats();
            let msg = format!("{err:#}");
            if let (Some(store_arc), Some(sid)) = (store.as_ref(), session_id.as_ref()) {
                if let Ok(guard) = store_arc.lock() {
                    let _ = guard.finish_session(sid, ExitStatus::Error.as_str(), &msg, &stats);
                }
            }
            if let Some(out_path) = &common.output {
                if let Ok(saved) = save_trajectory(
                    out_path,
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
