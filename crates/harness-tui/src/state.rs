use std::{path::PathBuf, time::Duration};

use harness_core::{
    Event, EventKind, FinishReason, Message, MessageId, Role, Session, SessionId, ToolCallId, Usage,
};
use serde_json::Value;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum RunState {
    #[default]
    Idle,
    Running,
    Cancelling,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ToolState {
    Running,
    Succeeded,
    Failed,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ToolStatus {
    pub id: ToolCallId,
    pub name: String,
    pub arguments: Value,
    pub state: ToolState,
    pub output: String,
    pub duration: Option<Duration>,
    pub truncated: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum NoticeLevel {
    Info,
    Warning,
    Error,
}

#[derive(Clone, Debug, PartialEq)]
pub enum TranscriptEntry {
    Message { id: MessageId, role: Role, text: String, reasoning: String },
    Notice { level: NoticeLevel, text: String },
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct InputState {
    value: String,
    cursor: usize,
}

impl InputState {
    #[must_use]
    pub fn value(&self) -> &str {
        &self.value
    }

    #[must_use]
    pub const fn cursor(&self) -> usize {
        self.cursor
    }

    pub fn insert(&mut self, character: char) {
        self.value.insert(self.cursor, character);
        self.cursor += character.len_utf8();
    }

    pub fn insert_str(&mut self, text: &str) {
        self.value.insert_str(self.cursor, text);
        self.cursor += text.len();
    }

    pub fn backspace(&mut self) {
        if let Some((index, _)) = self.value[..self.cursor].char_indices().last() {
            self.value.remove(index);
            self.cursor = index;
        }
    }

    pub fn delete(&mut self) {
        if self.cursor < self.value.len() {
            self.value.remove(self.cursor);
        }
    }

    pub fn left(&mut self) {
        if let Some((index, _)) = self.value[..self.cursor].char_indices().last() {
            self.cursor = index;
        }
    }

    pub fn right(&mut self) {
        if let Some(character) = self.value[self.cursor..].chars().next() {
            self.cursor += character.len_utf8();
        }
    }

    pub fn home(&mut self) {
        self.cursor = 0;
    }

    pub fn end(&mut self) {
        self.cursor = self.value.len();
    }

    pub fn clear(&mut self) {
        self.value.clear();
        self.cursor = 0;
    }

    fn take(&mut self) -> String {
        self.cursor = 0;
        std::mem::take(&mut self.value)
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ScrollState {
    offset: usize,
    max_offset: usize,
    follow: bool,
}

impl ScrollState {
    #[must_use]
    pub const fn offset(self) -> usize {
        self.offset
    }

    #[must_use]
    pub const fn is_following(self) -> bool {
        self.follow
    }

    pub fn up(&mut self, amount: usize) {
        self.follow = false;
        self.offset = self.offset.saturating_sub(amount);
    }

    pub fn down(&mut self, amount: usize) {
        self.offset = self.offset.saturating_add(amount).min(self.max_offset);
        if self.offset == self.max_offset {
            self.follow = true;
        }
    }

    pub fn bottom(&mut self) {
        self.follow = true;
        self.offset = self.max_offset;
    }

    pub fn set_max_offset(&mut self, max_offset: usize) {
        self.max_offset = max_offset;
        if self.follow {
            self.offset = max_offset;
        } else {
            self.offset = self.offset.min(max_offset);
        }
    }
}

#[derive(Clone, Debug)]
pub struct AppState {
    session_id: SessionId,
    title: String,
    workspace: PathBuf,
    model: String,
    transcript: Vec<TranscriptEntry>,
    tools: Vec<ToolStatus>,
    usage: Usage,
    last_finish: Option<FinishReason>,
    run_state: RunState,
    last_sequence: u64,
    input: InputState,
    scroll: ScrollState,
}

impl AppState {
    #[must_use]
    pub fn new(session: &Session) -> Self {
        Self {
            session_id: session.id,
            title: session.title.clone(),
            workspace: session.workspace.clone(),
            model: session.model.clone(),
            transcript: Vec::new(),
            tools: Vec::new(),
            usage: Usage::default(),
            last_finish: None,
            run_state: RunState::Idle,
            last_sequence: 0,
            input: InputState::default(),
            scroll: ScrollState { follow: true, ..ScrollState::default() },
        }
    }

    #[must_use]
    pub fn resume(session: &Session, events: impl IntoIterator<Item = Event>) -> Self {
        let mut state = Self::new(session);
        state.replay(events);
        state
    }

    /// Rebuilds history after resuming or after the broadcast channel reports lag.
    /// Input and the user's scroll preference are deliberately preserved.
    pub fn replay(&mut self, events: impl IntoIterator<Item = Event>) {
        // The snapshot contains title updates that are not emitted as separate events.
        let title = self.title.clone();
        self.transcript.clear();
        self.tools.clear();
        self.usage = Usage::default();
        self.last_finish = None;
        self.run_state = RunState::Idle;
        self.last_sequence = 0;
        for event in events {
            self.apply(event);
        }
        self.title = title;
    }

    /// Synchronizes snapshot-only metadata after a run returns ownership of the session.
    pub fn sync_session(&mut self, session: &Session) {
        self.title = session.title.clone();
        self.workspace = session.workspace.clone();
        self.model = session.model.clone();
    }

    /// Applies one durable event. Foreign, duplicate, and stale events are ignored.
    /// Returns whether the event advanced this session's display state.
    pub fn apply(&mut self, event: Event) -> bool {
        if event.session_id != self.session_id || event.sequence <= self.last_sequence {
            return false;
        }
        self.last_sequence = event.sequence;
        match event.kind {
            EventKind::SessionCreated { title, workspace, model } => {
                self.title = title;
                self.workspace = workspace;
                self.model = model;
            }
            EventKind::RunStarted { model } => {
                self.model = model;
                self.run_state = RunState::Running;
                self.last_finish = None;
            }
            EventKind::RunFinished { reason, usage } => {
                self.run_state = RunState::Idle;
                self.last_finish = Some(reason);
                self.usage.accumulate(usage);
            }
            EventKind::RunCancelled => {
                self.run_state = RunState::Idle;
                self.last_finish = Some(FinishReason::Cancelled);
            }
            EventKind::Message(message) => self.apply_message(message),
            EventKind::TextDelta { message_id, delta } => {
                if let Some(TranscriptEntry::Message { text, .. }) =
                    self.assistant_entry_mut(message_id)
                {
                    text.push_str(&delta);
                }
            }
            EventKind::ReasoningDelta { message_id, delta } => {
                if let Some(TranscriptEntry::Message { reasoning, .. }) =
                    self.assistant_entry_mut(message_id)
                {
                    reasoning.push_str(&delta);
                }
            }
            EventKind::ToolCallStarted(call) => {
                let status = ToolStatus {
                    id: call.id,
                    name: call.name,
                    arguments: call.arguments,
                    state: ToolState::Running,
                    output: String::new(),
                    duration: None,
                    truncated: false,
                };
                if let Some(existing) = self.tools.iter_mut().find(|tool| tool.id == status.id) {
                    *existing = status;
                } else {
                    self.tools.push(status);
                }
            }
            EventKind::ToolCallFinished(result) => {
                if let Some(tool) = self.tools.iter_mut().find(|tool| tool.id == result.call_id) {
                    tool.state =
                        if result.is_error { ToolState::Failed } else { ToolState::Succeeded };
                    tool.output = result.output;
                    tool.duration = Some(result.duration);
                    tool.truncated = result.truncated;
                } else {
                    self.tools.push(ToolStatus {
                        id: result.call_id,
                        name: "unknown tool".into(),
                        arguments: Value::Null,
                        state: if result.is_error {
                            ToolState::Failed
                        } else {
                            ToolState::Succeeded
                        },
                        output: result.output,
                        duration: Some(result.duration),
                        truncated: result.truncated,
                    });
                }
            }
            EventKind::ApprovalRequested { reason, .. } => {
                self.push_notice(NoticeLevel::Info, format!("approval requested: {reason}"));
            }
            EventKind::ApprovalResolved { approved, .. } => {
                self.push_notice(
                    NoticeLevel::Info,
                    if approved { "approval granted" } else { "approval denied" },
                );
            }
            EventKind::Warning { message } => self.push_notice(NoticeLevel::Warning, message),
            EventKind::Error { message, .. } => self.push_notice(NoticeLevel::Error, message),
            EventKind::Checkpoint { label } => {
                self.push_notice(NoticeLevel::Info, format!("checkpoint: {label}"));
            }
        }
        true
    }

    pub fn begin_run(&mut self) {
        self.run_state = RunState::Running;
        self.last_finish = None;
    }

    /// Requests cancellation only for an active run and reports whether the state changed.
    pub fn cancel(&mut self) -> bool {
        if self.run_state != RunState::Running {
            return false;
        }
        self.run_state = RunState::Cancelling;
        true
    }

    pub fn complete_run(&mut self) {
        self.run_state = RunState::Idle;
    }

    /// Takes a non-empty submitted prompt and marks the run active before it is spawned.
    pub fn take_prompt(&mut self) -> Option<String> {
        if self.run_state != RunState::Idle {
            return None;
        }
        let prompt = self.input.take().trim().to_owned();
        if prompt.is_empty() {
            return None;
        }
        self.begin_run();
        Some(prompt)
    }

    pub fn push_notice(&mut self, level: NoticeLevel, text: impl Into<String>) {
        self.transcript.push(TranscriptEntry::Notice { level, text: text.into() });
    }

    #[must_use]
    pub const fn session_id(&self) -> SessionId {
        self.session_id
    }

    #[must_use]
    pub fn title(&self) -> &str {
        &self.title
    }

    #[must_use]
    pub fn workspace(&self) -> &std::path::Path {
        &self.workspace
    }

    #[must_use]
    pub fn model(&self) -> &str {
        &self.model
    }

    #[must_use]
    pub fn transcript(&self) -> &[TranscriptEntry] {
        &self.transcript
    }

    #[must_use]
    pub fn tools(&self) -> &[ToolStatus] {
        &self.tools
    }

    #[must_use]
    pub const fn usage(&self) -> Usage {
        self.usage
    }

    #[must_use]
    pub const fn last_finish(&self) -> Option<FinishReason> {
        self.last_finish
    }

    #[must_use]
    pub const fn run_state(&self) -> RunState {
        self.run_state
    }

    #[must_use]
    pub const fn last_sequence(&self) -> u64 {
        self.last_sequence
    }

    #[must_use]
    pub const fn input(&self) -> &InputState {
        &self.input
    }

    pub fn input_mut(&mut self) -> &mut InputState {
        &mut self.input
    }

    #[must_use]
    pub const fn scroll(&self) -> ScrollState {
        self.scroll
    }

    pub fn scroll_mut(&mut self) -> &mut ScrollState {
        &mut self.scroll
    }

    fn apply_message(&mut self, message: Message) {
        if message.role == Role::Tool {
            return;
        }
        if message.role == Role::Assistant {
            let id = message.id;
            let next_text = message.text();
            if let Some(TranscriptEntry::Message { text, .. }) = self.assistant_entry_mut(id) {
                *text = next_text;
            }
            return;
        }
        self.transcript.push(TranscriptEntry::Message {
            id: message.id,
            role: message.role,
            text: message.text(),
            reasoning: String::new(),
        });
    }

    fn assistant_entry_mut(&mut self, id: MessageId) -> Option<&mut TranscriptEntry> {
        if let Some(index) = self.transcript.iter().position(|entry| {
            matches!(entry, TranscriptEntry::Message { id: entry_id, role: Role::Assistant, .. } if *entry_id == id)
        }) {
            return self.transcript.get_mut(index);
        }
        self.transcript.push(TranscriptEntry::Message {
            id,
            role: Role::Assistant,
            text: String::new(),
            reasoning: String::new(),
        });
        self.transcript.last_mut()
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use harness_core::{Message, ToolCall, ToolResult};
    use serde_json::json;

    use super::*;

    fn session() -> Session {
        Session::new("/workspace".into(), "mock")
    }

    fn event(session: &Session, sequence: u64, kind: EventKind) -> Event {
        Event::new(session.id, sequence, kind)
    }

    #[test]
    fn streaming_deltas_coalesce_into_the_final_assistant_message() {
        let session = session();
        let message = Message::assistant("Hello, world.");
        let usage = Usage { input_tokens: 12, output_tokens: 3, ..Usage::default() };
        let mut state = AppState::new(&session);
        state.begin_run();
        assert!(state.apply(event(&session, 1, EventKind::RunStarted { model: "mock".into() })));
        state.apply(event(&session, 2, EventKind::Message(Message::user("Say hello"))));
        state.apply(event(
            &session,
            3,
            EventKind::ReasoningDelta { message_id: message.id, delta: "Think".into() },
        ));
        state.apply(event(
            &session,
            4,
            EventKind::TextDelta { message_id: message.id, delta: "Hello, ".into() },
        ));
        state.apply(event(
            &session,
            5,
            EventKind::TextDelta { message_id: message.id, delta: "world.".into() },
        ));
        state.apply(event(&session, 6, EventKind::Message(message.clone())));
        state.apply(event(
            &session,
            7,
            EventKind::RunFinished { reason: FinishReason::Completed, usage },
        ));

        assert_eq!(state.transcript().len(), 2);
        assert!(matches!(
            &state.transcript()[1],
            TranscriptEntry::Message { id, role: Role::Assistant, text, reasoning }
                if *id == message.id && text == "Hello, world." && reasoning == "Think"
        ));
        assert_eq!(state.usage(), usage);
        assert_eq!(state.run_state(), RunState::Idle);
        assert_eq!(state.last_finish(), Some(FinishReason::Completed));
    }

    #[test]
    fn tool_events_reduce_to_a_correlated_terminal_status() {
        let session = session();
        let call = ToolCall::new("read_file", json!({"path": "src/lib.rs"}));
        let mut result = ToolResult::failure(call.id.clone(), "permission denied");
        result.duration = Duration::from_millis(17);
        result.truncated = true;
        let mut state = AppState::new(&session);
        state.apply(event(&session, 1, EventKind::ToolCallStarted(call.clone())));
        assert_eq!(state.tools()[0].state, ToolState::Running);
        state.apply(event(&session, 2, EventKind::ToolCallFinished(result)));

        assert_eq!(state.tools().len(), 1);
        let tool = &state.tools()[0];
        assert_eq!(tool.id, call.id);
        assert_eq!(tool.name, "read_file");
        assert_eq!(tool.state, ToolState::Failed);
        assert_eq!(tool.output, "permission denied");
        assert_eq!(tool.duration, Some(Duration::from_millis(17)));
        assert!(tool.truncated);
    }

    #[test]
    fn resume_replay_matches_live_reduction_and_preserves_input_on_reload() {
        let mut session = session();
        session.push(Message::user("task"));
        let message = Message::assistant("done");
        let events = vec![
            event(&session, 1, EventKind::RunStarted { model: "mock".into() }),
            event(&session, 2, EventKind::Message(Message::user("task"))),
            event(&session, 3, EventKind::TextDelta { message_id: message.id, delta: "do".into() }),
            event(&session, 4, EventKind::TextDelta { message_id: message.id, delta: "ne".into() }),
            event(&session, 5, EventKind::Message(message)),
            event(
                &session,
                6,
                EventKind::RunFinished { reason: FinishReason::Completed, usage: Usage::default() },
            ),
        ];
        let mut live = AppState::new(&session);
        for event in events.clone() {
            live.apply(event);
        }
        let resumed = AppState::resume(&session, events.clone());
        assert_eq!(resumed.title(), "task");
        assert_eq!(resumed.transcript(), live.transcript());
        assert_eq!(resumed.tools(), live.tools());
        assert_eq!(resumed.usage(), live.usage());
        assert_eq!(resumed.run_state(), live.run_state());

        let mut reloaded = resumed;
        reloaded.input_mut().insert_str("unsent draft");
        reloaded.scroll_mut().up(3);
        reloaded.replay(events);
        assert_eq!(reloaded.input().value(), "unsent draft");
        assert!(!reloaded.scroll().is_following());
        assert_eq!(reloaded.transcript(), live.transcript());
    }

    #[test]
    fn duplicate_stale_and_foreign_events_do_not_advance_state() {
        let session = session();
        let mut state = AppState::new(&session);
        let current = event(&session, 2, EventKind::Warning { message: "current".into() });
        assert!(state.apply(current.clone()));
        assert!(!state.apply(current));
        assert!(!state.apply(event(&session, 1, EventKind::Warning { message: "stale".into() })));
        assert!(!state.apply(Event::new(
            SessionId::new(),
            3,
            EventKind::Warning { message: "foreign".into() },
        )));
        assert_eq!(state.last_sequence(), 2);
        assert_eq!(state.transcript().len(), 1);
    }

    #[test]
    fn cancellation_is_explicit_and_terminal_events_make_input_available() {
        let session = session();
        let mut state = AppState::new(&session);
        state.input_mut().insert_str("  investigate  ");
        assert_eq!(state.take_prompt().as_deref(), Some("investigate"));
        assert_eq!(state.run_state(), RunState::Running);
        assert!(state.cancel());
        assert!(!state.cancel());
        assert_eq!(state.run_state(), RunState::Cancelling);
        assert!(state.take_prompt().is_none());
        state.apply(event(
            &session,
            1,
            EventKind::RunFinished { reason: FinishReason::Cancelled, usage: Usage::default() },
        ));
        assert_eq!(state.run_state(), RunState::Idle);
        assert_eq!(state.last_finish(), Some(FinishReason::Cancelled));
    }

    #[test]
    fn input_editing_respects_utf8_boundaries() {
        let mut input = InputState::default();
        input.insert('a');
        input.insert('界');
        input.insert('b');
        input.left();
        input.backspace();
        assert_eq!(input.value(), "ab");
        input.left();
        input.delete();
        assert_eq!(input.value(), "b");
        input.home();
        input.insert('界');
        input.end();
        input.insert_str("!");
        assert_eq!(input.value(), "界b!");
        assert_eq!(input.cursor(), input.value().len());
    }

    #[test]
    fn scrolling_clamps_to_bounds_and_returns_to_follow_at_bottom() {
        let mut scroll = ScrollState { follow: true, ..ScrollState::default() };
        scroll.set_max_offset(20);
        assert_eq!(scroll.offset(), 20);
        scroll.up(5);
        assert_eq!(scroll.offset(), 15);
        assert!(!scroll.is_following());
        scroll.down(100);
        assert_eq!(scroll.offset(), 20);
        assert!(scroll.is_following());
        scroll.set_max_offset(4);
        assert_eq!(scroll.offset(), 4);
        scroll.up(100);
        assert_eq!(scroll.offset(), 0);
        scroll.bottom();
        assert!(scroll.is_following());
    }
}
