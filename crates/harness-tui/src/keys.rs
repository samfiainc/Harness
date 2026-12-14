//! Translates terminal events into state changes and [`Action`]s for the shell.
//!
//! This is a pure function of the event and the state, so every binding is unit-tested
//! without a terminal.

use crossterm::event::{
    Event as TerminalEvent, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton,
    MouseEventKind,
};
use harness_core::SessionId;

use crate::{
    AppState, ApprovalChoice, ApprovalResponse, Command, NoticeLevel, Overlay, RunState,
    Submission, TranscriptView,
};

/// Lines scrolled per mouse wheel notch.
const WHEEL_LINES: usize = 3;

/// Something the shell must do in response to input; everything else was handled by
/// mutating the state.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum Action {
    None,
    /// Start a run with this prompt (the state is already marked running).
    Run(String),
    Command(Command),
    /// Cancel the active run.
    Cancel,
    Quit,
    /// Deliver an approval decision.
    Approve(ApprovalResponse),
    /// Switch to another stored session.
    OpenSession(SessionId),
    /// Suspend the process to the shell (Ctrl+Z).
    Suspend,
    /// Clear and repaint the whole screen.
    Redraw,
}

pub(crate) fn handle_event(
    event: TerminalEvent,
    state: &mut AppState,
    view: &TranscriptView,
) -> Action {
    match event {
        TerminalEvent::Key(key)
            if matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) =>
        {
            handle_key(key, state, view.page_height())
        }
        TerminalEvent::Paste(pasted) => {
            paste(state, &pasted);
            Action::None
        }
        TerminalEvent::Mouse(mouse) => {
            match mouse.kind {
                MouseEventKind::ScrollUp => state.scroll_mut().up(WHEEL_LINES),
                MouseEventKind::ScrollDown => state.scroll_mut().down(WHEEL_LINES),
                MouseEventKind::Down(MouseButton::Left)
                    if state.approval().is_none() && *state.overlay() == Overlay::None =>
                {
                    if let Some(index) = view.entry_at(mouse.column, mouse.row) {
                        state.toggle_entry(index);
                    }
                }
                _ => {}
            }
            Action::None
        }
        _ => Action::None,
    }
}

fn paste(state: &mut AppState, pasted: &str) {
    if let Some(feedback) = state.approval_mut().and_then(|modal| modal.feedback_mut()) {
        feedback.insert_str(&pasted.replace(['\r', '\n'], " "));
        return;
    }
    if state.approval().is_some() {
        return;
    }
    if let Overlay::Sessions(picker) = state.overlay_mut() {
        for character in pasted.chars().take(64) {
            picker.push_filter(character);
        }
        return;
    }
    if *state.overlay() != Overlay::None {
        return;
    }
    if !state.input_mut().insert_str(pasted) {
        state
            .push_notice(NoticeLevel::Warning, "the pasted text was truncated: the prompt is full");
    }
    state.refresh_completion();
}

fn handle_key(key: KeyEvent, state: &mut AppState, page_height: usize) -> Action {
    let control = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    let shift = key.modifiers.contains(KeyModifiers::SHIFT);

    // Bindings that work everywhere, including under modals.
    match key.code {
        KeyCode::Char('c') if control => {
            return match state.run_state() {
                RunState::Running => Action::Cancel,
                RunState::Cancelling => Action::Quit,
                RunState::Idle if !state.input().is_empty() && state.approval().is_none() => {
                    state.input_mut().clear();
                    state.history_mut().reset_navigation();
                    state.dismiss_completion();
                    Action::None
                }
                RunState::Idle => Action::Quit,
            };
        }
        KeyCode::Char('z') if control => return Action::Suspend,
        KeyCode::Char('l') if control => return Action::Redraw,
        KeyCode::PageUp => {
            state.scroll_mut().up(page_height.saturating_sub(1).max(1));
            return Action::None;
        }
        KeyCode::PageDown => {
            state.scroll_mut().down(page_height.saturating_sub(1).max(1));
            return Action::None;
        }
        KeyCode::Home if control => {
            state.scroll_mut().top();
            return Action::None;
        }
        KeyCode::End if control => {
            state.scroll_mut().bottom();
            return Action::None;
        }
        KeyCode::Up if shift => {
            state.scroll_mut().up(1);
            return Action::None;
        }
        KeyCode::Down if shift => {
            state.scroll_mut().down(1);
            return Action::None;
        }
        _ => {}
    }

    if state.approval().is_some() {
        return approval_key(key, state);
    }
    match state.overlay() {
        Overlay::Help => {
            state.set_overlay(Overlay::None);
            return Action::None;
        }
        Overlay::Sessions(_) => return sessions_key(key, state),
        Overlay::None => {}
    }

    if state.completion().is_some() {
        match key.code {
            KeyCode::Up => {
                state.completion_mut().map(crate::Completion::select_previous);
                return Action::None;
            }
            KeyCode::Down => {
                state.completion_mut().map(crate::Completion::select_next);
                return Action::None;
            }
            KeyCode::Char('p') if control => {
                state.completion_mut().map(crate::Completion::select_previous);
                return Action::None;
            }
            KeyCode::Char('n') if control => {
                state.completion_mut().map(crate::Completion::select_next);
                return Action::None;
            }
            KeyCode::Tab => {
                state.accept_completion();
                state.refresh_completion();
                return Action::None;
            }
            KeyCode::Enter if !(shift || alt) => {
                let runnable = state.accept_completion();
                return if runnable { submit(state) } else { Action::None };
            }
            KeyCode::Esc => {
                state.dismiss_completion();
                return Action::None;
            }
            _ => {}
        }
    }

    let mut edited = true;
    match key.code {
        KeyCode::Enter if shift || alt => {
            state.input_mut().insert('\n');
        }
        KeyCode::Char('j') if control => {
            state.input_mut().insert('\n');
        }
        KeyCode::Enter => {
            // A trailing backslash continues the prompt on a new line, for terminals
            // that cannot report Shift+Enter.
            let input = state.input();
            if input.value()[..input.cursor()].ends_with('\\') {
                state.input_mut().backspace();
                state.input_mut().insert('\n');
            } else {
                return submit(state);
            }
        }
        KeyCode::Esc => {
            if state.run_state() == RunState::Running {
                return Action::Cancel;
            }
            state.input_mut().clear();
            state.history_mut().reset_navigation();
        }
        KeyCode::Char('d') if control => {
            if state.input().is_empty() {
                return Action::Quit;
            }
            state.input_mut().delete();
        }
        KeyCode::Char('o') if control => {
            state.toggle_tool_expansion();
            edited = false;
        }
        KeyCode::Char('t') if control => {
            state.toggle_thinking();
            edited = false;
        }
        KeyCode::Up => {
            if !state.input_mut().up() {
                state.history_previous();
            }
            edited = false;
        }
        KeyCode::Down => {
            if !state.input_mut().down() {
                state.history_next();
            }
            edited = false;
        }
        KeyCode::Char('p') if control => {
            state.history_previous();
            edited = false;
        }
        KeyCode::Char('n') if control => {
            state.history_next();
            edited = false;
        }
        KeyCode::Home if state.input().is_empty() => {
            state.scroll_mut().top();
            edited = false;
        }
        KeyCode::End if state.input().is_empty() => {
            state.scroll_mut().bottom();
            edited = false;
        }
        KeyCode::Home => state.input_mut().home(),
        KeyCode::End => state.input_mut().end(),
        KeyCode::Char('a') if control => state.input_mut().home(),
        KeyCode::Char('e') if control => state.input_mut().end(),
        KeyCode::Left if control || alt => state.input_mut().word_left(),
        KeyCode::Right if control || alt => state.input_mut().word_right(),
        KeyCode::Char('b') if alt => state.input_mut().word_left(),
        KeyCode::Char('f') if alt => state.input_mut().word_right(),
        KeyCode::Left => state.input_mut().left(),
        KeyCode::Right => state.input_mut().right(),
        KeyCode::Char('b') if control => state.input_mut().left(),
        KeyCode::Char('f') if control => state.input_mut().right(),
        KeyCode::Char('k') if control => state.input_mut().kill_to_line_end(),
        KeyCode::Char('u') if control => state.input_mut().kill_to_line_start(),
        KeyCode::Char('w') if control => state.input_mut().kill_word_back(),
        KeyCode::Char('y') if control => state.input_mut().yank(),
        KeyCode::Char('d') if alt => state.input_mut().kill_word_forward(),
        KeyCode::Backspace if alt || control => state.input_mut().kill_subword_back(),
        KeyCode::Char('h') if control => state.input_mut().backspace(),
        KeyCode::Backspace => state.input_mut().backspace(),
        KeyCode::Delete => state.input_mut().delete(),
        KeyCode::Char(character)
            if !key
                .modifiers
                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER) =>
        {
            if !state.input_mut().insert(character) {
                state.push_notice(NoticeLevel::Warning, "the prompt is full");
            }
        }
        _ => edited = false,
    }
    if edited {
        state.refresh_completion();
    }
    Action::None
}

fn submit(state: &mut AppState) -> Action {
    match state.submit() {
        Submission::Nothing | Submission::Queued => Action::None,
        Submission::Run(prompt) => Action::Run(prompt),
        Submission::Command(command) => Action::Command(command),
    }
}

fn approval_key(key: KeyEvent, state: &mut AppState) -> Action {
    let Some(modal) = state.approval_mut() else { return Action::None };
    let choice = if let Some(feedback) = modal.feedback_mut() {
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Enter => modal.confirm(),
            KeyCode::Esc => modal.cancel(),
            KeyCode::Backspace => {
                feedback.backspace();
                None
            }
            KeyCode::Left => {
                feedback.left();
                None
            }
            KeyCode::Right => {
                feedback.right();
                None
            }
            KeyCode::Char('u') if control => {
                feedback.kill_to_line_start();
                None
            }
            KeyCode::Char('w') if control => {
                feedback.kill_word_back();
                None
            }
            KeyCode::Char(character) if !control => {
                feedback.insert(character);
                // The modal shows one line: keep the cursor at the end.
                feedback.buffer_end();
                None
            }
            _ => None,
        }
    } else {
        match key.code {
            KeyCode::Up | KeyCode::Char('k') | KeyCode::BackTab => {
                modal.select_previous();
                None
            }
            KeyCode::Down | KeyCode::Char('j') | KeyCode::Tab => {
                modal.select_next();
                None
            }
            KeyCode::Enter => modal.confirm(),
            KeyCode::Esc | KeyCode::Char('n') => Some(ApprovalChoice::Deny),
            KeyCode::Char('y') => Some(ApprovalChoice::AllowOnce),
            KeyCode::Char('a') => Some(ApprovalChoice::AllowSession),
            KeyCode::Char(digit @ '1'..='4') => modal.choose(digit as usize - '1' as usize),
            _ => None,
        }
    };
    let Some(choice) = choice else { return Action::None };
    let session_id = state.session_id();
    match state.resolve_approval() {
        Some(request) => {
            Action::Approve(ApprovalResponse { session_id, call_id: request.call_id, choice })
        }
        None => Action::None,
    }
}

fn sessions_key(key: KeyEvent, state: &mut AppState) -> Action {
    let Overlay::Sessions(picker) = state.overlay_mut() else { return Action::None };
    match key.code {
        KeyCode::Esc => state.set_overlay(Overlay::None),
        KeyCode::Up => picker.select_previous(),
        KeyCode::Down | KeyCode::Tab => picker.select_next(),
        KeyCode::Backspace => picker.pop_filter(),
        KeyCode::Enter => {
            let selected = picker.selected_id();
            state.set_overlay(Overlay::None);
            if let Some(id) = selected.filter(|id| *id != state.session_id()) {
                return Action::OpenSession(id);
            }
        }
        KeyCode::Char(character)
            if !key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
        {
            picker.push_filter(character);
        }
        _ => {}
    }
    Action::None
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use crossterm::event::{MouseEvent, MouseEventKind};
    use harness_core::{Event, EventKind, Message, Session, ToolCall};
    use ratatui::{Terminal, backend::TestBackend};
    use serde_json::json;

    use super::*;
    use crate::{PromptHistory, SessionChoice, SessionPicker, ThemeName};

    fn setup() -> (Session, AppState, TranscriptView) {
        let session = Session::new("/workspace".into(), "mock");
        let state = AppState::new(&session);
        (session, state, TranscriptView::new())
    }

    fn press(state: &mut AppState, code: KeyCode, modifiers: KeyModifiers) -> Action {
        handle_event(
            TerminalEvent::Key(KeyEvent::new(code, modifiers)),
            state,
            &TranscriptView::new(),
        )
    }

    fn key(state: &mut AppState, code: KeyCode) -> Action {
        press(state, code, KeyModifiers::NONE)
    }

    fn ctrl(state: &mut AppState, character: char) -> Action {
        press(state, KeyCode::Char(character), KeyModifiers::CONTROL)
    }

    fn alt(state: &mut AppState, character: char) -> Action {
        press(state, KeyCode::Char(character), KeyModifiers::ALT)
    }

    fn type_text(state: &mut AppState, text: &str) {
        for character in text.chars() {
            let modifiers =
                if character.is_uppercase() { KeyModifiers::SHIFT } else { KeyModifiers::NONE };
            press(state, KeyCode::Char(character), modifiers);
        }
    }

    #[test]
    fn typing_and_enter_submit_a_prompt() {
        let (_, mut state, _) = setup();
        type_text(&mut state, "Hello 界");
        assert_eq!(state.input().value(), "Hello 界");
        assert_eq!(key(&mut state, KeyCode::Enter), Action::Run("Hello 界".into()));
        assert_eq!(state.run_state(), RunState::Running);
        assert_eq!(key(&mut state, KeyCode::Enter), Action::None, "empty input submits nothing");
        type_text(&mut state, "next");
        assert_eq!(key(&mut state, KeyCode::Enter), Action::None);
        assert_eq!(state.queued().collect::<Vec<_>>(), ["next"]);
    }

    #[test]
    fn every_newline_binding_inserts_a_line_break() {
        let (_, mut state, _) = setup();
        type_text(&mut state, "a");
        assert_eq!(press(&mut state, KeyCode::Enter, KeyModifiers::SHIFT), Action::None);
        type_text(&mut state, "b");
        press(&mut state, KeyCode::Enter, KeyModifiers::ALT);
        type_text(&mut state, "c");
        ctrl(&mut state, 'j');
        type_text(&mut state, "d\\");
        key(&mut state, KeyCode::Enter);
        type_text(&mut state, "e");
        assert_eq!(state.input().value(), "a\nb\nc\nd\ne");
        assert_eq!(key(&mut state, KeyCode::Enter), Action::Run("a\nb\nc\nd\ne".into()));
    }

    #[test]
    fn emacs_bindings_move_kill_and_yank() {
        let (_, mut state, _) = setup();
        type_text(&mut state, "alpha beta gamma");
        ctrl(&mut state, 'a');
        assert_eq!(state.input().cursor(), 0);
        alt(&mut state, 'f');
        assert_eq!(state.input().cursor(), 5);
        ctrl(&mut state, 'e');
        alt(&mut state, 'b');
        assert_eq!(&state.input().value()[state.input().cursor()..], "gamma");
        press(&mut state, KeyCode::Left, KeyModifiers::CONTROL);
        assert_eq!(&state.input().value()[state.input().cursor()..], "beta gamma");
        ctrl(&mut state, 'k');
        assert_eq!(state.input().value(), "alpha ");
        ctrl(&mut state, 'y');
        assert_eq!(state.input().value(), "alpha beta gamma");
        ctrl(&mut state, 'w');
        assert_eq!(state.input().value(), "alpha beta ");
        ctrl(&mut state, 'u');
        assert_eq!(state.input().value(), "");
        ctrl(&mut state, 'y');
        ctrl(&mut state, 'a');
        alt(&mut state, 'd');
        assert_eq!(state.input().value(), " beta ");
        ctrl(&mut state, 'e');
        press(&mut state, KeyCode::Backspace, KeyModifiers::ALT);
        assert_eq!(state.input().value(), " ");
        type_text(&mut state, "xy");
        ctrl(&mut state, 'b');
        ctrl(&mut state, 'h');
        ctrl(&mut state, 'f');
        key(&mut state, KeyCode::Left);
        key(&mut state, KeyCode::Delete);
        assert_eq!(state.input().value(), " ");
    }

    #[test]
    fn arrows_move_between_lines_then_fall_back_to_history() {
        let (_, mut state, _) = setup();
        state.set_history(PromptHistory::from_entries(["earlier".to_owned()], 10));
        type_text(&mut state, "one");
        ctrl(&mut state, 'j');
        type_text(&mut state, "two");
        key(&mut state, KeyCode::Up);
        assert_eq!(state.input().cursor_position().0, 0, "moves within the buffer first");
        key(&mut state, KeyCode::Up);
        assert_eq!(state.input().value(), "earlier");
        key(&mut state, KeyCode::Down);
        assert_eq!(state.input().value(), "one\ntwo", "the draft comes back");
        ctrl(&mut state, 'p');
        assert_eq!(state.input().value(), "earlier");
        ctrl(&mut state, 'n');
        assert_eq!(state.input().value(), "one\ntwo");
    }

    #[test]
    fn interrupt_cancels_first_and_force_quits_second() {
        let (_, mut state, _) = setup();
        type_text(&mut state, "draft");
        assert_eq!(ctrl(&mut state, 'c'), Action::None, "the first press clears the draft");
        assert!(state.input().is_empty());
        assert_eq!(ctrl(&mut state, 'c'), Action::Quit);

        state.begin_run();
        assert_eq!(ctrl(&mut state, 'c'), Action::Cancel);
        assert_eq!(key(&mut state, KeyCode::Esc), Action::Cancel);
        state.cancel();
        assert_eq!(ctrl(&mut state, 'c'), Action::Quit);
    }

    #[test]
    fn escape_and_ctrl_d_behave_by_context() {
        let (_, mut state, _) = setup();
        assert_eq!(ctrl(&mut state, 'd'), Action::Quit);
        type_text(&mut state, "ab");
        key(&mut state, KeyCode::Left);
        assert_eq!(ctrl(&mut state, 'd'), Action::None);
        assert_eq!(state.input().value(), "a");
        assert_eq!(key(&mut state, KeyCode::Esc), Action::None);
        assert!(state.input().is_empty());
        assert_eq!(ctrl(&mut state, 'z'), Action::Suspend);
        assert_eq!(ctrl(&mut state, 'l'), Action::Redraw);
    }

    #[test]
    fn scrolling_keys_and_wheel_move_the_transcript() {
        let (_, mut state, view) = setup();
        state.scroll_mut().set_max_offset(100);
        key(&mut state, KeyCode::PageUp);
        assert!(!state.scroll().is_following());
        let after_page = state.scroll().offset();
        assert!(after_page < 100);
        press(&mut state, KeyCode::Up, KeyModifiers::SHIFT);
        assert_eq!(state.scroll().offset(), after_page - 1);
        let wheel = |kind| {
            TerminalEvent::Mouse(MouseEvent {
                kind,
                column: 0,
                row: 0,
                modifiers: KeyModifiers::NONE,
            })
        };
        handle_event(wheel(MouseEventKind::ScrollUp), &mut state, &view);
        assert_eq!(state.scroll().offset(), after_page - 1 - WHEEL_LINES);
        handle_event(wheel(MouseEventKind::ScrollDown), &mut state, &view);
        key(&mut state, KeyCode::Home);
        assert_eq!(state.scroll().offset(), 0, "Home scrolls when the input is empty");
        key(&mut state, KeyCode::End);
        assert!(state.scroll().is_following());
        press(&mut state, KeyCode::Home, KeyModifiers::CONTROL);
        assert_eq!(state.scroll().offset(), 0);
        key(&mut state, KeyCode::PageDown);
        press(&mut state, KeyCode::End, KeyModifiers::CONTROL);
        assert!(state.scroll().is_following());

        type_text(&mut state, "text");
        key(&mut state, KeyCode::Home);
        assert_eq!(state.input().cursor(), 0, "Home edits when there is input");
        assert!(state.scroll().is_following());
    }

    #[test]
    fn slash_completion_navigates_accepts_and_runs() {
        let (_, mut state, _) = setup();
        type_text(&mut state, "/th");
        assert_eq!(state.completion().unwrap().items[0].label, "/theme [dark|light|no-color]");
        key(&mut state, KeyCode::Tab);
        assert_eq!(state.input().value(), "/theme ");
        type_text(&mut state, "light");
        assert_eq!(
            key(&mut state, KeyCode::Enter),
            Action::Command(Command::Theme(Some(ThemeName::Light)))
        );

        type_text(&mut state, "/c");
        key(&mut state, KeyCode::Down);
        key(&mut state, KeyCode::Down);
        key(&mut state, KeyCode::Up);
        ctrl(&mut state, 'n');
        assert_eq!(
            key(&mut state, KeyCode::Enter),
            Action::Command(Command::Cost),
            "Enter runs a complete command"
        );

        type_text(&mut state, "/he");
        assert_eq!(key(&mut state, KeyCode::Esc), Action::None);
        assert!(state.completion().is_none());
        assert_eq!(state.input().value(), "/he", "Escape closes the popup before clearing");
        assert_eq!(key(&mut state, KeyCode::Enter), Action::None);
        assert!(matches!(state.transcript().last(), Some(crate::TranscriptEntry::Notice { .. })));
    }

    #[test]
    fn file_completion_inserts_the_path_without_submitting() {
        let (_, mut state, _) = setup();
        state.set_files(Arc::new(vec!["src/app.rs".into(), "src/keys.rs".into()]));
        type_text(&mut state, "read @ke");
        assert_eq!(key(&mut state, KeyCode::Enter), Action::None);
        assert_eq!(state.input().value(), "read @src/keys.rs ");
        assert_eq!(state.run_state(), RunState::Idle);
    }

    #[test]
    fn paste_keeps_newlines_and_reports_truncation() {
        let (_, mut state, view) = setup();
        handle_event(TerminalEvent::Paste("two\r\nlines\ttabbed".into()), &mut state, &view);
        assert_eq!(state.input().value(), "two\nlines    tabbed");
        handle_event(TerminalEvent::Paste("x".repeat(crate::MAX_INPUT_BYTES)), &mut state, &view);
        assert!(state.input().value().len() <= crate::MAX_INPUT_BYTES);
        assert!(matches!(
            state.transcript().last(),
            Some(crate::TranscriptEntry::Notice { level: NoticeLevel::Warning, .. })
        ));
    }

    fn with_approval() -> (Session, AppState, ToolCall) {
        let (session, mut state, _) = setup();
        let call = ToolCall::new("run_command", json!({"command": "rm", "args": ["-rf", "build"]}));
        state.apply(Event::new(session.id, 1, EventKind::RunStarted { model: "mock".into() }));
        state.apply(Event::new(session.id, 2, EventKind::ToolCallStarted(call.clone())));
        state.apply(Event::new(
            session.id,
            3,
            EventKind::ApprovalRequested { call_id: call.id.clone(), reason: "destructive".into() },
        ));
        (session, state, call)
    }

    #[test]
    fn approval_shortcuts_produce_addressed_decisions() {
        for (code, expected) in [
            (KeyCode::Char('y'), ApprovalChoice::AllowOnce),
            (KeyCode::Char('a'), ApprovalChoice::AllowSession),
            (KeyCode::Char('n'), ApprovalChoice::Deny),
            (KeyCode::Esc, ApprovalChoice::Deny),
            (KeyCode::Char('2'), ApprovalChoice::AllowSession),
            (KeyCode::Enter, ApprovalChoice::AllowOnce),
        ] {
            let (session, mut state, call) = with_approval();
            let action = key(&mut state, code);
            assert_eq!(
                action,
                Action::Approve(ApprovalResponse {
                    session_id: session.id,
                    call_id: call.id,
                    choice: expected
                })
            );
            assert!(state.approval().is_none());
        }
    }

    #[test]
    fn the_approval_modal_captures_typing_and_collects_feedback() {
        let (_, mut state, call) = with_approval();
        type_text(&mut state, "x");
        assert!(state.input().is_empty(), "keys do not leak into the prompt");
        key(&mut state, KeyCode::Down);
        key(&mut state, KeyCode::Down);
        key(&mut state, KeyCode::Tab);
        assert_eq!(key(&mut state, KeyCode::Enter), Action::None, "feedback is requested first");
        assert_eq!(key(&mut state, KeyCode::Enter), Action::None, "empty feedback is not sent");
        type_text(&mut state, "keep buildd");
        key(&mut state, KeyCode::Backspace);
        handle_event(TerminalEvent::Paste(" please\n".into()), &mut state, &TranscriptView::new());
        let action = key(&mut state, KeyCode::Enter);
        let Action::Approve(response) = action else {
            panic!("expected a decision, got {action:?}")
        };
        assert_eq!(response.call_id, call.id);
        assert_eq!(response.choice, ApprovalChoice::DenyWithFeedback("keep build please".into()));

        let (_, mut state, _) = with_approval();
        key(&mut state, KeyCode::Char('4'));
        assert_eq!(key(&mut state, KeyCode::Esc), Action::None, "Escape first leaves feedback");
        assert!(state.approval().is_some());
        assert_eq!(ctrl(&mut state, 'c'), Action::Cancel, "Ctrl+C still interrupts the run");
    }

    #[test]
    fn overlays_capture_keys_until_closed() {
        let (_, mut state, _) = setup();
        state.set_overlay(Overlay::Help);
        assert_eq!(key(&mut state, KeyCode::Char('x')), Action::None);
        assert_eq!(*state.overlay(), Overlay::None);
        assert!(state.input().is_empty());

        let current = state.session_id();
        let other = SessionId::new();
        let choices = vec![
            SessionChoice { id: current, title: "Current".into(), detail: String::new() },
            SessionChoice { id: other, title: "Other work".into(), detail: String::new() },
        ];
        state.set_overlay(Overlay::Sessions(SessionPicker::new(choices.clone())));
        assert_eq!(key(&mut state, KeyCode::Enter), Action::None, "the current session is a no-op");
        state.set_overlay(Overlay::Sessions(SessionPicker::new(choices.clone())));
        type_text(&mut state, "othx");
        key(&mut state, KeyCode::Backspace);
        assert_eq!(key(&mut state, KeyCode::Enter), Action::OpenSession(other));
        state.set_overlay(Overlay::Sessions(SessionPicker::new(choices)));
        key(&mut state, KeyCode::Down);
        key(&mut state, KeyCode::Up);
        key(&mut state, KeyCode::Esc);
        assert_eq!(*state.overlay(), Overlay::None);
    }

    #[test]
    fn view_toggles_and_clicks_expand_tool_cards() {
        let (session, mut state, mut view) = setup();
        let call = ToolCall::new("read_file", json!({"path": "a"}));
        state.apply(Event::new(session.id, 1, EventKind::Message(Message::user("hi"))));
        state.apply(Event::new(session.id, 2, EventKind::ToolCallStarted(call.clone())));
        ctrl(&mut state, 'o');
        ctrl(&mut state, 't');
        assert!(state.expands_tools() && state.shows_thinking());

        let mut terminal = Terminal::new(TestBackend::new(40, 10)).unwrap();
        terminal.draw(|frame| view.draw(frame, frame.area(), &mut state)).unwrap();
        let click = |row| {
            TerminalEvent::Mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: 3,
                row,
                modifiers: KeyModifiers::NONE,
            })
        };
        handle_event(click(0), &mut state, &view);
        assert!(!state.tool(&call.id).unwrap().expanded, "clicking a message does nothing");
        handle_event(click(2), &mut state, &view);
        assert!(state.tool(&call.id).unwrap().expanded);
        handle_event(TerminalEvent::Resize(10, 10), &mut state, &view);
        handle_event(
            TerminalEvent::Key(KeyEvent::new_with_kind(
                KeyCode::Char('q'),
                KeyModifiers::NONE,
                KeyEventKind::Release,
            )),
            &mut state,
            &view,
        );
        assert!(state.input().is_empty(), "key releases are ignored");
    }
}
