use std::io::{self, IsTerminal};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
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
use tokio::task::JoinHandle;

use crate::agent::{AgentEngine, ResumeTarget, SessionController, ToolRegistry, TurnOutcome};
use crate::cli::TuiArgs;
use crate::commands::resolve_db_path;
use crate::core::{
    default_cost_rates, CancellationToken, MemorySessionStore, RuntimeEvent, SessionStatus,
    SessionStore,
};
use crate::env::{Environment, NixEnvironment};
use crate::model::create_model;
use crate::store::{export_session_json, import_session_json, SqliteStore};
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
    handle: JoinHandle<(SessionController, Result<TurnOutcome>)>,
    event_rx: UnboundedReceiver<RuntimeEvent>,
    cancel: CancellationToken,
}

struct SessionCtx {
    controller: Option<SessionController>,
    active: Option<ActiveRun>,
    output_path: Option<PathBuf>,
}

impl SessionCtx {
    fn has_session(&self) -> bool {
        self.controller
            .as_ref()
            .and_then(SessionController::session)
            .is_some()
    }

    fn last_status(&self) -> Option<SessionStatus> {
        self.controller
            .as_ref()
            .and_then(SessionController::session)
            .map(|r| r.status)
    }

    fn start_turn(&mut self, prompt: Option<String>, state: &mut TuiState) -> Result<()> {
        if self.active.is_some() {
            return Ok(());
        }
        if let Some(ref text) = prompt {
            state.push_user_message(text);
        }

        let Some(mut controller) = self.controller.take() else {
            return Err(anyhow!("session controller is unavailable"));
        };
        let (event_tx, event_rx) = mpsc::unbounded_channel();
        let cancel = CancellationToken::new();
        let cancel_clone = cancel.clone();

        let handle = tokio::spawn(async move {
            let outcome = controller
                .run_turn(prompt.as_deref(), Some(event_tx), cancel_clone)
                .await;
            (controller, outcome)
        });

        self.active = Some(ActiveRun {
            handle,
            event_rx,
            cancel,
        });
        state.phase = RunPhase::Running;
        state.status_hint = None;
        state.scroll_to_bottom();
        Ok(())
    }

    fn finish_active(
        &mut self,
        controller: SessionController,
        outcome: Result<TurnOutcome>,
        state: &mut TuiState,
    ) {
        if let Some(record) = controller.session() {
            state.session_id = Some(record.id.clone());
            state.stats = record.metrics.clone();
        }
        match outcome {
            Ok(res) => {
                state.phase = RunPhase::Finished(res.status);
            }
            Err(err) => {
                let msg = format!("{err:#}");
                state.push_notice(NoticeKind::Error, format!("Agent error: {msg}"));
                state.phase = RunPhase::Finished(SessionStatus::Error);
            }
        }
        state.status_hint = None;
        self.controller = Some(controller);
    }

    fn export_session_if_requested(&self) {
        let Some(out_path) = &self.output_path else {
            return;
        };
        let Some(record) = self
            .controller
            .as_ref()
            .and_then(SessionController::session)
        else {
            return;
        };
        if record.messages.is_empty() {
            return;
        }
        match export_session_json(out_path, record) {
            Ok(saved) => eprintln!("Saved session to {}", saved.display()),
            Err(err) => eprintln!("warning: failed to export session: {err:#}"),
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
    let env_info = env_impl.env_snapshot();
    let env: Arc<dyn Environment> = Arc::new(env_impl);

    let store: Arc<dyn SessionStore> = if common.no_db {
        Arc::new(MemorySessionStore::new())
    } else {
        let db_path = resolve_db_path(common.db.clone(), common.nix.agent_dir.as_deref());
        Arc::new(SqliteStore::open(&db_path)?)
    };

    let mut state = TuiState::new(
        env_info,
        model_cfg.model_name.clone(),
        model_cfg.provider.clone(),
        agent_cfg.turn_budget.max_steps,
        agent_cfg.session_budget.max_cost_usd.unwrap_or(0.0),
    );

    if agent_cfg.session_budget.max_cost_usd.is_some()
        && agent_cfg.cost_rates.is_none()
        && default_cost_rates(&model_cfg.model_name).is_none()
    {
        state.push_notice(
            NoticeKind::Warning,
            format!(
                "--cost-limit is ${:.2} but model '{}' has no default pricing; pass --input-cost-per-million/--output-cost-per-million to enforce cost limits",
                common.cost_limit, model_cfg.model_name
            ),
        );
    }

    let model = create_model(model_cfg)?;
    let engine = AgentEngine::new(model, env, ToolRegistry::with_builtins(), agent_cfg);
    let mut controller = SessionController::new(engine, store);

    if let Some(target_raw) = common.resume.as_deref() {
        let target = ResumeTarget::parse(target_raw);
        let record = controller
            .load_resumed(&target, import_session_json)
            .await?;
        state.load_resumed(record);
        if record.status == SessionStatus::Submitted {
            state.phase = RunPhase::Finished(SessionStatus::Submitted);
        }
    }

    let mut ctx = SessionCtx {
        controller: Some(controller),
        active: None,
        output_path: common.output.clone(),
    };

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

    ctx.export_session_if_requested();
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
            } => LoopEvent::Join(Box::new(join_res)),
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
                state.apply_event(&ev);
                false
            }
            LoopEvent::AgentEv(None) => false,
            LoopEvent::Join(join_res) => {
                if let Some(mut active) = ctx.active.take() {
                    while let Ok(ev) = active.event_rx.try_recv() {
                        state.apply_event(&ev);
                    }
                }
                match *join_res {
                    Ok((controller, outcome)) => ctx.finish_active(controller, outcome, state),
                    Err(err) => {
                        state.push_notice(NoticeKind::Error, format!("Agent task failed: {err}"));
                        state.phase = RunPhase::Finished(SessionStatus::Error);
                    }
                }
                false
            }
            LoopEvent::Tick => {
                state.tick_spinner();
                false
            }
            LoopEvent::Sigterm => {
                if let Some(mut active) = ctx.active.take() {
                    active.cancel.cancel();
                    if let Ok(Ok((controller, outcome))) =
                        tokio::time::timeout(Duration::from_secs(2), &mut active.handle).await
                    {
                        ctx.finish_active(controller, outcome, state);
                    }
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
    AgentEv(Option<RuntimeEvent>),
    Join(Box<Result<(SessionController, Result<TurnOutcome>), tokio::task::JoinError>>),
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
        active.cancel.cancel();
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
                    state.stats.cost_usd,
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
            if !ctx.has_session() {
                state.push_notice(
                    NoticeKind::Info,
                    "No existing session to continue. Enter a task first.",
                );
            } else if ctx.last_status() == Some(SessionStatus::Submitted) {
                state.push_notice(
                    NoticeKind::Info,
                    "Session is already submitted. Type a follow-up message to continue.",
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
