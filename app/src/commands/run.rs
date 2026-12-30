use std::io::{self, BufRead, Write};
use std::path::Path;
use std::sync::{Arc, Mutex};

use anyhow::{anyhow, Result};
use owo_colors::OwoColorize;

use crate::agent::{
    Agent, AgentConfig, CompositeEventSink, EventSink, ExitStatus, HumanInput, NoopHumanInput,
};
use crate::cli::RunArgs;
use crate::commands::resolve_db_path;
use crate::env::{Environment, NixEnvironment};
use crate::hooks::{CliEventSink, CliHumanInput, SqliteTrajectorySink};
use crate::model::{create_model, ModelConfig};
use crate::trajectory::{
    generate_session_id, load_trajectory_json, save_trajectory, LoadedTrajectory,
    SqliteTrajectoryStore,
};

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

pub async fn execute(args: RunArgs) -> Result<i32> {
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

    let human_input: Box<dyn HumanInput> = if args.human {
        Box::new(CliHumanInput)
    } else {
        Box::new(NoopHumanInput)
    };
    let mut agent = Agent::with_hooks(model, env, agent_cfg, human_input, sink);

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
                    let _ = guard.finish_session(sid, ExitStatus::Error.as_str(), &msg, &stats);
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
