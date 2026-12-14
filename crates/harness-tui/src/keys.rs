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
    keymap::{self, Context, KeyAction},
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
    /// Switch to the next permission mode.
    CycleMode,
    /// Expand a host-supplied slash command and send the result as a prompt.
    Custom(String),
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
            handle_key(key, state, view)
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
                    if state.is_todo_row(mouse.row) {
                        state.toggle_todos();
                    } else if let Some(index) = view.entry_at(mouse.column, mouse.row) {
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
    if state.history_search().is_some() {
        state.update_history_search(|search, history| {
            for character in pasted.chars().take(256) {
                search.push(character, history);
            }
        });
        return;
    }
    if !state.input_mut().insert_str(pasted) {
        state
            .push_notice(NoticeLevel::Warning, "the pasted text was truncated: the prompt is full");
    }
    state.refresh_completion();
}

fn handle_key(key: KeyEvent, state: &mut AppState, view: &TranscriptView) -> Action {
    // Esc Esc clears the prompt: any other key in between disarms the first Esc.
    let escape_armed = state.escape_armed();
    state.set_escape_armed(false);
    let action = dispatch_key(key, state, view);
    if escape_armed && state.escape_armed() {
        // The second Esc in a row.
        state.set_escape_armed(false);
        state.input_mut().clear();
        state.history_mut().reset_navigation();
        state.refresh_completion();
    }
    action
}

fn dispatch_key(key: KeyEvent, state: &mut AppState, view: &TranscriptView) -> Action {
    let prompt_empty = state.input().is_empty();
    let find = |context| keymap::lookup(context, &key, prompt_empty);

    // The help overlay scrolls with the keys that otherwise scroll the transcript.
    if *state.overlay() == Overlay::Help && state.approval().is_none() {
        if let Some(action) = find(Context::Help).or_else(|| find(Context::Global)) {
            return perform(action, key, state, view);
        }
        state.set_overlay(Overlay::None);
        return Action::None;
    }
    // A history search owns the keyboard unless a modal is in front of it.
    let modal = state.approval().is_some() || *state.overlay() != Overlay::None;
    if !modal && state.history_search().is_some() {
        if let Some(action) = find(Context::Search).or_else(|| find(Context::Global)) {
            return perform(action, key, state, view);
        }
        if let KeyCode::Char(character) = key.code
            && !key
                .modifiers
                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER)
        {
            state.update_history_search(|search, history| search.push(character, history));
            return Action::None;
        }
        // Any other key takes the match and then does what it normally does.
        state.accept_history_search();
        state.dismiss_completion();
    }
    if let Some(action) = find(Context::Global) {
        return perform(action, key, state, view);
    }
    if let Some(modal) = state.approval() {
        let context =
            if modal.feedback().is_some() { Context::Feedback } else { Context::Approval };
        return match find(context) {
            Some(action) => perform(action, key, state, view),
            None => {
                type_into_feedback(key, state);
                Action::None
            }
        };
    }
    if matches!(state.overlay(), Overlay::Sessions(_)) {
        return match find(Context::Sessions) {
            Some(action) => perform(action, key, state, view),
            None => {
                if let (Overlay::Sessions(picker), KeyCode::Char(character)) =
                    (state.overlay_mut(), key.code)
                    && !key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
                {
                    picker.push_filter(character);
                }
                Action::None
            }
        };
    }
    if state.completion().is_some()
        && let Some(action) = find(Context::Completion)
    {
        return perform(action, key, state, view);
    }
    match find(Context::Prompt) {
        Some(action) => perform(action, key, state, view),
        None => {
            if let KeyCode::Char(character) = key.code
                && !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER)
            {
                if !state.input_mut().insert(character) {
                    state.push_notice(NoticeLevel::Warning, "the prompt is full");
                }
                state.refresh_completion();
            }
            Action::None
        }
    }
}

/// Typing into the approval modal's feedback line.
fn type_into_feedback(key: KeyEvent, state: &mut AppState) {
    let KeyCode::Char(character) = key.code else { return };
    if key.modifiers.contains(KeyModifiers::CONTROL) {
        return;
    }
    if let Some(feedback) = state.approval_mut().and_then(|modal| modal.feedback_mut()) {
        feedback.insert(character);
        // The modal shows one line: keep the cursor at the end.
        feedback.buffer_end();
    }
}

/// Carries out a bound key's action.
fn perform(
    action: KeyAction,
    key: KeyEvent,
    state: &mut AppState,
    view: &TranscriptView,
) -> Action {
    let page = view.page_height().saturating_sub(1).max(1);
    // Whether the prompt's text or cursor changed, so the completion popup must follow.
    let mut edited = false;
    match action {
        // --- anywhere ---
        KeyAction::Interrupt => {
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
        KeyAction::Suspend => return Action::Suspend,
        KeyAction::Redraw => return Action::Redraw,
        KeyAction::PageUp => state.scroll_mut().up(page),
        KeyAction::PageDown => state.scroll_mut().down(page),
        KeyAction::ScrollTop => state.scroll_mut().top(),
        KeyAction::ScrollBottom => state.scroll_mut().bottom(),
        KeyAction::ScrollLineUp => state.scroll_mut().up(1),
        KeyAction::ScrollLineDown => state.scroll_mut().down(1),
        KeyAction::PreviousPrompt => jump_to_prompt(state, view, false),
        KeyAction::NextPrompt => jump_to_prompt(state, view, true),

        // --- prompt ---
        KeyAction::Newline => {
            state.input_mut().insert('\n');
            edited = true;
        }
        KeyAction::Submit => {
            // A trailing backslash continues the prompt on a new line, for terminals
            // that cannot report Shift+Enter.
            let input = state.input();
            if input.value()[..input.cursor()].ends_with('\\') {
                state.input_mut().backspace();
                state.input_mut().insert('\n');
                edited = true;
            } else {
                return submit(state);
            }
        }
        KeyAction::Escape => {
            if state.run_state() == RunState::Running {
                return Action::Cancel;
            }
            // The first Esc on a draft only arms; `handle_key` clears on the second.
            if !state.input().is_empty() {
                state.set_escape_armed(true);
            }
        }
        KeyAction::DeleteOrQuit => {
            if state.input().is_empty() {
                return Action::Quit;
            }
            state.input_mut().delete();
            edited = true;
        }
        KeyAction::ToggleTools => state.toggle_tool_expansion(),
        KeyAction::ToggleThinking => state.toggle_thinking(),
        KeyAction::ToggleTasks => state.toggle_todos(),
        KeyAction::LineUp => {
            if !state.input_mut().up() {
                state.history_previous();
            }
        }
        KeyAction::LineDown => {
            if !state.input_mut().down() {
                state.history_next();
            }
        }
        KeyAction::HistoryPrevious => {
            state.history_previous();
        }
        KeyAction::HistoryNext => {
            state.history_next();
        }
        KeyAction::ShowHelp => state.set_overlay(Overlay::Help),
        KeyAction::CycleMode => return Action::CycleMode,
        KeyAction::SearchHistory => state.start_history_search(),

        // --- history search ---
        KeyAction::SearchOlder => {
            state.update_history_search(|search, history| {
                search.older(history);
            });
        }
        KeyAction::SearchNewer => {
            state.update_history_search(|search, history| {
                search.newer(history);
            });
        }
        KeyAction::SearchBackspace => {
            state.update_history_search(|search, history| search.pop(history));
        }
        KeyAction::SearchAccept => {
            state.accept_history_search();
            // The match is there to be edited or sent, not completed.
            state.dismiss_completion();
        }
        KeyAction::SearchCancel => state.cancel_history_search(),
        KeyAction::LineStart
        | KeyAction::LineEnd
        | KeyAction::WordLeft
        | KeyAction::WordRight
        | KeyAction::Left
        | KeyAction::Right
        | KeyAction::KillToLineEnd
        | KeyAction::KillToLineStart
        | KeyAction::KillWordBack
        | KeyAction::KillSubwordBack
        | KeyAction::KillWordForward
        | KeyAction::Yank
        | KeyAction::Backspace
        | KeyAction::Delete => {
            let input = state.input_mut();
            match action {
                KeyAction::LineStart => input.home(),
                KeyAction::LineEnd => input.end(),
                KeyAction::WordLeft => input.word_left(),
                KeyAction::WordRight => input.word_right(),
                KeyAction::Left => input.left(),
                KeyAction::Right => input.right(),
                KeyAction::KillToLineEnd => input.kill_to_line_end(),
                KeyAction::KillToLineStart => input.kill_to_line_start(),
                KeyAction::KillWordBack => input.kill_word_back(),
                KeyAction::KillSubwordBack => input.kill_subword_back(),
                KeyAction::KillWordForward => input.kill_word_forward(),
                KeyAction::Yank => input.yank(),
                KeyAction::Backspace => input.backspace(),
                _ => input.delete(),
            }
            edited = true;
        }

        // --- completion popup ---
        KeyAction::CompletionPrevious => {
            state.completion_mut().map(crate::Completion::select_previous);
        }
        KeyAction::CompletionNext => {
            state.completion_mut().map(crate::Completion::select_next);
        }
        KeyAction::CompletionInsert => {
            state.accept_completion();
            edited = true;
        }
        KeyAction::CompletionAccept => {
            // A command already typed in full runs as it stands: completing it would
            // only add a space and ask for a second Enter.
            let typed_in_full = state.completion().is_some_and(|popup| {
                popup.kind == crate::CompletionKind::Command
                    && popup.selected_item().is_some_and(|item| {
                        item.replacement.trim_end().eq_ignore_ascii_case(state.input().value())
                    })
            });
            if typed_in_full {
                state.dismiss_completion();
                return submit(state);
            }
            let runnable = state.accept_completion();
            return if runnable { submit(state) } else { Action::None };
        }
        KeyAction::CompletionDismiss => state.dismiss_completion(),

        // --- approval modal ---
        KeyAction::ApprovalPrevious => {
            state.approval_mut().map(crate::ApprovalModal::select_previous);
        }
        KeyAction::ApprovalNext => {
            state.approval_mut().map(crate::ApprovalModal::select_next);
        }
        KeyAction::ApprovalConfirm | KeyAction::FeedbackSend => {
            let choice = state.approval_mut().and_then(crate::ApprovalModal::confirm);
            return approve(choice, state);
        }
        KeyAction::ApprovalDeny => return approve(Some(ApprovalChoice::Deny), state),
        KeyAction::ApprovalAllowOnce => return approve(Some(ApprovalChoice::AllowOnce), state),
        KeyAction::ApprovalAllowSession => {
            return approve(Some(ApprovalChoice::AllowSession), state);
        }
        KeyAction::ApprovalDigit => {
            let index = match key.code {
                KeyCode::Char(digit @ '1'..='9') => digit as usize - '1' as usize,
                _ => return Action::None,
            };
            let choice = state.approval_mut().and_then(|modal| modal.choose(index));
            return approve(choice, state);
        }
        KeyAction::FeedbackBack => {
            let choice = state.approval_mut().and_then(crate::ApprovalModal::cancel);
            return approve(choice, state);
        }
        KeyAction::FeedbackBackspace
        | KeyAction::FeedbackLeft
        | KeyAction::FeedbackRight
        | KeyAction::FeedbackKillLine
        | KeyAction::FeedbackKillWord => {
            if let Some(feedback) = state.approval_mut().and_then(|modal| modal.feedback_mut()) {
                match action {
                    KeyAction::FeedbackBackspace => feedback.backspace(),
                    KeyAction::FeedbackLeft => feedback.left(),
                    KeyAction::FeedbackRight => feedback.right(),
                    KeyAction::FeedbackKillLine => feedback.kill_to_line_start(),
                    _ => feedback.kill_word_back(),
                }
            }
        }

        // --- session picker ---
        KeyAction::PickerClose => state.set_overlay(Overlay::None),
        KeyAction::PickerPrevious | KeyAction::PickerNext | KeyAction::PickerBackspace => {
            if let Overlay::Sessions(picker) = state.overlay_mut() {
                match action {
                    KeyAction::PickerPrevious => picker.select_previous(),
                    KeyAction::PickerNext => picker.select_next(),
                    _ => picker.pop_filter(),
                }
            }
        }
        KeyAction::PickerOpen => {
            let Overlay::Sessions(picker) = state.overlay() else { return Action::None };
            let selected = picker.selected_id();
            state.set_overlay(Overlay::None);
            if let Some(id) = selected.filter(|id| *id != state.session_id()) {
                return Action::OpenSession(id);
            }
        }

        // --- help overlay ---
        KeyAction::HelpUp => state.scroll_help(-1),
        KeyAction::HelpDown => state.scroll_help(1),
        KeyAction::HelpPageUp => state.scroll_help(-(page as isize)),
        KeyAction::HelpPageDown => state.scroll_help(page as isize),
        KeyAction::HelpClose => state.set_overlay(Overlay::None),
    }
    if edited {
        state.refresh_completion();
    }
    Action::None
}

/// Scrolls so the previous (or next) prompt the user sent is at the top of the
/// transcript. Past the last prompt, "next" returns to following the end.
fn jump_to_prompt(state: &mut AppState, view: &TranscriptView, forward: bool) {
    let offset = state.scroll().offset();
    let mut prompts = state
        .transcript()
        .iter()
        .enumerate()
        .filter(|(_, entry)| {
            matches!(entry, crate::TranscriptEntry::Message { role: harness_core::Role::User, .. })
        })
        .filter_map(|(index, _)| view.entry_top(index));
    let target = if forward {
        prompts.find(|top| *top > offset)
    } else {
        prompts.take_while(|top| *top < offset).last()
    };
    match target {
        Some(top) => state.scroll_mut().set_offset(top),
        None if forward => state.scroll_mut().bottom(),
        None => {}
    }
}

fn submit(state: &mut AppState) -> Action {
    match state.submit() {
        Submission::Nothing | Submission::Queued => Action::None,
        Submission::Run(prompt) => Action::Run(prompt),
        Submission::Command(command) => Action::Command(command),
        Submission::Custom(line) => Action::Custom(line),
    }
}

/// Hands a decision made in the approval modal to the shell.
fn approve(choice: Option<ApprovalChoice>, state: &mut AppState) -> Action {
    let Some(choice) = choice else { return Action::None };
    let session_id = state.session_id();
    match state.resolve_approval() {
        Some(request) => {
            Action::Approve(ApprovalResponse { session_id, call_id: request.call_id, choice })
        }
        None => Action::None,
    }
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
        assert_eq!(state.input().value(), "a", "one Esc never discards a draft");
        assert!(state.escape_armed());
        assert_eq!(key(&mut state, KeyCode::Esc), Action::None);
        assert!(state.input().is_empty(), "Esc Esc clears it");
        assert!(!state.escape_armed());
        assert_eq!(key(&mut state, KeyCode::Esc), Action::None, "nothing to clear, nothing armed");
        assert!(!state.escape_armed());

        // Any key between the two disarms the first.
        type_text(&mut state, "keep");
        key(&mut state, KeyCode::Esc);
        key(&mut state, KeyCode::Left);
        assert!(!state.escape_armed());
        key(&mut state, KeyCode::Esc);
        assert_eq!(state.input().value(), "keep");
        key(&mut state, KeyCode::Char('!'));
        key(&mut state, KeyCode::Esc);
        key(&mut state, KeyCode::Esc);
        assert!(state.input().is_empty());

        // With a popup open the first Esc closes it and does not count.
        type_text(&mut state, "/he");
        key(&mut state, KeyCode::Esc);
        assert!(state.completion().is_none() && !state.escape_armed());
        key(&mut state, KeyCode::Esc);
        assert_eq!(state.input().value(), "/he");
        key(&mut state, KeyCode::Esc);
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
    fn alt_arrows_jump_between_the_prompts_the_user_sent() {
        let (session, mut state, mut view) = setup();
        let mut sequence = 0;
        for turn in 0..4 {
            for (user, lines) in [(true, 1), (false, 12)] {
                sequence += 1;
                let text: String =
                    (0..lines).map(|line| format!("turn {turn} line {line}\n\n")).collect();
                let message =
                    if user { Message::user(text.trim()) } else { Message::assistant(text.trim()) };
                state.apply(Event::new(session.id, sequence, EventKind::Message(message)));
            }
        }
        let mut terminal = Terminal::new(TestBackend::new(40, 10)).unwrap();
        let mut top_row = |state: &mut AppState, view: &mut TranscriptView| {
            terminal.draw(|frame| view.draw(frame, frame.area(), state)).unwrap();
            let buffer = terminal.backend().buffer();
            // The last column is the scrollbar.
            (0..39).map(|column| buffer[(column, 0)].symbol()).collect::<String>().trim().to_owned()
        };
        top_row(&mut state, &mut view);
        assert!(state.scroll().is_following());

        let jump = |state: &mut AppState, view: &TranscriptView, code, modifiers| {
            handle_event(TerminalEvent::Key(KeyEvent::new(code, modifiers)), state, view)
        };
        for turn in (0..4).rev() {
            jump(&mut state, &view, KeyCode::Up, KeyModifiers::ALT);
            assert_eq!(top_row(&mut state, &mut view), format!("❯ turn {turn} line 0"));
            assert!(!state.scroll().is_following());
        }
        jump(&mut state, &view, KeyCode::Up, KeyModifiers::ALT);
        assert_eq!(state.scroll().offset(), 0, "nothing earlier: it stays at the first prompt");

        jump(&mut state, &view, KeyCode::Down, KeyModifiers::CONTROL);
        assert_eq!(top_row(&mut state, &mut view), "❯ turn 1 line 0");
        // From the middle of an answer, "previous" is the prompt that asked for it.
        state.scroll_mut().down(5);
        jump(&mut state, &view, KeyCode::Up, KeyModifiers::CONTROL);
        assert_eq!(top_row(&mut state, &mut view), "❯ turn 1 line 0");
        for _ in 0..3 {
            jump(&mut state, &view, KeyCode::Down, KeyModifiers::ALT);
            top_row(&mut state, &mut view);
        }
        assert!(state.scroll().is_following(), "past the last prompt it follows the end again");
        assert!(state.input().is_empty());

        // Before the first frame there is no layout to jump through: nothing happens.
        let (_, mut fresh, unseen) = setup();
        fresh.apply(Event::new(fresh.session_id(), 1, EventKind::Message(Message::user("hi"))));
        jump(&mut fresh, &unseen, KeyCode::Up, KeyModifiers::ALT);
        assert!(fresh.scroll().is_following());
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
    fn enter_runs_a_command_that_is_typed_in_full_even_if_it_takes_an_argument() {
        let (_, mut state, _) = setup();
        type_text(&mut state, "/export");
        assert!(state.completion().is_some());
        assert_eq!(
            key(&mut state, KeyCode::Enter),
            Action::Command(Command::Export(crate::ExportFormat::Markdown))
        );
        assert!(state.input().is_empty());

        // `/mode` is not completed to `/model`.
        type_text(&mut state, "/mode");
        assert_eq!(key(&mut state, KeyCode::Enter), Action::Command(Command::Mode(None)));
        type_text(&mut state, "/Model");
        assert_eq!(key(&mut state, KeyCode::Enter), Action::Command(Command::Model(None)));

        // A prefix is still completed first, and so is a different highlighted item.
        type_text(&mut state, "/exp");
        assert_eq!(key(&mut state, KeyCode::Enter), Action::None);
        assert_eq!(state.input().value(), "/export ");
        state.input_mut().clear();
        type_text(&mut state, "/mode");
        key(&mut state, KeyCode::Down);
        assert_eq!(key(&mut state, KeyCode::Enter), Action::None);
        assert_eq!(state.input().value(), "/model ");

        // Custom commands typed in full go to the host to expand.
        state.input_mut().clear();
        state.set_custom_commands(vec![("review".into(), "Review".into())]);
        type_text(&mut state, "/review");
        assert_eq!(key(&mut state, KeyCode::Enter), Action::Custom("/review".into()));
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
    fn help_opens_from_an_empty_prompt_scrolls_and_closes() {
        let (_, mut state, _) = setup();
        assert_eq!(press(&mut state, KeyCode::Char('?'), KeyModifiers::SHIFT), Action::None);
        assert_eq!(*state.overlay(), Overlay::Help);
        key(&mut state, KeyCode::Down);
        key(&mut state, KeyCode::PageDown);
        assert!(state.help_scroll() > 1, "the help scrolls instead of the transcript");
        key(&mut state, KeyCode::PageUp);
        key(&mut state, KeyCode::Up);
        assert_eq!(state.help_scroll(), 0);
        assert_eq!(*state.overlay(), Overlay::Help);
        key(&mut state, KeyCode::Esc);
        assert_eq!(*state.overlay(), Overlay::None);

        key(&mut state, KeyCode::F(1));
        assert_eq!(*state.overlay(), Overlay::Help);
        assert_eq!(ctrl(&mut state, 'l'), Action::Redraw, "global keys still work under it");
        key(&mut state, KeyCode::Char('q'));
        assert_eq!(*state.overlay(), Overlay::None);

        type_text(&mut state, "why?");
        assert_eq!(state.input().value(), "why?", "? is ordinary text in a draft");
        assert_eq!(*state.overlay(), Overlay::None);
        key(&mut state, KeyCode::F(1));
        assert_eq!(*state.overlay(), Overlay::Help, "F1 works with a draft");
    }

    fn searchable() -> AppState {
        let (_, mut state, _) = setup();
        state.set_history(PromptHistory::from_entries(
            ["fix the parser", "run cargo test", "/theme light", "cargo fmt --all"]
                .map(str::to_owned),
            10,
        ));
        state
    }

    #[test]
    fn ctrl_r_searches_history_and_enter_takes_the_match_without_sending() {
        let mut state = searchable();
        type_text(&mut state, "draft");
        assert_eq!(ctrl(&mut state, 'r'), Action::None);
        assert_eq!(state.history_search_preview(), Some("draft"), "nothing typed yet");
        type_text(&mut state, "cargo");
        assert_eq!(state.history_search_preview(), Some("cargo fmt --all"));
        assert_eq!(state.input().value(), "draft", "the draft is untouched while searching");
        ctrl(&mut state, 'r');
        assert_eq!(state.history_search_preview(), Some("run cargo test"));
        ctrl(&mut state, 'r');
        assert_eq!(state.history_search_preview(), Some("run cargo test"), "the oldest match");
        ctrl(&mut state, 's');
        assert_eq!(state.history_search_preview(), Some("cargo fmt --all"));
        key(&mut state, KeyCode::Backspace);
        ctrl(&mut state, 'h');
        assert_eq!(state.history_search().unwrap().query(), "car");

        assert_eq!(key(&mut state, KeyCode::Enter), Action::None, "Enter does not send");
        assert!(state.history_search().is_none());
        assert_eq!(state.input().value(), "cargo fmt --all");
        assert_eq!(state.run_state(), RunState::Idle);
        assert_eq!(key(&mut state, KeyCode::Enter), Action::Run("cargo fmt --all".into()));
    }

    #[test]
    fn a_history_search_can_be_cancelled_or_left_by_another_key() {
        for cancel in [
            (KeyCode::Esc, KeyModifiers::NONE),
            (KeyCode::Char('g'), KeyModifiers::CONTROL),
            (KeyCode::Char('c'), KeyModifiers::CONTROL),
        ] {
            let mut state = searchable();
            type_text(&mut state, "draft");
            ctrl(&mut state, 'r');
            type_text(&mut state, "parser");
            assert_eq!(press(&mut state, cancel.0, cancel.1), Action::None, "{cancel:?}");
            assert!(state.history_search().is_none());
            assert_eq!(state.input().value(), "draft", "cancelling keeps the draft");
            assert!(!state.escape_armed(), "the Esc that cancels does not arm a clear");
        }

        // A failed search keeps the draft even when accepted.
        let mut state = searchable();
        type_text(&mut state, "draft");
        ctrl(&mut state, 'r');
        type_text(&mut state, "zzz");
        assert!(state.history_search().unwrap().is_failing());
        key(&mut state, KeyCode::Tab);
        assert_eq!(state.input().value(), "draft");

        // An editing key accepts the match and then applies: here, End then typing.
        ctrl(&mut state, 'r');
        type_text(&mut state, "theme");
        ctrl(&mut state, 'a');
        assert!(state.history_search().is_none());
        assert_eq!((state.input().value(), state.input().cursor()), ("/theme light", 0));
        assert!(state.completion().is_none(), "a recalled command is not re-completed");

        // Scrolling keys work without leaving the search; pastes extend the query.
        ctrl(&mut state, 'r');
        state.scroll_mut().set_max_offset(50);
        key(&mut state, KeyCode::PageUp);
        assert!(state.history_search().is_some() && !state.scroll().is_following());
        handle_event(TerminalEvent::Paste("fmt".into()), &mut state, &TranscriptView::new());
        assert_eq!(state.history_search_preview(), Some("cargo fmt --all"));
        assert_eq!(state.input().value(), "/theme light");
        assert_eq!(ctrl(&mut state, 'l'), Action::Redraw);
        assert!(state.history_search().is_some());
    }

    #[test]
    fn shift_tab_asks_the_shell_to_cycle_the_permission_mode() {
        let (_, mut state, _) = setup();
        assert_eq!(press(&mut state, KeyCode::BackTab, KeyModifiers::SHIFT), Action::CycleMode);
        state.begin_run();
        assert_eq!(key(&mut state, KeyCode::BackTab), Action::CycleMode, "also during a run");
        type_text(&mut state, "/th");
        assert_eq!(key(&mut state, KeyCode::BackTab), Action::CycleMode);
        assert_eq!(state.input().value(), "/th", "the draft is untouched");
    }

    #[test]
    fn the_task_panel_toggles_with_a_key_or_a_click() {
        let (session, mut state, view) = setup();
        let call = ToolCall::new("todo_write", json!({}));
        let mut result = harness_core::ToolResult::success(call.id.clone(), "");
        result.structured =
            json!({"todos": [{"id": "a", "content": "Do it", "status": "pending"}]});
        state.apply(Event::new(session.id, 1, EventKind::ToolCallStarted(call)));
        state.apply(Event::new(session.id, 2, EventKind::ToolCallFinished(result)));
        assert!(!state.todos_collapsed());
        alt(&mut state, 't');
        assert!(state.todos_collapsed());
        assert!(state.input().is_empty(), "the key is not typed");

        state.set_todo_rows(6, 2);
        let click = |row| {
            TerminalEvent::Mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: 4,
                row,
                modifiers: KeyModifiers::NONE,
            })
        };
        handle_event(click(7), &mut state, &view);
        assert!(!state.todos_collapsed(), "a click on the panel toggles it");
        handle_event(click(5), &mut state, &view);
        handle_event(click(8), &mut state, &view);
        assert!(!state.todos_collapsed(), "clicks elsewhere do not");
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
