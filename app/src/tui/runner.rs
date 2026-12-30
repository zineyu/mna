use std::io::{self, IsTerminal};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{anyhow, Result};
use crossterm::event::{
    self, DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
    Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseEventKind,
};
use crossterm::execute;
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use ratatui::backend::CrosstermBackend;
use ratatui::Terminal;
use tokio::sync::mpsc::{self, UnboundedReceiver};
use tokio::sync::watch;
use tokio::task::JoinHandle;

use crate::agent::{Agent, AgentEvent, AgentRunResult, ExitStatus};
use crate::cli::TuiArgs;
use crate::commands::{load_resume_target, resolve_db_path};
use crate::env::{EnvInfo, Environment, NixEnvironment};
use crate::events::persist_trajectory_event;
use crate::model::create_model;
use crate::trajectory::{
    generate_session_id, save_trajectory, LoadedTrajectory, SqliteTrajectoryStore,
};
use crate::tui::state::{NoticeKind, RunPhase, TuiState};
use crate::tui::ui;

const INPUT_POLL_MS: u64 = 50;
const SPINNER_TICK_MS: u64 = 100;

struct TerminalGuard;

impl TerminalGuard {
    fn enter() -> Result<Self> {
        enable_raw_mode()?;
        if let Err(err) = execute!(
            io::stdout(),
            EnterAlternateScreen,
            EnableMouseCapture,
            EnableBracketedPaste
        ) {
            let _ = disable_raw_mode();
            return Err(err.into());
        }

        let prev_hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            restore_terminal();
            prev_hook(info);
        }));

        Ok(Self)
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        restore_terminal();
    }
}

fn restore_terminal() {
    let _ = disable_raw_mode();
    let _ = execute!(
        io::stdout(),
        DisableBracketedPaste,
        DisableMouseCapture,
        LeaveAlternateScreen,
        crossterm::cursor::Show
    );
}

fn spawn_input_reader() -> (
    Arc<AtomicBool>,
    UnboundedReceiver<Event>,
    std::thread::JoinHandle<()>,
) {
    let stop = Arc::new(AtomicBool::new(false));
    let stop_flag = Arc::clone(&stop);
    let (tx, rx) = mpsc::unbounded_channel();

    let handle = std::thread::spawn(move || {
        while !stop_flag.load(Ordering::Relaxed) {
            match event::poll(Duration::from_millis(INPUT_POLL_MS)) {
                Ok(true) => match event::read() {
                    Ok(ev) => {
                        if tx.send(ev).is_err() {
                            break;
                        }
                    }
                    Err(_) => break,
                },
                Ok(false) => {}
                Err(_) => break,
            }
        }
    });

    (stop, rx, handle)
}

struct ActiveRun {
    handle: JoinHandle<(Agent, Result<AgentRunResult>)>,
    event_rx: UnboundedReceiver<AgentEvent>,
    cancel_tx: watch::Sender<bool>,
}

struct SessionCtx {
    agent: Option<Agent>,
    active: Option<ActiveRun>,
    store: Option<Arc<Mutex<SqliteTrajectoryStore>>>,
    session_id: Option<String>,
    session_task: Option<String>,
    has_run: bool,
    last_exit_status: Option<String>,
    env_info: EnvInfo,
    output_path: Option<PathBuf>,
}

impl SessionCtx {
    fn ensure_session(&mut self, task: &str, state: &mut TuiState) -> Result<()> {
        if self.session_task.is_none() && !task.is_empty() {
            self.session_task = Some(task.to_string());
        }
        if self.session_id.is_some() {
            return Ok(());
        }
        let Some(store_arc) = &self.store else {
            return Ok(());
        };
        let sid = generate_session_id();
        let guard = store_arc
            .lock()
            .map_err(|_| anyhow!("trajectory store mutex poisoned"))?;
        guard.create_session(&sid, task, &self.env_info.project_root, &self.env_info)?;
        self.session_id = Some(sid.clone());
        state.session_id = Some(sid);
        Ok(())
    }

    fn import_resumed(&mut self, resumed: &LoadedTrajectory, state: &mut TuiState) -> Result<()> {
        if let Some(agent) = self.agent.as_mut() {
            agent.messages.clone_from(&resumed.messages);
            agent.model.restore_stats(&resumed.model_stats);
        }
        self.session_task = Some(resumed.task.clone());
        self.last_exit_status = Some(resumed.exit_status.clone());
        self.has_run = !resumed.messages.is_empty();

        if let Some(store_arc) = &self.store {
            if let Some(sid) = &resumed.session_id {
                self.session_id = Some(sid.clone());
            } else {
                let sid = generate_session_id();
                let guard = store_arc
                    .lock()
                    .map_err(|_| anyhow!("trajectory store mutex poisoned"))?;
                guard.create_session(
                    &sid,
                    &resumed.task,
                    &self.env_info.project_root,
                    &self.env_info,
                )?;
                for (seq, msg) in resumed.messages.iter().enumerate() {
                    guard.append_message(&sid, seq, msg)?;
                }
                guard.update_stats(&sid, &resumed.model_stats)?;
                self.session_id = Some(sid);
            }
        }

        state.load_resumed(resumed);
        state.session_id.clone_from(&self.session_id);
        if resumed.exit_status == "Submitted" {
            state.phase = RunPhase::Finished(ExitStatus::Submitted);
        }
        Ok(())
    }

    fn start_turn(&mut self, prompt: Option<String>, state: &mut TuiState) -> Result<()> {
        if self.active.is_some() {
            return Ok(());
        }
        if let Some(ref text) = prompt {
            state.push_user_message(text);
        }
        let task_for_session = self
            .session_task
            .as_deref()
            .or(prompt.as_deref())
            .unwrap_or("")
            .to_string();
        self.ensure_session(&task_for_session, state)?;

        let Some(mut agent) = self.agent.take() else {
            return Err(anyhow!("agent instance is unavailable"));
        };
        let (event_tx, event_rx) = mpsc::unbounded_channel();
        let (cancel_tx, cancel_rx) = watch::channel(false);
        agent = agent.with_events(event_tx).with_cancel(cancel_rx);

        let handle = if self.has_run {
            let task = self.session_task.clone().unwrap_or_default();
            let messages = std::mem::take(&mut agent.messages);
            let model_stats = agent.model.stats();
            tokio::spawn(async move {
                let outcome = agent
                    .resume(&task, prompt.as_deref(), messages, &model_stats)
                    .await;
                (agent, outcome)
            })
        } else {
            let task = prompt.unwrap_or_default();
            self.has_run = true;
            tokio::spawn(async move {
                let outcome = agent.run(&task).await;
                (agent, outcome)
            })
        };

        self.active = Some(ActiveRun {
            handle,
            event_rx,
            cancel_tx,
        });
        state.phase = RunPhase::Running;
        state.status_hint = None;
        state.scroll_to_bottom();
        Ok(())
    }

    fn handle_agent_event(&self, event: &AgentEvent, state: &mut TuiState) {
        if let (Some(store), Some(sid)) = (&self.store, &self.session_id) {
            persist_trajectory_event(event, store, sid);
        }
        state.apply_agent_event(event);
    }

    fn finish_active(
        &mut self,
        agent: Agent,
        outcome: Result<AgentRunResult>,
        state: &mut TuiState,
    ) {
        let model_stats = agent.model.stats();
        state.stats = model_stats.clone();

        match outcome {
            Ok(res) => {
                self.last_exit_status = Some(res.exit_status.as_str().to_string());
                if let (Some(store), Some(sid)) = (&self.store, &self.session_id) {
                    if let Ok(guard) = store.lock() {
                        let _ = guard.finish_session(
                            sid,
                            res.exit_status.as_str(),
                            &res.result,
                            &model_stats,
                        );
                    }
                }
                state.phase = RunPhase::Finished(res.exit_status);
            }
            Err(err) => {
                let msg = format!("{err:#}");
                self.last_exit_status = Some(ExitStatus::Error.as_str().to_string());
                if let (Some(store), Some(sid)) = (&self.store, &self.session_id) {
                    if let Ok(guard) = store.lock() {
                        let _ = guard.finish_session(
                            sid,
                            ExitStatus::Error.as_str(),
                            &msg,
                            &model_stats,
                        );
                    }
                }
                state.push_notice(NoticeKind::Error, format!("Agent error: {msg}"));
                state.phase = RunPhase::Finished(ExitStatus::Error);
            }
        }

        state.status_hint = None;
        self.agent = Some(agent);
    }

    fn export_trajectory_if_requested(&self) {
        let Some(out_path) = &self.output_path else {
            return;
        };
        let Some(agent) = &self.agent else {
            return;
        };
        if agent.messages.is_empty() {
            return;
        }
        let status = self
            .last_exit_status
            .as_deref()
            .unwrap_or(ExitStatus::UserExited.as_str());
        match save_trajectory(
            out_path,
            &agent.messages,
            &agent.model.stats(),
            &self.env_info,
            status,
            "",
        ) {
            Ok(saved) => eprintln!("Saved trajectory to {}", saved.display()),
            Err(err) => eprintln!("warning: failed to save trajectory: {err:#}"),
        }
    }
}

pub async fn execute(args: TuiArgs) -> Result<i32> {
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        return Err(anyhow!(
            "TUI requires an interactive terminal (TTY); use `mini-nix-agent run --no-interactive` instead"
        ));
    }

    let common = &args.common;
    let model_cfg = common.to_model_config();
    let agent_cfg = common.to_agent_config();

    let env_impl = NixEnvironment::new(common.nix.to_config());
    env_impl.ensure_and_resolve(None)?;
    let env_info = env_impl.env_info();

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

    let mut state = TuiState::new(
        env_info.clone(),
        model_cfg.model_name.clone(),
        model_cfg.provider.clone(),
        agent_cfg.step_limit,
        agent_cfg.cost_limit,
    );

    if common.cost_limit > 0.0
        && common.input_cost_per_million == 0.0
        && common.output_cost_per_million == 0.0
    {
        state.push_notice(
            NoticeKind::Warning,
            format!(
                "--cost-limit is ${:.2} but token costs are 0; pass --input-cost-per-million/--output-cost-per-million to enforce cost limits",
                common.cost_limit
            ),
        );
    }

    let model = create_model(model_cfg)?;
    let agent = Agent::new(model, Box::new(env_impl), agent_cfg);

    let mut ctx = SessionCtx {
        agent: Some(agent),
        active: None,
        store,
        session_id: None,
        session_task: None,
        has_run: false,
        last_exit_status: None,
        env_info,
        output_path: common.output.clone(),
    };

    if let Some(r) = &resumed {
        ctx.import_resumed(r, &mut state)?;
    }

    let guard = TerminalGuard::enter()?;
    let mut terminal = Terminal::new(CrosstermBackend::new(io::stdout()))?;
    let (stop_input, mut term_rx, input_thread) = spawn_input_reader();

    if let Some(initial_task) = args.task {
        if let Err(err) = ctx.start_turn(Some(initial_task), &mut state) {
            state.push_notice(NoticeKind::Error, format!("Failed to start turn: {err:#}"));
        }
    }

    let loop_result = run_event_loop(&mut terminal, &mut term_rx, &mut ctx, &mut state).await;

    stop_input.store(true, Ordering::Relaxed);
    let _ = input_thread.join();
    drop(guard);

    ctx.export_trajectory_if_requested();
    loop_result?;
    Ok(0)
}

async fn run_event_loop(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    term_rx: &mut UnboundedReceiver<Event>,
    ctx: &mut SessionCtx,
    state: &mut TuiState,
) -> Result<()> {
    let mut spinner = tokio::time::interval(Duration::from_millis(SPINNER_TICK_MS));
    spinner.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    #[cfg(unix)]
    let mut sigterm =
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).ok();

    loop {
        terminal.draw(|frame| ui::render(frame, state))?;

        let (active_rx, active_handle) = match ctx.active.as_mut() {
            Some(active) => (Some(&mut active.event_rx), Some(&mut active.handle)),
            None => (None, None),
        };
        let is_busy = state.phase.is_busy();

        let next = tokio::select! {
            maybe_term = term_rx.recv() => LoopEvent::Term(maybe_term),
            maybe_ev = async {
                match active_rx {
                    Some(rx) => rx.recv().await,
                    None => std::future::pending().await,
                }
            } => LoopEvent::AgentEv(maybe_ev),
            join_res = async {
                match active_handle {
                    Some(handle) => handle.await,
                    None => std::future::pending().await,
                }
            } => LoopEvent::Join(join_res),
            () = async {
                if is_busy {
                    spinner.tick().await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => LoopEvent::Tick,
            () = wait_sigterm(
                #[cfg(unix)]
                sigterm.as_mut(),
            ) => LoopEvent::Sigterm,
        };

        let should_exit = match next {
            LoopEvent::Term(Some(ev)) => handle_terminal_event(ev, ctx, state),
            LoopEvent::Term(None) => true,
            LoopEvent::AgentEv(Some(ev)) => {
                ctx.handle_agent_event(&ev, state);
                false
            }
            LoopEvent::AgentEv(None) => false,
            LoopEvent::Join(join_res) => {
                if let Some(mut active) = ctx.active.take() {
                    while let Ok(ev) = active.event_rx.try_recv() {
                        ctx.handle_agent_event(&ev, state);
                    }
                }
                match join_res {
                    Ok((agent, outcome)) => ctx.finish_active(agent, outcome, state),
                    Err(err) => {
                        state.push_notice(NoticeKind::Error, format!("Agent task failed: {err}"));
                        state.phase = RunPhase::Finished(ExitStatus::Error);
                    }
                }
                false
            }
            LoopEvent::Tick => {
                state.tick_spinner();
                false
            }
            LoopEvent::Sigterm => {
                if let Some(active) = &ctx.active {
                    let _ = active.cancel_tx.send(true);
                }
                true
            }
        };

        if should_exit {
            break;
        }
    }

    Ok(())
}

enum LoopEvent {
    Term(Option<Event>),
    AgentEv(Option<AgentEvent>),
    Join(Result<(Agent, Result<AgentRunResult>), tokio::task::JoinError>),
    Tick,
    Sigterm,
}

#[cfg(unix)]
async fn wait_sigterm(sig: Option<&mut tokio::signal::unix::Signal>) {
    match sig {
        Some(s) => {
            s.recv().await;
        }
        None => std::future::pending::<()>().await,
    }
}

#[cfg(not(unix))]
async fn wait_sigterm() {
    std::future::pending::<()>().await;
}

fn handle_terminal_event(ev: Event, ctx: &mut SessionCtx, state: &mut TuiState) -> bool {
    match ev {
        Event::Key(key) if key.kind == KeyEventKind::Press => handle_key_event(key, ctx, state),
        Event::Paste(text) => {
            if !state.phase.is_busy() {
                state.input.insert_str(&text);
            }
            false
        }
        Event::Mouse(mouse) => {
            match mouse.kind {
                MouseEventKind::ScrollUp => state.scroll_up(3),
                MouseEventKind::ScrollDown => state.scroll_down(3),
                _ => {}
            }
            false
        }
        Event::Resize(_, _) | Event::Key(_) | Event::FocusGained | Event::FocusLost => false,
    }
}

fn handle_key_event(key: KeyEvent, ctx: &mut SessionCtx, state: &mut TuiState) -> bool {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    let shift = key.modifiers.contains(KeyModifiers::SHIFT);

    if ctrl && key.code == KeyCode::Char('c') {
        return handle_ctrl_c(ctx, state);
    }

    if key.code == KeyCode::Esc && state.phase == RunPhase::Running {
        trigger_cancel(ctx, state);
        return false;
    }

    if ctrl && key.code == KeyCode::Char('d') && !state.phase.is_busy() && state.input.is_empty() {
        return true;
    }

    if ctrl && key.code == KeyCode::Char('o') {
        state.toggle_collapse_outputs();
        return false;
    }

    if ctrl && key.code == KeyCode::Char('l') {
        state.scroll_to_bottom();
        return false;
    }

    match key.code {
        KeyCode::PageUp => {
            state.page_up();
            return false;
        }
        KeyCode::PageDown => {
            state.page_down();
            return false;
        }
        KeyCode::Up if state.phase.is_busy() || alt || state.input.is_empty() => {
            state.scroll_up(3);
            return false;
        }
        KeyCode::Down if state.phase.is_busy() || alt || state.input.is_empty() => {
            state.scroll_down(3);
            return false;
        }
        KeyCode::End if ctrl || state.phase.is_busy() || state.input.is_empty() => {
            state.scroll_to_bottom();
            return false;
        }
        _ => {}
    }

    if state.phase.is_busy() {
        return false;
    }

    handle_input_key(key, shift, ctrl, alt, ctx, state)
}

fn handle_ctrl_c(ctx: &mut SessionCtx, state: &mut TuiState) -> bool {
    match state.phase {
        RunPhase::Running => {
            trigger_cancel(ctx, state);
            false
        }
        RunPhase::Cancelling => {
            if let Some(active) = ctx.active.take() {
                active.handle.abort();
            }
            true
        }
        RunPhase::Idle | RunPhase::Finished(_) => true,
    }
}

fn trigger_cancel(ctx: &SessionCtx, state: &mut TuiState) {
    if let Some(active) = &ctx.active {
        let _ = active.cancel_tx.send(true);
        state.phase = RunPhase::Cancelling;
        state.status_hint = Some("Cancelling... press Ctrl+C again to force quit".to_string());
    }
}

fn handle_input_key(
    key: KeyEvent,
    shift: bool,
    ctrl: bool,
    alt: bool,
    ctx: &mut SessionCtx,
    state: &mut TuiState,
) -> bool {
    match key.code {
        KeyCode::Enter if shift || alt => {
            state.input.insert_char('\n');
        }
        KeyCode::Enter => {
            let text = state.input.take();
            let trimmed = text.trim();
            if !trimmed.is_empty() {
                return submit_text(trimmed, ctx, state);
            }
        }
        KeyCode::Backspace => state.input.backspace(),
        KeyCode::Delete => state.input.delete(),
        KeyCode::Left => state.input.move_left(),
        KeyCode::Right => state.input.move_right(),
        KeyCode::Home => state.input.move_home(),
        KeyCode::End => state.input.move_end(),
        KeyCode::Char('a') if ctrl => state.input.move_home(),
        KeyCode::Char('e') if ctrl => state.input.move_end(),
        KeyCode::Char('u') if ctrl => state.input.clear_before_cursor(),
        KeyCode::Char('w') if ctrl => state.input.delete_prev_word(),
        KeyCode::Char(c) if !ctrl && !alt => state.input.insert_char(c),
        _ => {}
    }
    false
}

fn submit_text(text: &str, ctx: &mut SessionCtx, state: &mut TuiState) -> bool {
    if text.starts_with('/') {
        return handle_slash_command(text, ctx, state);
    }
    if let Err(err) = ctx.start_turn(Some(text.to_string()), state) {
        state.push_notice(NoticeKind::Error, format!("Failed to start turn: {err:#}"));
    }
    false
}

fn handle_slash_command(cmd: &str, ctx: &mut SessionCtx, state: &mut TuiState) -> bool {
    match cmd {
        "/help" => {
            state.push_notice(
                NoticeKind::Info,
                "Slash commands:\n\
                 /help      Show this help\n\
                 /status    Show session, model, and Nix flake info\n\
                 /clear     Clear visible timeline (keeps conversation history)\n\
                 /continue  Resume an unfinished session without adding a message\n\
                 /quit      Exit the TUI (/exit also works)\n\n\
                 Keys: Enter send | Shift+Enter/Alt+Enter newline | PgUp/PgDn scroll |\n\
                 Ctrl+O fold outputs | Ctrl+L follow bottom | Ctrl+U clear line |\n\
                 Ctrl+W delete word | Esc cancel | Ctrl+C cancel/quit",
            );
        }
        "/status" => {
            let sid = state.session_id.as_deref().unwrap_or("(not yet created)");
            let proj_flake = if state.env_info.project_flake_uri.is_empty() {
                "none"
            } else {
                &state.env_info.project_flake_uri
            };
            state.push_notice(
                NoticeKind::Info,
                format!(
                    "Session: {sid}\nModel: {} ({})\nCalls: {} | Tokens: {}/{}/{} | Cost: ${:.4}\nProject: {}\nAgent flake: {}\nProject flake: {}\nPure: {}",
                    state.stats.model_name,
                    if state.stats.provider.is_empty() {
                        "auto"
                    } else {
                        &state.stats.provider
                    },
                    state.stats.n_calls,
                    state.stats.prompt_tokens,
                    state.stats.cached_tokens,
                    state.stats.completion_tokens,
                    state.stats.cost,
                    state.env_info.project_root,
                    state.env_info.agent_flake_nix,
                    proj_flake,
                    state.env_info.nix_pure
                ),
            );
        }
        "/clear" => {
            state.entries.clear();
            state.scroll_offset = 0;
            state.follow = true;
            state.push_notice(
                NoticeKind::Info,
                "Cleared display (conversation history preserved).",
            );
        }
        "/continue" => {
            if !ctx.has_run {
                state.push_notice(
                    NoticeKind::Info,
                    "No existing session to continue. Enter a task first.",
                );
            } else if ctx.last_exit_status.as_deref() == Some("Submitted") {
                state.push_notice(
                    NoticeKind::Info,
                    "Session is already Submitted. Type a follow-up message to continue.",
                );
            } else if let Err(err) = ctx.start_turn(None, state) {
                state.push_notice(NoticeKind::Error, format!("Failed to continue: {err:#}"));
            }
        }
        "/quit" | "/exit" => return true,
        other => {
            state.push_notice(
                NoticeKind::Warning,
                format!("Unknown command '{other}'. Type /help for available commands."),
            );
        }
    }
    state.scroll_to_bottom();
    false
}
