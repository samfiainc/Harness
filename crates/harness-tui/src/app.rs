use std::io;

use anyhow::{Context, Result, anyhow};
use crossterm::{
    event::{
        DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
        Event as TerminalEvent, EventStream, KeyCode, KeyEvent, KeyEventKind, KeyModifiers,
        MouseEventKind,
    },
    execute,
    terminal::{EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode},
};
use futures::StreamExt;
use harness_core::Session;
use harness_runtime::{Agent, RunReport, RuntimeError};
use ratatui::{Terminal, backend::CrosstermBackend};
use tokio::sync::{broadcast::error::RecvError, mpsc};
use tokio_util::sync::CancellationToken;

use crate::{AppState, NoticeLevel, RunState, ui};

/// Runs an interactive session until the user quits.
///
/// The runtime remains the source of truth: history is loaded from its durable event log,
/// every prompt is executed by `Agent::run`, and cancellation is propagated through its token.
pub async fn run(agent: Agent, session: Session) -> Result<()> {
    let session_id = session.id;
    let history = agent
        .store()
        .events(session_id)
        .await
        .with_context(|| format!("load event history for session {session_id}"))?;
    let mut state = AppState::resume(&session, history);
    let mut session = Some(session);
    let mut runtime_events = agent.subscribe();
    let mut runtime_events_closed = false;
    let mut terminal_events = EventStream::new();
    let (completion_tx, mut completion_rx) = mpsc::unbounded_channel::<RunCompletion>();
    let mut active_run = None;
    let mut transcript_height = 1;

    let _terminal_guard = TerminalGuard::new()?;
    let backend = CrosstermBackend::new(io::stdout());
    let mut terminal = Terminal::new(backend).context("initialize terminal backend")?;
    terminal.clear().context("clear terminal")?;

    loop {
        terminal
            .draw(|frame| transcript_height = ui::draw(frame, &mut state))
            .context("draw terminal interface")?;

        tokio::select! {
            completion = completion_rx.recv() => {
                let completion = completion.ok_or_else(|| anyhow!("run completion channel closed"))?;
                state.sync_session(&completion.session);
                session = Some(completion.session);
                active_run = None;
                match completion.result {
                    Ok(_) | Err(RuntimeError::Cancelled) => {}
                    Err(error @ (RuntimeError::Store(_) | RuntimeError::InvalidState(_) | RuntimeError::Workspace(_))) => {
                        state.push_notice(NoticeLevel::Error, format!("run failed: {error}"));
                    }
                    Err(_) => {
                        // Provider and protocol failures are already represented by durable Error events.
                    }
                }
                state.complete_run();
            }
            event = runtime_events.recv(), if !runtime_events_closed => {
                match event {
                    Ok(event) => {
                        state.apply(event);
                    }
                    Err(RecvError::Lagged(count)) => {
                        match agent.store().events(session_id).await {
                            Ok(history) => {
                                state.replay(history);
                                state.push_notice(
                                    NoticeLevel::Warning,
                                    format!("display lagged by {count} events; reloaded durable history"),
                                );
                            }
                            Err(error) => state.push_notice(
                                NoticeLevel::Error,
                                format!("display lagged by {count} events and history reload failed: {error}"),
                            ),
                        }
                    }
                    Err(RecvError::Closed) => runtime_events_closed = true,
                }
            }
            event = terminal_events.next() => {
                let event = event.ok_or_else(|| anyhow!("terminal event stream ended"))?
                    .context("read terminal event")?;
                match handle_terminal_event(event, &mut state, transcript_height) {
                    Action::None => {}
                    Action::Submit => {
                        if active_run.is_none() && session.is_some() {
                            if let Some(prompt) = state.take_prompt() {
                                let run_session = session.take().expect("session checked above");
                                let cancellation = CancellationToken::new();
                                let run_cancellation = cancellation.clone();
                                let run_agent = agent.clone();
                                let run_completion = completion_tx.clone();
                                tokio::spawn(async move {
                                    let mut run_session = run_session;
                                    let result = run_agent
                                        .run(&mut run_session, prompt, run_cancellation)
                                        .await;
                                    let _ = run_completion.send(RunCompletion { session: run_session, result });
                                });
                                active_run = Some(ActiveRun { cancellation });
                            }
                        }
                    }
                    Action::Cancel => {
                        if let Some(active) = &active_run {
                            active.cancellation.cancel();
                            state.cancel();
                        } else {
                            // A restored interrupted run has no local task to cancel.
                            break;
                        }
                    }
                    Action::Quit => break,
                }
            }
        }
    }
    Ok(())
}

struct RunCompletion {
    session: Session,
    result: std::result::Result<RunReport, RuntimeError>,
}

struct ActiveRun {
    cancellation: CancellationToken,
}

impl Drop for ActiveRun {
    fn drop(&mut self) {
        self.cancellation.cancel();
    }
}

struct TerminalGuard;

impl TerminalGuard {
    fn new() -> Result<Self> {
        enable_raw_mode().context("enable terminal raw mode")?;
        if let Err(error) =
            execute!(io::stdout(), EnterAlternateScreen, EnableMouseCapture, EnableBracketedPaste)
        {
            let _ = disable_raw_mode();
            return Err(error).context("enter terminal alternate screen");
        }
        Ok(Self)
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
        let _ = execute!(
            io::stdout(),
            DisableBracketedPaste,
            DisableMouseCapture,
            LeaveAlternateScreen
        );
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Action {
    None,
    Submit,
    Cancel,
    Quit,
}

fn handle_terminal_event(event: TerminalEvent, state: &mut AppState, page_height: usize) -> Action {
    match event {
        TerminalEvent::Key(key)
            if matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) =>
        {
            handle_key(key, state, page_height)
        }
        TerminalEvent::Paste(text) => {
            let text = text.replace("\r\n", " ").replace(['\r', '\n'], " ");
            state.input_mut().insert_str(&text);
            Action::None
        }
        TerminalEvent::Mouse(mouse) => {
            match mouse.kind {
                MouseEventKind::ScrollUp => state.scroll_mut().up(3),
                MouseEventKind::ScrollDown => state.scroll_mut().down(3),
                _ => {}
            }
            Action::None
        }
        _ => Action::None,
    }
}

fn handle_key(key: KeyEvent, state: &mut AppState, page_height: usize) -> Action {
    if key.modifiers.contains(KeyModifiers::CONTROL) && matches!(key.code, KeyCode::Char('c')) {
        return match state.run_state() {
            RunState::Running => Action::Cancel,
            RunState::Cancelling | RunState::Idle => Action::Quit,
        };
    }
    match key.code {
        KeyCode::Enter => return Action::Submit,
        KeyCode::Esc if state.run_state() == RunState::Running => return Action::Cancel,
        KeyCode::Esc => state.input_mut().clear(),
        KeyCode::Up => state.scroll_mut().up(1),
        KeyCode::Down => state.scroll_mut().down(1),
        KeyCode::PageUp => state.scroll_mut().up(page_height),
        KeyCode::PageDown => state.scroll_mut().down(page_height),
        KeyCode::Home if key.modifiers.contains(KeyModifiers::CONTROL) => {
            state.scroll_mut().up(usize::MAX);
        }
        KeyCode::End if key.modifiers.contains(KeyModifiers::CONTROL) => {
            state.scroll_mut().bottom()
        }
        KeyCode::Home => state.input_mut().home(),
        KeyCode::End => state.input_mut().end(),
        KeyCode::Left => state.input_mut().left(),
        KeyCode::Right => state.input_mut().right(),
        KeyCode::Backspace => state.input_mut().backspace(),
        KeyCode::Delete => state.input_mut().delete(),
        KeyCode::Char(character)
            if !key
                .modifiers
                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER) =>
        {
            state.input_mut().insert(character);
        }
        _ => {}
    }
    Action::None
}

#[cfg(test)]
mod tests {
    use harness_core::Session;

    use super::*;

    #[test]
    fn keys_edit_input_and_page_transcript() {
        let session = Session::new("/workspace".into(), "mock");
        let mut state = AppState::new(&session);
        let character = KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE);
        assert_eq!(handle_key(character, &mut state, 10), Action::None);
        assert_eq!(state.input().value(), "x");
        assert_eq!(
            handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &mut state, 10),
            Action::Submit
        );
        handle_terminal_event(TerminalEvent::Paste("two\nlines".into()), &mut state, 10);
        assert_eq!(state.input().value(), "xtwo lines");
    }

    #[test]
    fn interrupt_cancels_first_and_force_quits_second() {
        let session = Session::new("/workspace".into(), "mock");
        let mut state = AppState::new(&session);
        state.begin_run();
        let interrupt = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
        assert_eq!(handle_key(interrupt, &mut state, 10), Action::Cancel);
        state.cancel();
        assert_eq!(handle_key(interrupt, &mut state, 10), Action::Quit);
    }
}
