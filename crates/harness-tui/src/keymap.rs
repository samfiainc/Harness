//! The key table: every binding the interface responds to, in one place.
//!
//! [`crate::keys`] dispatches through [`lookup`], and the help overlay is generated from
//! the same [`BINDINGS`] by [`help_sections`], so what the help says and what the keys do
//! cannot drift apart.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

/// Which modifier keys a [`Chord`] requires.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Mods {
    /// Matches whatever modifiers are held.
    Any,
    /// No modifier at all.
    Bare,
    /// Neither Ctrl, Alt nor Super. Shift is allowed: it only selects the character.
    Plain,
    Ctrl,
    Alt,
    Shift,
}

/// One key press: a key and the modifiers it needs.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Chord {
    pub mods: Mods,
    pub code: KeyCode,
}

const fn any(code: KeyCode) -> Chord {
    Chord { mods: Mods::Any, code }
}

const fn bare(code: KeyCode) -> Chord {
    Chord { mods: Mods::Bare, code }
}

const fn plain(character: char) -> Chord {
    Chord { mods: Mods::Plain, code: KeyCode::Char(character) }
}

const fn ctrl(character: char) -> Chord {
    Chord { mods: Mods::Ctrl, code: KeyCode::Char(character) }
}

const fn alt(character: char) -> Chord {
    Chord { mods: Mods::Alt, code: KeyCode::Char(character) }
}

const fn ctrl_key(code: KeyCode) -> Chord {
    Chord { mods: Mods::Ctrl, code }
}

const fn alt_key(code: KeyCode) -> Chord {
    Chord { mods: Mods::Alt, code }
}

const fn shift_key(code: KeyCode) -> Chord {
    Chord { mods: Mods::Shift, code }
}

impl Chord {
    /// Whether a key press satisfies this chord.
    #[must_use]
    pub(crate) fn matches(self, key: &KeyEvent) -> bool {
        if key.code != self.code {
            return false;
        }
        let held = key.modifiers;
        match self.mods {
            Mods::Any => true,
            Mods::Bare => !held.intersects(
                KeyModifiers::CONTROL
                    | KeyModifiers::ALT
                    | KeyModifiers::SHIFT
                    | KeyModifiers::SUPER,
            ),
            Mods::Plain => {
                !held.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER)
            }
            Mods::Ctrl => held.contains(KeyModifiers::CONTROL),
            Mods::Alt => held.contains(KeyModifiers::ALT),
            Mods::Shift => held.contains(KeyModifiers::SHIFT),
        }
    }

    /// A key press that satisfies this chord.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn example(self) -> KeyEvent {
        let modifiers = match self.mods {
            Mods::Any | Mods::Bare | Mods::Plain => KeyModifiers::NONE,
            Mods::Ctrl => KeyModifiers::CONTROL,
            Mods::Alt => KeyModifiers::ALT,
            Mods::Shift => KeyModifiers::SHIFT,
        };
        KeyEvent::new(self.code, modifiers)
    }

    /// How the chord is written in the help overlay: `Ctrl+C`, `Shift+Enter`, `PageUp`.
    #[must_use]
    pub(crate) fn label(self) -> String {
        let key = match self.code {
            KeyCode::Char(' ') => "Space".to_owned(),
            KeyCode::Char(character) if self.mods == Mods::Plain || self.mods == Mods::Bare => {
                character.to_string()
            }
            KeyCode::Char(character) => character.to_uppercase().collect(),
            KeyCode::Enter => "Enter".to_owned(),
            KeyCode::Esc => "Esc".to_owned(),
            KeyCode::Tab => "Tab".to_owned(),
            // Terminals report Shift+Tab as its own key.
            KeyCode::BackTab => return "Shift+Tab".to_owned(),
            KeyCode::Backspace => "Backspace".to_owned(),
            KeyCode::Delete => "Delete".to_owned(),
            KeyCode::Up => "Up".to_owned(),
            KeyCode::Down => "Down".to_owned(),
            KeyCode::Left => "Left".to_owned(),
            KeyCode::Right => "Right".to_owned(),
            KeyCode::Home => "Home".to_owned(),
            KeyCode::End => "End".to_owned(),
            KeyCode::PageUp => "PageUp".to_owned(),
            KeyCode::PageDown => "PageDown".to_owned(),
            KeyCode::F(number) => format!("F{number}"),
            other => format!("{other:?}"),
        };
        match self.mods {
            Mods::Any | Mods::Bare | Mods::Plain => key,
            Mods::Ctrl => format!("Ctrl+{key}"),
            Mods::Alt => format!("Alt+{key}"),
            Mods::Shift => format!("Shift+{key}"),
        }
    }
}

/// Where a binding applies. A key is looked up in the context that currently owns input.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Context {
    /// Works everywhere, including under modals.
    Global,
    /// The prompt editor.
    Prompt,
    /// An open completion popup (keys it does not bind fall through to the prompt).
    Completion,
    /// A reverse history search (other keys accept the match and then act normally).
    Search,
    /// The approval modal's list of choices.
    Approval,
    /// The approval modal's feedback line.
    Feedback,
    /// The session picker.
    Sessions,
    /// The help overlay.
    Help,
}

impl Context {
    /// Contexts in the order the help overlay lists them.
    pub(crate) const ALL: [Self; 8] = [
        Self::Prompt,
        Self::Completion,
        Self::Search,
        Self::Global,
        Self::Approval,
        Self::Feedback,
        Self::Sessions,
        Self::Help,
    ];

    #[must_use]
    pub(crate) const fn title(self) -> &'static str {
        match self {
            Self::Global => "Anywhere",
            Self::Prompt => "Prompt",
            Self::Completion => "Completion popup",
            Self::Search => "History search",
            Self::Approval => "Approval",
            Self::Feedback => "Approval feedback",
            Self::Sessions => "Session picker",
            Self::Help => "This help",
        }
    }
}

/// A condition on the state, beyond the context, for a binding to apply.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum When {
    Always,
    /// Only while the prompt is empty (otherwise the key edits the prompt).
    PromptEmpty,
}

/// What a bound key does. [`crate::keys`] gives each one its behaviour.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum KeyAction {
    // Global.
    Interrupt,
    Suspend,
    Redraw,
    PageUp,
    PageDown,
    ScrollTop,
    ScrollBottom,
    ScrollLineUp,
    ScrollLineDown,
    PreviousPrompt,
    NextPrompt,
    // Prompt.
    Newline,
    Submit,
    Escape,
    DeleteOrQuit,
    ToggleTools,
    ToggleThinking,
    LineUp,
    LineDown,
    HistoryPrevious,
    HistoryNext,
    LineStart,
    LineEnd,
    WordLeft,
    WordRight,
    Left,
    Right,
    KillToLineEnd,
    KillToLineStart,
    KillWordBack,
    KillSubwordBack,
    KillWordForward,
    Yank,
    Backspace,
    Delete,
    ShowHelp,
    CycleMode,
    ToggleTasks,
    SearchHistory,
    // History search.
    SearchOlder,
    SearchNewer,
    SearchAccept,
    SearchCancel,
    SearchBackspace,
    // Completion popup.
    CompletionPrevious,
    CompletionNext,
    CompletionInsert,
    CompletionAccept,
    CompletionDismiss,
    // Approval modal.
    ApprovalPrevious,
    ApprovalNext,
    ApprovalConfirm,
    ApprovalDeny,
    ApprovalAllowOnce,
    ApprovalAllowSession,
    /// Choose the option numbered by the key that was pressed.
    ApprovalDigit,
    // Approval feedback line.
    FeedbackSend,
    FeedbackBack,
    FeedbackBackspace,
    FeedbackLeft,
    FeedbackRight,
    FeedbackKillLine,
    FeedbackKillWord,
    // Session picker.
    PickerClose,
    PickerPrevious,
    PickerNext,
    PickerBackspace,
    PickerOpen,
    // Help overlay.
    HelpUp,
    HelpDown,
    HelpPageUp,
    HelpPageDown,
    HelpClose,
}

/// One row of the key table.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Binding {
    pub context: Context,
    pub chords: &'static [Chord],
    pub when: When,
    pub action: KeyAction,
    /// What the keys do, as shown in the help overlay.
    pub help: &'static str,
}

const fn bind(
    context: Context,
    chords: &'static [Chord],
    action: KeyAction,
    help: &'static str,
) -> Binding {
    Binding { context, chords, when: When::Always, action, help }
}

const fn bind_when(
    context: Context,
    chords: &'static [Chord],
    when: When,
    action: KeyAction,
    help: &'static str,
) -> Binding {
    Binding { context, chords, when, action, help }
}

use Context::{Approval, Completion, Feedback, Global, Help, Prompt, Search, Sessions};
use KeyCode::{
    BackTab, Backspace, Delete, Down, End, Enter, Esc, Home, Left, PageDown, PageUp, Right, Tab, Up,
};

/// Every key binding. Within a context the first matching row wins, so more specific
/// chords (`Ctrl+Left`) come before the general ones (`Left`).
pub(crate) const BINDINGS: &[Binding] = &[
    // --- anywhere ---------------------------------------------------------------------
    bind(
        Global,
        &[ctrl('c')],
        KeyAction::Interrupt,
        "interrupt the run; clear the prompt; press again to quit",
    ),
    bind(Global, &[ctrl('z')], KeyAction::Suspend, "suspend to the shell (fg to return)"),
    bind(Global, &[ctrl('l')], KeyAction::Redraw, "redraw the screen"),
    bind(Global, &[any(PageUp)], KeyAction::PageUp, "scroll the transcript up a page"),
    bind(Global, &[any(PageDown)], KeyAction::PageDown, "scroll the transcript down a page"),
    bind(Global, &[ctrl_key(Home)], KeyAction::ScrollTop, "jump to the top of the transcript"),
    bind(Global, &[ctrl_key(End)], KeyAction::ScrollBottom, "follow the end of the transcript"),
    bind(
        Global,
        &[alt_key(Up), ctrl_key(Up)],
        KeyAction::PreviousPrompt,
        "jump to the previous prompt you sent",
    ),
    bind(
        Global,
        &[alt_key(Down), ctrl_key(Down)],
        KeyAction::NextPrompt,
        "jump to the next prompt you sent",
    ),
    bind(Global, &[shift_key(Up)], KeyAction::ScrollLineUp, "scroll up one line"),
    bind(Global, &[shift_key(Down)], KeyAction::ScrollLineDown, "scroll down one line"),
    // --- prompt -----------------------------------------------------------------------
    bind(
        Prompt,
        &[shift_key(Enter), alt_key(Enter), ctrl('j')],
        KeyAction::Newline,
        "insert a new line (so does a trailing \\ before Enter)",
    ),
    bind(
        Prompt,
        &[any(Enter)],
        KeyAction::Submit,
        "send the prompt (queued while a run is active)",
    ),
    bind(
        Prompt,
        &[any(Esc)],
        KeyAction::Escape,
        "interrupt the run; otherwise press twice to clear the prompt",
    ),
    bind(
        Prompt,
        &[ctrl('d')],
        KeyAction::DeleteOrQuit,
        "quit when the prompt is empty; otherwise delete forward",
    ),
    bind(
        Prompt,
        &[any(BackTab)],
        KeyAction::CycleMode,
        "cycle the permission mode: plan, ask, accept-edits, auto",
    ),
    bind(Prompt, &[ctrl('o')], KeyAction::ToggleTools, "expand or collapse all tool output"),
    bind(Prompt, &[ctrl('t')], KeyAction::ToggleThinking, "show or hide the model's thinking"),
    bind(Prompt, &[alt('t')], KeyAction::ToggleTasks, "collapse or expand the task list"),
    bind(Prompt, &[any(Up)], KeyAction::LineUp, "previous line; at the first line, older prompt"),
    bind(Prompt, &[any(Down)], KeyAction::LineDown, "next line; at the last line, newer prompt"),
    bind(Prompt, &[ctrl('p')], KeyAction::HistoryPrevious, "older prompt from history"),
    bind(Prompt, &[ctrl('n')], KeyAction::HistoryNext, "newer prompt from history"),
    bind(Prompt, &[ctrl('r')], KeyAction::SearchHistory, "search prompt history backwards"),
    bind_when(
        Prompt,
        &[any(Home)],
        When::PromptEmpty,
        KeyAction::ScrollTop,
        "jump to the top of the transcript (empty prompt)",
    ),
    bind_when(
        Prompt,
        &[any(End)],
        When::PromptEmpty,
        KeyAction::ScrollBottom,
        "follow the end of the transcript (empty prompt)",
    ),
    bind_when(
        Prompt,
        &[plain('?')],
        When::PromptEmpty,
        KeyAction::ShowHelp,
        "show this help (empty prompt)",
    ),
    bind(Prompt, &[any(KeyCode::F(1))], KeyAction::ShowHelp, "show this help"),
    bind(Prompt, &[any(Home), ctrl('a')], KeyAction::LineStart, "start of line"),
    bind(Prompt, &[any(End), ctrl('e')], KeyAction::LineEnd, "end of line"),
    bind(Prompt, &[ctrl_key(Left), alt_key(Left), alt('b')], KeyAction::WordLeft, "previous word"),
    bind(Prompt, &[ctrl_key(Right), alt_key(Right), alt('f')], KeyAction::WordRight, "next word"),
    bind(Prompt, &[any(Left), ctrl('b')], KeyAction::Left, "previous character"),
    bind(Prompt, &[any(Right), ctrl('f')], KeyAction::Right, "next character"),
    bind(Prompt, &[ctrl('k')], KeyAction::KillToLineEnd, "kill to the end of the line"),
    bind(Prompt, &[ctrl('u')], KeyAction::KillToLineStart, "kill to the start of the line"),
    bind(Prompt, &[ctrl('w')], KeyAction::KillWordBack, "kill the previous word"),
    bind(
        Prompt,
        &[alt_key(Backspace), ctrl_key(Backspace)],
        KeyAction::KillSubwordBack,
        "kill back to the previous word part",
    ),
    bind(Prompt, &[alt('d')], KeyAction::KillWordForward, "kill the next word"),
    bind(Prompt, &[ctrl('y')], KeyAction::Yank, "yank (paste) the last kill"),
    bind(Prompt, &[any(Backspace), ctrl('h')], KeyAction::Backspace, "delete backward"),
    bind(Prompt, &[any(Delete)], KeyAction::Delete, "delete forward"),
    // --- completion popup -------------------------------------------------------------
    bind(Completion, &[any(Up), ctrl('p')], KeyAction::CompletionPrevious, "previous item"),
    bind(Completion, &[any(Down), ctrl('n')], KeyAction::CompletionNext, "next item"),
    bind(Completion, &[any(Tab)], KeyAction::CompletionInsert, "insert the highlighted item"),
    bind(
        Completion,
        &[bare(Enter)],
        KeyAction::CompletionAccept,
        "insert the item; run it if it is a complete command",
    ),
    bind(Completion, &[any(Esc)], KeyAction::CompletionDismiss, "close the popup"),
    // --- history search ---------------------------------------------------------------
    bind(Search, &[ctrl('r')], KeyAction::SearchOlder, "older match"),
    bind(Search, &[ctrl('s')], KeyAction::SearchNewer, "newer match"),
    bind(
        Search,
        &[any(Enter), any(Tab)],
        KeyAction::SearchAccept,
        "put the match in the prompt to edit or send",
    ),
    bind(
        Search,
        &[any(Esc), ctrl('g'), ctrl('c')],
        KeyAction::SearchCancel,
        "stop searching and keep the draft",
    ),
    bind(
        Search,
        &[any(Backspace), ctrl('h')],
        KeyAction::SearchBackspace,
        "delete from the search text",
    ),
    // --- approval modal ---------------------------------------------------------------
    bind(
        Approval,
        &[any(Up), plain('k'), any(BackTab)],
        KeyAction::ApprovalPrevious,
        "previous choice",
    ),
    bind(Approval, &[any(Down), plain('j'), any(Tab)], KeyAction::ApprovalNext, "next choice"),
    bind(Approval, &[any(Enter)], KeyAction::ApprovalConfirm, "confirm the selected choice"),
    bind(Approval, &[any(Esc), plain('n')], KeyAction::ApprovalDeny, "deny"),
    bind(Approval, &[plain('y')], KeyAction::ApprovalAllowOnce, "allow once"),
    bind(Approval, &[plain('a')], KeyAction::ApprovalAllowSession, "allow for the session"),
    bind(
        Approval,
        &[plain('1'), plain('2'), plain('3'), plain('4')],
        KeyAction::ApprovalDigit,
        "choose that option directly",
    ),
    // --- approval feedback ------------------------------------------------------------
    bind(Feedback, &[any(Enter)], KeyAction::FeedbackSend, "deny and send the feedback"),
    bind(Feedback, &[any(Esc)], KeyAction::FeedbackBack, "back to the choices"),
    bind(Feedback, &[any(Backspace)], KeyAction::FeedbackBackspace, "delete backward"),
    bind(Feedback, &[any(Left)], KeyAction::FeedbackLeft, "previous character"),
    bind(Feedback, &[any(Right)], KeyAction::FeedbackRight, "next character"),
    bind(Feedback, &[ctrl('u')], KeyAction::FeedbackKillLine, "kill to the start of the line"),
    bind(Feedback, &[ctrl('w')], KeyAction::FeedbackKillWord, "kill the previous word"),
    // --- session picker ---------------------------------------------------------------
    bind(Sessions, &[any(Esc)], KeyAction::PickerClose, "close without switching"),
    bind(Sessions, &[any(Up)], KeyAction::PickerPrevious, "previous session"),
    bind(Sessions, &[any(Down), any(Tab)], KeyAction::PickerNext, "next session"),
    bind(Sessions, &[any(Backspace)], KeyAction::PickerBackspace, "delete from the filter"),
    bind(Sessions, &[any(Enter)], KeyAction::PickerOpen, "resume the selected session"),
    // --- help overlay -----------------------------------------------------------------
    bind(Help, &[any(Up), plain('k')], KeyAction::HelpUp, "scroll up"),
    bind(Help, &[any(Down), plain('j')], KeyAction::HelpDown, "scroll down"),
    bind(Help, &[any(PageUp)], KeyAction::HelpPageUp, "scroll up a page"),
    bind(Help, &[any(PageDown), plain(' ')], KeyAction::HelpPageDown, "scroll down a page"),
    bind(Help, &[any(Esc), plain('q'), any(Enter)], KeyAction::HelpClose, "close"),
];

/// Input the interface responds to that is not a key press, listed in the help overlay
/// after the key table.
pub(crate) const MOUSE_HELP: &[(&str, &str)] = &[
    ("wheel", "scroll the transcript"),
    ("click a tool card", "expand or collapse it"),
    ("click the task list", "collapse or expand it"),
    ("Shift+drag", "select text natively (Option+drag on macOS)"),
];

/// The action bound to `key` in `context`, if any.
#[must_use]
pub(crate) fn lookup(context: Context, key: &KeyEvent, prompt_empty: bool) -> Option<KeyAction> {
    BINDINGS
        .iter()
        .find(|binding| {
            binding.context == context
                && (binding.when == When::Always || prompt_empty)
                && binding.chords.iter().any(|chord| chord.matches(key))
        })
        .map(|binding| binding.action)
}

/// One titled group of help rows: (keys, what they do).
pub(crate) type HelpSection = (&'static str, Vec<(String, &'static str)>);

/// The key table as help text, one section per context, in table order.
#[must_use]
pub(crate) fn help_sections() -> Vec<HelpSection> {
    let mut sections: Vec<HelpSection> = Context::ALL
        .iter()
        .map(|context| {
            let rows = BINDINGS
                .iter()
                .filter(|binding| binding.context == *context)
                .map(|binding| {
                    let keys: Vec<String> =
                        binding.chords.iter().map(|chord| chord.label()).collect();
                    (keys.join("  "), binding.help)
                })
                .collect();
            (context.title(), rows)
        })
        .collect();
    sections.push((
        "Mouse",
        MOUSE_HELP.iter().map(|(input, help)| ((*input).to_owned(), *help)).collect(),
    ));
    sections
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_chord_reaches_its_own_binding_or_an_earlier_more_specific_one() {
        for (index, binding) in BINDINGS.iter().enumerate() {
            assert!(!binding.chords.is_empty() && !binding.help.is_empty(), "{binding:?}");
            for chord in binding.chords {
                let key = chord.example();
                assert!(chord.matches(&key), "{chord:?}");
                let empty = true;
                let found = BINDINGS
                    .iter()
                    .position(|other| {
                        other.context == binding.context
                            && other.chords.iter().any(|chord| chord.matches(&key))
                    })
                    .unwrap();
                assert!(
                    found <= index,
                    "{} in {:?} is unreachable",
                    chord.label(),
                    binding.context
                );
                // A chord shadowed by an earlier row must be shadowed only conditionally.
                if found < index {
                    assert_eq!(
                        BINDINGS[found].when,
                        When::PromptEmpty,
                        "{} in {:?} is shadowed by an unconditional binding",
                        chord.label(),
                        binding.context
                    );
                    assert_eq!(lookup(binding.context, &key, false), Some(binding.action));
                } else {
                    assert_eq!(lookup(binding.context, &key, empty), Some(binding.action));
                }
            }
        }
    }

    #[test]
    fn modifiers_are_matched_as_declared() {
        let press = |code, modifiers| KeyEvent::new(code, modifiers);
        assert!(ctrl('c').matches(&press(KeyCode::Char('c'), KeyModifiers::CONTROL)));
        assert!(!ctrl('c').matches(&press(KeyCode::Char('c'), KeyModifiers::NONE)));
        assert!(!ctrl('c').matches(&press(KeyCode::Char('C'), KeyModifiers::CONTROL)));
        assert!(plain('?').matches(&press(KeyCode::Char('?'), KeyModifiers::SHIFT)));
        assert!(!plain('y').matches(&press(KeyCode::Char('y'), KeyModifiers::CONTROL)));
        assert!(bare(Enter).matches(&press(Enter, KeyModifiers::NONE)));
        assert!(!bare(Enter).matches(&press(Enter, KeyModifiers::SHIFT)));
        assert!(any(Enter).matches(&press(Enter, KeyModifiers::SHIFT | KeyModifiers::ALT)));
        assert!(alt_key(Left).matches(&press(Left, KeyModifiers::ALT)));
        assert!(shift_key(Up).matches(&press(Up, KeyModifiers::SHIFT)));
        assert!(!shift_key(Up).matches(&press(Down, KeyModifiers::SHIFT)));
    }

    #[test]
    fn lookups_respect_context_order_and_conditions() {
        let press = |code, modifiers| KeyEvent::new(code, modifiers);
        let left = press(Left, KeyModifiers::CONTROL);
        assert_eq!(lookup(Prompt, &left, false), Some(KeyAction::WordLeft));
        assert_eq!(lookup(Prompt, &press(Left, KeyModifiers::NONE), false), Some(KeyAction::Left));
        let home = press(Home, KeyModifiers::NONE);
        assert_eq!(lookup(Prompt, &home, true), Some(KeyAction::ScrollTop));
        assert_eq!(lookup(Prompt, &home, false), Some(KeyAction::LineStart));
        let question = press(KeyCode::Char('?'), KeyModifiers::SHIFT);
        assert_eq!(lookup(Prompt, &question, true), Some(KeyAction::ShowHelp));
        assert_eq!(lookup(Prompt, &question, false), None, "typed into a non-empty prompt");
        assert_eq!(lookup(Approval, &left, true), None);
        assert_eq!(
            lookup(Completion, &press(Enter, KeyModifiers::SHIFT), true),
            None,
            "Shift+Enter falls through to the prompt"
        );
    }

    #[test]
    fn labels_read_naturally() {
        assert_eq!(ctrl('c').label(), "Ctrl+C");
        assert_eq!(alt('b').label(), "Alt+B");
        assert_eq!(shift_key(Enter).label(), "Shift+Enter");
        assert_eq!(ctrl_key(Left).label(), "Ctrl+Left");
        assert_eq!(any(BackTab).label(), "Shift+Tab");
        assert_eq!(plain('?').label(), "?");
        assert_eq!(plain(' ').label(), "Space");
        assert_eq!(any(KeyCode::F(1)).label(), "F1");
        assert_eq!(any(PageUp).label(), "PageUp");
    }

    #[test]
    fn help_lists_every_binding_under_its_context() {
        let sections = help_sections();
        assert_eq!(sections.len(), Context::ALL.len() + 1);
        let rows: usize = sections.iter().map(|(_, rows)| rows.len()).sum();
        assert_eq!(rows, BINDINGS.len() + MOUSE_HELP.len());
        for binding in BINDINGS {
            let (_, rows) =
                sections.iter().find(|(title, _)| *title == binding.context.title()).unwrap();
            for chord in binding.chords {
                assert!(
                    rows.iter()
                        .any(|(keys, help)| keys.contains(&chord.label()) && *help == binding.help),
                    "{} is missing from the help",
                    chord.label()
                );
            }
        }
    }
}
