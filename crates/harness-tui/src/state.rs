//! The pure application state: a reducer over runtime [`Event`]s plus interaction state.
//!
//! Nothing here performs I/O or reads a clock. The async shell feeds events, key presses
//! (through [`crate::keys`]), and elapsed time in, and reads actions out, which keeps every
//! behaviour unit-testable.

use std::{
    collections::{HashMap, VecDeque},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use harness_core::{
    Event, EventKind, FinishReason, Message, MessageId, ModelPricing, Role, RunCost, Session,
    SessionId, ToolCallId, Usage,
};
use harness_runtime::PermissionMode;
use serde_json::Value;

use crate::{
    ApprovalModal, ApprovalRequest, Command, Completion, HistorySearch, InputState, PromptHistory,
    Theme, ThemeName, commands, completion,
};

/// Bytes of output retained per tool call; the rest is dropped and marked truncated.
pub const MAX_TOOL_OUTPUT_BYTES: usize = 256 * 1024;
/// Prompts that may wait behind an active run.
pub const MAX_QUEUED_PROMPTS: usize = 16;
/// Bytes retained per notice.
const MAX_NOTICE_BYTES: usize = 16 * 1024;
/// Tasks kept from one `todo_write` result.
pub const MAX_TODOS: usize = 200;
/// Bytes kept of one task's text.
const MAX_TODO_BYTES: usize = 512;
/// What the runtime's compaction warning starts with.
const COMPACTION_WARNING: &str = "context compacted:";
/// Period of one spinner frame.
pub(crate) const ANIMATION_FRAME: Duration = Duration::from_millis(80);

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
    /// The run ended before the call reported a result.
    Cancelled,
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
    /// Application clock reading when the call started, for the live elapsed time.
    pub started_at: Duration,
    /// Whether this card shows its full output rather than a preview.
    pub expanded: bool,
    /// For a finished sub-agent (`task`) call: what the delegation cost.
    pub report: Option<TaskReport>,
}

/// The structured result of a sub-agent (`task`) call.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TaskReport {
    /// The sub-agent type that ran.
    pub agent: String,
    /// Model round-trips the sub-agent took.
    pub steps: u64,
    /// Tokens the sub-agent spent (already charged to this session's run).
    pub usage: Usage,
    /// Why the sub-agent stopped, when the runtime said.
    pub finish_reason: Option<FinishReason>,
}

/// Reads a `task` tool's structured result
/// (`{agent, session_id, finish_reason, steps, usage}`). Missing or malformed fields
/// fall back to neutral values; a result that is not an object at all yields `None`.
#[must_use]
pub(crate) fn parse_task_report(structured: &Value) -> Option<TaskReport> {
    let object = structured.as_object()?;
    Some(TaskReport {
        agent: object
            .get("agent")
            .and_then(Value::as_str)
            .map(|agent| bounded(agent.to_owned(), 64).0)
            .unwrap_or_default(),
        steps: object.get("steps").and_then(Value::as_u64).unwrap_or(0),
        usage: object
            .get("usage")
            .and_then(|usage| serde_json::from_value(usage.clone()).ok())
            .unwrap_or_default(),
        finish_reason: object
            .get("finish_reason")
            .and_then(|reason| serde_json::from_value(reason.clone()).ok()),
    })
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum NoticeLevel {
    Info,
    Warning,
    Error,
}

#[derive(Clone, Debug, PartialEq)]
pub enum TranscriptEntry {
    Message {
        id: MessageId,
        role: Role,
        text: String,
        reasoning: String,
        /// Deltas are still arriving; trailing Markdown may be incomplete.
        streaming: bool,
    },
    Tool(ToolStatus),
    Notice {
        level: NoticeLevel,
        text: String,
    },
    /// Unified diff text shown by `/diff`.
    Diff {
        title: String,
        diff: String,
    },
    /// The point where earlier conversation was replaced by a summary in what the
    /// model sees. Drawn as a divider; expanding it shows the summary.
    Compaction {
        /// The summary the model now works from (empty when the runtime only reported
        /// that a compaction happened).
        summary: String,
        /// What the compaction did, e.g. how many messages it summarised.
        detail: String,
        expanded: bool,
    },
    /// Text a hook injected into the conversation as a user message.
    HookNote {
        text: String,
        expanded: bool,
    },
}

/// Progress of one task in the model's task list.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TodoState {
    Pending,
    InProgress,
    Completed,
}

/// One task from the model's `todo_write` list.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TodoEntry {
    pub id: String,
    /// The task, on one line.
    pub content: String,
    pub state: TodoState,
}

/// How many tasks are in each state.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct TodoCounts {
    pub pending: usize,
    pub in_progress: usize,
    pub completed: usize,
}

impl TodoCounts {
    #[must_use]
    pub const fn total(self) -> usize {
        self.pending + self.in_progress + self.completed
    }
}

/// Reads the task list out of a `todo_write`/`todo_read` structured result
/// (`{"todos": [{"id", "content", "status"}], ...}`). Returns `None` when the value has
/// no such list, so an unrelated tool's result never clears the panel. Entries that are
/// not well formed are skipped rather than trusted.
#[must_use]
pub(crate) fn parse_todos(structured: &Value) -> Option<Vec<TodoEntry>> {
    let items = structured.get("todos")?.as_array()?;
    let todos = items
        .iter()
        .filter_map(|item| {
            let state = match item.get("status")?.as_str()? {
                "pending" => TodoState::Pending,
                "in_progress" => TodoState::InProgress,
                "completed" => TodoState::Completed,
                _ => return None,
            };
            let content = item.get("content")?.as_str()?;
            let content = content.split_whitespace().collect::<Vec<_>>().join(" ");
            let (content, _) = bounded(content, MAX_TODO_BYTES);
            let id = match item.get("id") {
                Some(Value::String(id)) => bounded(id.clone(), 64).0,
                Some(Value::Number(id)) => id.to_string(),
                _ => String::new(),
            };
            (!content.is_empty()).then_some(TodoEntry { id, content, state })
        })
        .take(MAX_TODOS)
        .collect();
    Some(todos)
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ScrollState {
    offset: usize,
    max_offset: usize,
    follow: bool,
}

impl ScrollState {
    #[must_use]
    pub const fn following() -> Self {
        Self { offset: 0, max_offset: 0, follow: true }
    }

    #[must_use]
    pub const fn offset(self) -> usize {
        self.offset
    }

    #[must_use]
    pub const fn max_offset(self) -> usize {
        self.max_offset
    }

    #[must_use]
    pub const fn is_following(self) -> bool {
        self.follow
    }

    pub fn up(&mut self, amount: usize) {
        self.offset = self.offset.saturating_sub(amount);
        self.follow = self.offset == self.max_offset;
    }

    pub fn down(&mut self, amount: usize) {
        self.offset = self.offset.saturating_add(amount).min(self.max_offset);
        if self.offset == self.max_offset {
            self.follow = true;
        }
    }

    pub fn top(&mut self) {
        self.up(usize::MAX);
    }

    /// Moves a scrolled-up view to the line its content moved to (after text above it
    /// was re-wrapped). Unlike [`ScrollState::set_offset`] this is not the user
    /// scrolling, so it never starts following the end.
    pub(crate) fn reposition(&mut self, offset: usize) {
        if !self.follow {
            self.offset = offset.min(self.max_offset);
        }
    }

    /// Scrolls to an absolute line, clamped to the end (where following resumes).
    pub fn set_offset(&mut self, offset: usize) {
        self.offset = offset.min(self.max_offset);
        self.follow = self.offset == self.max_offset;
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

/// One row of the session picker.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SessionChoice {
    pub id: SessionId,
    pub title: String,
    /// Secondary text such as age and message count.
    pub detail: String,
}

/// The `/sessions` picker: a filterable list.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct SessionPicker {
    choices: Vec<SessionChoice>,
    filter: String,
    selected: usize,
}

impl SessionPicker {
    #[must_use]
    pub fn new(choices: Vec<SessionChoice>) -> Self {
        Self { choices, filter: String::new(), selected: 0 }
    }

    #[must_use]
    pub fn filter(&self) -> &str {
        &self.filter
    }

    #[must_use]
    pub const fn selected(&self) -> usize {
        self.selected
    }

    /// Choices matching the filter: every whitespace-separated term must appear in the
    /// title, the detail, or the id, case-insensitively.
    #[must_use]
    pub fn visible(&self) -> Vec<&SessionChoice> {
        let filter = self.filter.to_lowercase();
        let terms: Vec<&str> = filter.split_whitespace().collect();
        self.choices
            .iter()
            .filter(|choice| {
                let haystack =
                    format!("{}\n{}\n{}", choice.title, choice.detail, choice.id).to_lowercase();
                terms.iter().all(|term| haystack.contains(term))
            })
            .collect()
    }

    #[must_use]
    pub fn selected_id(&self) -> Option<SessionId> {
        self.visible().get(self.selected).map(|choice| choice.id)
    }

    pub fn select_next(&mut self) {
        self.selected = (self.selected + 1) % self.visible().len().max(1);
    }

    pub fn select_previous(&mut self) {
        self.selected =
            self.selected.checked_sub(1).unwrap_or(self.visible().len().saturating_sub(1));
    }

    pub fn push_filter(&mut self, character: char) {
        if self.filter.len() < 128 && !character.is_control() {
            self.filter.push(character);
            self.selected = 0;
        }
    }

    pub fn pop_filter(&mut self) {
        self.filter.pop();
        self.selected = 0;
    }
}

/// A full-screen overlay that captures input while open.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub enum Overlay {
    #[default]
    None,
    Help,
    Sessions(SessionPicker),
}

/// What submitting the editor's contents resulted in.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Submission {
    /// Nothing to do: empty input, or an invalid command (a notice explains why).
    Nothing,
    /// Start a run with this prompt now. The state is already marked running.
    Run(String),
    /// A run is active; the prompt was queued behind it.
    Queued,
    /// A slash command to execute.
    Command(Command),
    /// A line naming a host-supplied command, to be expanded into a prompt and handed
    /// back through [`AppState::submit_prompt`].
    Custom(String),
}

#[derive(Clone, Debug)]
pub struct AppState {
    session_id: SessionId,
    title: String,
    workspace: PathBuf,
    model: String,
    git_branch: Option<String>,
    permission_mode: PermissionMode,

    transcript: Vec<TranscriptEntry>,
    revisions: Vec<u64>,
    next_revision: u64,
    epoch: u64,
    tool_index: HashMap<ToolCallId, usize>,
    message_index: HashMap<MessageId, usize>,
    cleared_through: u64,

    usage: Usage,
    cost: RunCost,
    pricing: Option<ModelPricing>,
    context_window: Option<u64>,
    /// Tokens in the model's view when it was last measured exactly (see
    /// [`AppState::set_context_view_tokens`]), and the event sequence that was current.
    context_base: Option<(u64, u64)>,
    /// Estimated tokens of messages that arrived after the base was measured.
    context_live: u64,
    /// The compaction divider still waiting for the runtime's description of it.
    pending_compaction: Option<usize>,
    last_finish: Option<FinishReason>,
    run_state: RunState,
    run_started_at: Option<Duration>,
    last_sequence: u64,
    clock: Duration,

    input: InputState,
    history: PromptHistory,
    history_search: Option<HistorySearch>,
    unsaved_history: Vec<String>,
    queued: VecDeque<String>,
    completion: Option<Completion>,
    files: Arc<Vec<String>>,
    custom_commands: Arc<Vec<(String, String)>>,
    scroll: ScrollState,

    todos: Vec<TodoEntry>,
    todos_collapsed: bool,
    /// Terminal rows (first, count) the task panel occupied in the last frame.
    todo_rows: (u16, u16),

    approvals: VecDeque<ApprovalModal>,
    overlay: Overlay,
    help_scroll: usize,
    /// Esc was pressed on a draft; a second Esc clears it.
    escape_armed: bool,
    theme: Theme,
    show_thinking: bool,
    expand_tools: bool,
}

impl AppState {
    #[must_use]
    pub fn new(session: &Session) -> Self {
        Self {
            session_id: session.id,
            title: session.title.clone(),
            workspace: session.workspace.clone(),
            model: session.model.clone(),
            git_branch: None,
            permission_mode: PermissionMode::default(),
            transcript: Vec::new(),
            revisions: Vec::new(),
            next_revision: 1,
            epoch: 0,
            tool_index: HashMap::new(),
            message_index: HashMap::new(),
            cleared_through: 0,
            usage: Usage::default(),
            cost: RunCost::new(),
            pricing: None,
            context_window: None,
            context_base: None,
            context_live: 0,
            pending_compaction: None,
            last_finish: None,
            run_state: RunState::Idle,
            run_started_at: None,
            last_sequence: 0,
            clock: Duration::ZERO,
            input: InputState::default(),
            history: PromptHistory::default(),
            history_search: None,
            unsaved_history: Vec::new(),
            queued: VecDeque::new(),
            completion: None,
            files: Arc::new(Vec::new()),
            custom_commands: Arc::new(Vec::new()),
            scroll: ScrollState::following(),
            todos: Vec::new(),
            todos_collapsed: false,
            todo_rows: (0, 0),
            approvals: VecDeque::new(),
            overlay: Overlay::None,
            help_scroll: 0,
            escape_armed: false,
            theme: Theme::default(),
            show_thinking: false,
            expand_tools: false,
        }
    }

    /// Builds the state for a stored session. A run that was in flight when the history
    /// ends has no live task behind it, so it is closed out rather than shown as running.
    #[must_use]
    pub fn resume(session: &Session, events: impl IntoIterator<Item = Event>) -> Self {
        let mut state = Self::new(session);
        state.replay(events);
        if state.run_state != RunState::Idle {
            state.finish_run();
            state.push_notice(
                NoticeLevel::Warning,
                "the previous run was interrupted before it finished",
            );
        }
        state
    }

    /// Switches this state to another session, keeping interface preferences (theme,
    /// history, file index, pricing) and the unsent draft.
    pub fn switch_session(&mut self, session: &Session, events: impl IntoIterator<Item = Event>) {
        let mut next = Self::resume(session, events);
        next.theme = self.theme.clone();
        next.history = std::mem::take(&mut self.history);
        next.unsaved_history = std::mem::take(&mut self.unsaved_history);
        next.input = std::mem::take(&mut self.input);
        next.files = Arc::clone(&self.files);
        next.custom_commands = Arc::clone(&self.custom_commands);
        next.pricing = self.pricing;
        next.context_window = self.context_window;
        next.permission_mode = self.permission_mode;
        next.clock = self.clock;
        next.show_thinking = self.show_thinking;
        next.todos_collapsed = self.todos_collapsed;
        next.expand_tools = self.expand_tools;
        next.epoch = self.epoch + 1;
        // Usage recorded before pricing was known must be re-priced.
        next.cost = RunCost::new();
        if next.usage != Usage::default() {
            next.cost.record(next.usage, next.pricing);
        }
        *self = next;
    }

    /// Rebuilds history after the broadcast channel reports lag. Input, scroll position,
    /// overlays, and preferences are deliberately preserved.
    pub fn replay(&mut self, events: impl IntoIterator<Item = Event>) {
        // The snapshot contains title updates that are not emitted as separate events.
        let title = self.title.clone();
        self.reset_transcript();
        self.usage = Usage::default();
        self.cost = RunCost::new();
        self.context_live = 0;
        self.last_finish = None;
        self.run_state = RunState::Idle;
        self.run_started_at = None;
        self.last_sequence = 0;
        self.approvals.clear();
        self.todos.clear();
        let cleared_through = self.cleared_through;
        let mut hidden = cleared_through > 0;
        for event in events {
            if hidden && event.sequence > cleared_through {
                // Everything up to the user's last /clear stays hidden.
                self.reset_transcript();
                hidden = false;
            }
            self.apply(event);
        }
        if hidden {
            self.reset_transcript();
        }
        self.title = title;
    }

    fn reset_transcript(&mut self) {
        self.transcript.clear();
        self.revisions.clear();
        self.tool_index.clear();
        self.message_index.clear();
        self.pending_compaction = None;
        self.epoch += 1;
    }

    /// Hides everything shown so far (`/clear`). The session itself is unchanged.
    pub fn clear_transcript(&mut self) {
        self.cleared_through = self.last_sequence;
        self.reset_transcript();
        self.scroll = ScrollState::following();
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
        // Everything up to the measured base is already counted in it.
        let counts_toward_context =
            self.context_base.is_none_or(|(_, sequence)| event.sequence > sequence);
        match event.kind {
            EventKind::SessionCreated { title, workspace, model } => {
                self.title = title;
                self.workspace = workspace;
                self.model = model;
            }
            EventKind::RunStarted { model } => {
                self.model = model;
                self.begin_run();
            }
            EventKind::RunFinished { reason, usage } => {
                self.usage.accumulate(usage);
                self.cost.record(usage, self.pricing);
                self.finish_run();
                self.last_finish = Some(reason);
                match reason {
                    FinishReason::Completed
                    | FinishReason::ProviderError
                    | FinishReason::ToolError => {}
                    FinishReason::Cancelled => self.push_notice(NoticeLevel::Info, "run cancelled"),
                    FinishReason::MaxSteps => self.push_notice(
                        NoticeLevel::Warning,
                        "run stopped: reached the step limit — send another prompt to continue",
                    ),
                    FinishReason::MaxTokens => self.push_notice(
                        NoticeLevel::Warning,
                        "run stopped: the model reached its output token limit",
                    ),
                }
            }
            EventKind::RunCancelled => {
                self.finish_run();
                self.last_finish = Some(FinishReason::Cancelled);
            }
            EventKind::Message(message) => self.apply_message(message, counts_toward_context),
            EventKind::TextDelta { message_id, delta } => {
                let index = self.assistant_entry(message_id);
                if let Some(TranscriptEntry::Message { text, streaming, .. }) =
                    self.transcript.get_mut(index)
                {
                    text.push_str(&delta);
                    *streaming = true;
                }
                self.touch(index);
            }
            EventKind::ReasoningDelta { message_id, delta } => {
                let index = self.assistant_entry(message_id);
                if let Some(TranscriptEntry::Message { reasoning, streaming, .. }) =
                    self.transcript.get_mut(index)
                {
                    reasoning.push_str(&delta);
                    *streaming = true;
                }
                self.touch(index);
            }
            EventKind::ToolCallStarted(call) => {
                let status = ToolStatus {
                    id: call.id.clone(),
                    name: call.name,
                    arguments: call.arguments,
                    state: ToolState::Running,
                    output: String::new(),
                    duration: None,
                    truncated: false,
                    started_at: self.clock,
                    expanded: false,
                    report: None,
                };
                match self.tool_index.get(&call.id).copied() {
                    Some(index) => {
                        self.transcript[index] = TranscriptEntry::Tool(status);
                        self.touch(index);
                    }
                    None => {
                        let index = self.push_entry(TranscriptEntry::Tool(status));
                        self.tool_index.insert(call.id, index);
                    }
                }
            }
            EventKind::ToolCallFinished(result) => {
                let index = match self.tool_index.get(&result.call_id).copied() {
                    Some(index) => index,
                    None => {
                        let index = self.push_entry(TranscriptEntry::Tool(ToolStatus {
                            id: result.call_id.clone(),
                            name: "unknown tool".into(),
                            arguments: Value::Null,
                            state: ToolState::Running,
                            output: String::new(),
                            duration: None,
                            truncated: false,
                            started_at: self.clock,
                            expanded: false,
                            report: None,
                        }));
                        self.tool_index.insert(result.call_id.clone(), index);
                        index
                    }
                };
                if let Some(TranscriptEntry::Tool(tool)) = self.transcript.get_mut(index) {
                    tool.state =
                        if result.is_error { ToolState::Failed } else { ToolState::Succeeded };
                    let (output, cut) = bounded(result.output, MAX_TOOL_OUTPUT_BYTES);
                    tool.output = output;
                    tool.duration = Some(result.duration);
                    tool.truncated = result.truncated || cut;
                    if tool.name == harness_runtime::TASK_TOOL {
                        tool.report = parse_task_report(&result.structured);
                    }
                    if !result.is_error
                        && matches!(tool.name.as_str(), "todo_write" | "todo_read")
                        && let Some(todos) = parse_todos(&result.structured)
                    {
                        self.todos = todos;
                    }
                }
                self.touch(index);
                self.approvals.retain(|modal| modal.request().call_id != result.call_id);
            }
            EventKind::ApprovalRequested { call_id, reason } => {
                if !self.approvals.iter().any(|modal| modal.request().call_id == call_id) {
                    let tool = self.tool(&call_id);
                    let request = ApprovalRequest {
                        tool_name: tool.map(|tool| tool.name.clone()),
                        arguments: tool.map_or(Value::Null, |tool| tool.arguments.clone()),
                        call_id,
                        reason,
                    };
                    self.approvals.push_back(ApprovalModal::new(request));
                }
            }
            EventKind::ApprovalResolved { call_id, approved } => {
                self.approvals.retain(|modal| modal.request().call_id != call_id);
                if !approved {
                    let name = self.tool(&call_id).map_or("tool call", |tool| tool.name.as_str());
                    self.push_notice(NoticeLevel::Info, format!("denied {name}"));
                }
            }
            EventKind::Warning { message } => match message.strip_prefix(COMPACTION_WARNING) {
                Some(detail) => {
                    self.apply_compaction_notice(
                        detail.trim(),
                        event.sequence,
                        counts_toward_context,
                    );
                }
                None => self.push_notice(NoticeLevel::Warning, message),
            },
            EventKind::Error { message, .. } => self.push_notice(NoticeLevel::Error, message),
            EventKind::Checkpoint { label } => {
                self.push_notice(NoticeLevel::Info, format!("checkpoint: {label}"));
            }
        }
        true
    }

    /// The runtime reported a compaction: describe it on the divider its summary
    /// message created (or on a new one, when no summary was persisted) and restart the
    /// context estimate from the size the runtime reported.
    fn apply_compaction_notice(&mut self, detail: &str, sequence: u64, counts: bool) {
        let (detail, _) = bounded(detail.to_owned(), MAX_NOTICE_BYTES);
        if counts && let Some(tokens) = tokens_after_compaction(&detail) {
            self.context_base = Some((tokens, sequence));
            self.context_live = 0;
        }
        let pending = self.pending_compaction.take();
        match pending.and_then(|index| self.transcript.get_mut(index).map(|entry| (index, entry))) {
            Some((index, TranscriptEntry::Compaction { detail: shown, .. })) => {
                *shown = detail;
                self.touch(index);
            }
            _ => {
                self.push_entry(TranscriptEntry::Compaction {
                    summary: String::new(),
                    detail,
                    expanded: false,
                });
            }
        }
    }

    fn apply_message(&mut self, message: Message, counts_toward_context: bool) {
        if harness_runtime::is_compaction_marker(&message) {
            // The summary replaces earlier messages in the model's view; the transcript
            // above it stays. It is not a prompt the user typed.
            let summary = harness_context::parse_summary_message(&message)
                .map_or_else(|| message.text(), |summary| summary.body);
            let (summary, _) = bounded(summary, MAX_TOOL_OUTPUT_BYTES);
            let index = self.push_entry(TranscriptEntry::Compaction {
                summary,
                detail: String::new(),
                expanded: false,
            });
            self.pending_compaction = Some(index);
            return;
        }
        if counts_toward_context {
            self.context_live =
                self.context_live.saturating_add(harness_context::estimate_message(&message));
        }
        let text = message.text();
        if message.role == Role::User
            && message.metadata.get("source").and_then(Value::as_str) == Some("hook")
        {
            let (text, _) = bounded(text, MAX_TOOL_OUTPUT_BYTES);
            self.push_entry(TranscriptEntry::HookNote { text, expanded: false });
            return;
        }
        match message.role {
            // Tool results are shown on their tool card.
            Role::Tool => {}
            Role::Assistant => {
                if let Some(index) = self.message_index.get(&message.id).copied() {
                    if let Some(TranscriptEntry::Message { text: shown, streaming, .. }) =
                        self.transcript.get_mut(index)
                    {
                        *shown = text;
                        *streaming = false;
                    }
                    self.touch(index);
                } else if !text.trim().is_empty() {
                    let index = self.assistant_entry(message.id);
                    if let Some(TranscriptEntry::Message { text: shown, streaming, .. }) =
                        self.transcript.get_mut(index)
                    {
                        *shown = text;
                        *streaming = false;
                    }
                }
            }
            Role::User | Role::System => {
                self.push_entry(TranscriptEntry::Message {
                    id: message.id,
                    role: message.role,
                    text,
                    reasoning: String::new(),
                    streaming: false,
                });
            }
        }
    }

    /// Index of the assistant entry for `id`, created (as streaming) if absent.
    fn assistant_entry(&mut self, id: MessageId) -> usize {
        if let Some(index) = self.message_index.get(&id) {
            return *index;
        }
        let index = self.push_entry(TranscriptEntry::Message {
            id,
            role: Role::Assistant,
            text: String::new(),
            reasoning: String::new(),
            streaming: true,
        });
        self.message_index.insert(id, index);
        index
    }

    fn push_entry(&mut self, entry: TranscriptEntry) -> usize {
        self.transcript.push(entry);
        self.revisions.push(self.next_revision);
        self.next_revision += 1;
        self.transcript.len() - 1
    }

    fn touch(&mut self, index: usize) {
        if let Some(revision) = self.revisions.get_mut(index) {
            *revision = self.next_revision;
            self.next_revision += 1;
        }
    }

    pub fn begin_run(&mut self) {
        if self.run_state == RunState::Idle {
            self.run_started_at = Some(self.clock);
        }
        self.run_state = RunState::Running;
        self.last_finish = None;
    }

    /// Requests cancellation only for an active run and reports whether the state changed.
    /// Queued prompts are returned to the editor instead of running after the cancel.
    pub fn cancel(&mut self) -> bool {
        if self.run_state != RunState::Running {
            return false;
        }
        self.run_state = RunState::Cancelling;
        self.unqueue_into_editor();
        true
    }

    fn unqueue_into_editor(&mut self) {
        if self.queued.is_empty() {
            return;
        }
        let mut restored: Vec<String> = self.queued.drain(..).collect();
        let draft = self.input.take();
        if !draft.trim().is_empty() {
            restored.push(draft);
        }
        self.input.set(&restored.join("\n\n"));
        self.refresh_completion();
    }

    /// Marks the local run task as finished (the shell calls this when the task returns).
    pub fn complete_run(&mut self) {
        self.finish_run();
    }

    fn finish_run(&mut self) {
        self.run_state = RunState::Idle;
        self.run_started_at = None;
        self.approvals.clear();
        for index in 0..self.transcript.len() {
            let changed = match &mut self.transcript[index] {
                TranscriptEntry::Tool(tool) if tool.state == ToolState::Running => {
                    tool.state = ToolState::Cancelled;
                    true
                }
                TranscriptEntry::Message { streaming, .. } if *streaming => {
                    *streaming = false;
                    true
                }
                _ => false,
            };
            if changed {
                self.touch(index);
            }
        }
    }

    /// Submits the editor's contents: a slash command, a prompt to run now, or a prompt
    /// queued behind the active run.
    pub fn submit(&mut self) -> Submission {
        let text = self.input.value().trim().to_owned();
        if text.is_empty() {
            return Submission::Nothing;
        }
        let custom = commands::slash_word(&text).is_some_and(|name| {
            !commands::is_builtin(name)
                && self.custom_commands.iter().any(|(custom, _)| custom == name)
        });
        if custom {
            self.record_history(&text);
            self.clear_input();
            return Submission::Custom(text);
        }
        if commands::is_command(&text) {
            return match commands::parse(&text) {
                Ok(command) if command.requires_idle() && self.run_state != RunState::Idle => {
                    self.push_notice(
                        NoticeLevel::Warning,
                        format!("{command} is unavailable while a run is active — press Esc to cancel it first"),
                    );
                    Submission::Nothing
                }
                Ok(command) => {
                    self.record_history(&text);
                    self.clear_input();
                    Submission::Command(command)
                }
                Err(error) => {
                    // The text stays in the editor so the typo can be fixed.
                    self.push_notice(NoticeLevel::Error, error.to_string());
                    Submission::Nothing
                }
            };
        }
        if self.run_state != RunState::Idle && self.queued.len() >= MAX_QUEUED_PROMPTS {
            // The text stays in the editor so it is not lost.
            self.push_notice(NoticeLevel::Warning, queue_full_message());
            return Submission::Nothing;
        }
        self.record_history(&text);
        self.clear_input();
        self.submit_prompt(text)
    }

    /// Sends a prompt that did not come straight from the editor (an expanded custom
    /// command): starts a run when idle, queues behind an active one, and reports a
    /// full queue. Empty prompts are ignored.
    pub fn submit_prompt(&mut self, prompt: String) -> Submission {
        if prompt.trim().is_empty() {
            return Submission::Nothing;
        }
        if self.run_state != RunState::Idle {
            if self.queued.len() >= MAX_QUEUED_PROMPTS {
                self.push_notice(NoticeLevel::Warning, queue_full_message());
                return Submission::Nothing;
            }
            self.queued.push_back(prompt);
            return Submission::Queued;
        }
        self.begin_run();
        self.scroll.bottom();
        Submission::Run(prompt)
    }

    /// Takes the next queued prompt once the run is idle, marking the state running.
    pub fn next_queued(&mut self) -> Option<String> {
        if self.run_state != RunState::Idle {
            return None;
        }
        let prompt = self.queued.pop_front()?;
        self.begin_run();
        self.scroll.bottom();
        Some(prompt)
    }

    fn record_history(&mut self, text: &str) {
        if self.history.push(text) {
            self.unsaved_history.push(text.to_owned());
        }
    }

    fn clear_input(&mut self) {
        self.input.clear();
        self.completion = None;
    }

    /// Prompts recorded since the last call, for the shell to persist.
    pub fn take_unsaved_history(&mut self) -> Vec<String> {
        std::mem::take(&mut self.unsaved_history)
    }

    pub fn set_history(&mut self, history: PromptHistory) {
        self.history = history;
    }

    /// Recalls the previous prompt into the editor. Returns whether anything changed.
    pub fn history_previous(&mut self) -> bool {
        let Some(entry) = self.history.older(self.input.value()).map(str::to_owned) else {
            return false;
        };
        self.input.set(&entry);
        self.completion = None;
        true
    }

    /// Recalls the next prompt (or the saved draft). Returns whether anything changed.
    pub fn history_next(&mut self) -> bool {
        let Some(entry) = self.history.newer() else { return false };
        self.input.set(&entry);
        self.completion = None;
        true
    }

    // --- history search ------------------------------------------------------------

    /// Starts a reverse search through the prompt history (Ctrl+R). The draft is kept
    /// and comes back if the search is cancelled.
    pub fn start_history_search(&mut self) {
        self.history.reset_navigation();
        self.completion = None;
        self.history_search = Some(HistorySearch::new(self.input.value()));
    }

    #[must_use]
    pub const fn history_search(&self) -> Option<&HistorySearch> {
        self.history_search.as_ref()
    }

    /// What the editor shows during a search: the matching prompt, or the draft while
    /// nothing matches.
    #[must_use]
    pub fn history_search_preview(&self) -> Option<&str> {
        let search = self.history_search.as_ref()?;
        Some(search.matched(&self.history).unwrap_or(search.draft()))
    }

    /// Applies an edit or a step to the active search, if there is one.
    pub fn update_history_search(
        &mut self,
        update: impl FnOnce(&mut HistorySearch, &PromptHistory),
    ) {
        if let Some(search) = &mut self.history_search {
            update(search, &self.history);
        }
    }

    /// Ends the search and puts the matching prompt in the editor to edit or send. With
    /// no match the draft stays as it was.
    pub fn accept_history_search(&mut self) {
        let Some(search) = self.history_search.take() else { return };
        if let Some(entry) = search.matched(&self.history).map(str::to_owned) {
            self.input.set(&entry);
        }
        self.refresh_completion();
    }

    /// Ends the search and leaves the draft untouched.
    pub fn cancel_history_search(&mut self) {
        self.history_search = None;
    }

    pub fn push_notice(&mut self, level: NoticeLevel, text: impl Into<String>) {
        let (text, _) = bounded(text.into(), MAX_NOTICE_BYTES);
        self.push_entry(TranscriptEntry::Notice { level, text });
    }

    pub fn push_diff(&mut self, title: impl Into<String>, diff: impl Into<String>) {
        let (diff, _) = bounded(diff.into(), MAX_TOOL_OUTPUT_BYTES);
        self.push_entry(TranscriptEntry::Diff { title: title.into(), diff });
    }

    /// Advances the application clock. Returns whether anything on screen is animating
    /// and therefore needs a redraw.
    pub fn tick(&mut self, now: Duration) -> bool {
        self.clock = self.clock.max(now);
        self.is_animating()
    }

    #[must_use]
    pub fn is_animating(&self) -> bool {
        self.run_state != RunState::Idle
    }

    /// The current spinner frame index.
    #[must_use]
    pub fn animation_frame(&self) -> u64 {
        (self.clock.as_millis() / ANIMATION_FRAME.as_millis()) as u64
    }

    #[must_use]
    pub const fn clock(&self) -> Duration {
        self.clock
    }

    /// How long the active run has been going.
    #[must_use]
    pub fn run_elapsed(&self) -> Option<Duration> {
        self.run_started_at.map(|started| self.clock.saturating_sub(started))
    }

    // --- completion ---------------------------------------------------------------

    /// Host-supplied slash commands as `(name, description)`, offered in the completion
    /// popup and the help overlay.
    pub fn set_custom_commands(&mut self, commands: Vec<(String, String)>) {
        self.custom_commands = Arc::new(commands);
        if self.completion.is_some() {
            self.refresh_completion();
        }
    }

    #[must_use]
    pub fn custom_commands(&self) -> &[(String, String)] {
        &self.custom_commands
    }

    pub fn set_files(&mut self, files: Arc<Vec<String>>) {
        self.files = files;
        if self.completion.is_some() {
            self.refresh_completion();
        }
    }

    /// Recomputes the completion popup; call after every edit or cursor movement.
    pub fn refresh_completion(&mut self) {
        // An item the user moved to stays highlighted while the list narrows; the
        // default highlight follows the list, whose first item is the best match.
        let selected = self
            .completion
            .as_ref()
            .filter(|popup| popup.selected > 0)
            .and_then(|popup| popup.selected_item().cloned());
        self.completion = completion::compute(&self.input, &self.files, &self.custom_commands);
        if let (Some(popup), Some(selected)) = (&mut self.completion, selected)
            && let Some(index) = popup.items.iter().position(|item| item.label == selected.label)
        {
            popup.selected = index;
        }
    }

    pub fn dismiss_completion(&mut self) {
        self.completion = None;
    }

    #[must_use]
    pub const fn completion(&self) -> Option<&Completion> {
        self.completion.as_ref()
    }

    pub fn completion_mut(&mut self) -> Option<&mut Completion> {
        self.completion.as_mut()
    }

    /// Replaces the completed word with the highlighted item. Returns whether the item
    /// is a complete command that Enter should run immediately.
    pub fn accept_completion(&mut self) -> bool {
        let Some(popup) = self.completion.take() else { return false };
        let Some(item) = popup.selected_item() else { return false };
        self.input.replace_range(popup.range.clone(), &item.replacement);
        item.runnable
    }

    // --- approvals and overlays ---------------------------------------------------

    #[must_use]
    pub fn approval(&self) -> Option<&ApprovalModal> {
        self.approvals.front()
    }

    pub fn approval_mut(&mut self) -> Option<&mut ApprovalModal> {
        self.approvals.front_mut()
    }

    /// Removes the front approval once the user's decision has been handed off.
    pub fn resolve_approval(&mut self) -> Option<ApprovalRequest> {
        self.approvals.pop_front().map(|modal| modal.request().clone())
    }

    #[must_use]
    pub const fn overlay(&self) -> &Overlay {
        &self.overlay
    }

    pub fn overlay_mut(&mut self) -> &mut Overlay {
        &mut self.overlay
    }

    pub fn set_overlay(&mut self, overlay: Overlay) {
        self.overlay = overlay;
        self.help_scroll = 0;
    }

    /// Whether the next Esc clears the prompt (the first one only armed it, so a
    /// stray Esc never throws a draft away).
    #[must_use]
    pub const fn escape_armed(&self) -> bool {
        self.escape_armed
    }

    pub(crate) fn set_escape_armed(&mut self, armed: bool) {
        self.escape_armed = armed;
    }

    /// First row of the help overlay that is shown.
    #[must_use]
    pub const fn help_scroll(&self) -> usize {
        self.help_scroll
    }

    /// Scrolls the help overlay by `rows` (negative is up). The render layer clamps the
    /// position to the help's length with [`AppState::clamp_help_scroll`].
    pub fn scroll_help(&mut self, rows: isize) {
        self.help_scroll = self.help_scroll.saturating_add_signed(rows);
    }

    pub fn clamp_help_scroll(&mut self, max: usize) {
        self.help_scroll = self.help_scroll.min(max);
    }

    // --- preferences --------------------------------------------------------------

    #[must_use]
    pub const fn theme(&self) -> &Theme {
        &self.theme
    }

    pub fn set_theme(&mut self, name: ThemeName) {
        self.theme = Theme::named(name);
    }

    pub fn set_pricing(&mut self, pricing: Option<ModelPricing>) {
        self.pricing = pricing;
        self.cost = RunCost::new();
        if self.usage != Usage::default() {
            self.cost.record(self.usage, pricing);
        }
    }

    pub fn set_context_window(&mut self, tokens: Option<u64>) {
        self.context_window = tokens.filter(|tokens| *tokens > 0);
    }

    pub fn set_git_branch(&mut self, branch: Option<String>) {
        self.git_branch = branch;
    }

    /// Records the permission mode for display. The runtime's
    /// [`Permissions`](harness_runtime::Permissions) remain the source of truth; the
    /// shell copies the mode here whenever it changes.
    pub fn set_permission_mode(&mut self, mode: PermissionMode) {
        self.permission_mode = mode;
    }

    #[must_use]
    pub const fn permission_mode(&self) -> PermissionMode {
        self.permission_mode
    }

    // --- task list ----------------------------------------------------------------

    /// The model's current task list, as last written by `todo_write`.
    #[must_use]
    pub fn todos(&self) -> &[TodoEntry] {
        &self.todos
    }

    #[must_use]
    pub fn todo_counts(&self) -> TodoCounts {
        let mut counts = TodoCounts::default();
        for todo in &self.todos {
            match todo.state {
                TodoState::Pending => counts.pending += 1,
                TodoState::InProgress => counts.in_progress += 1,
                TodoState::Completed => counts.completed += 1,
            }
        }
        counts
    }

    /// Whether the task panel shows one summary line instead of the list.
    #[must_use]
    pub const fn todos_collapsed(&self) -> bool {
        self.todos_collapsed
    }

    pub fn toggle_todos(&mut self) {
        self.todos_collapsed = !self.todos_collapsed;
    }

    /// Records where the task panel was drawn, for mouse hits.
    pub(crate) fn set_todo_rows(&mut self, first: u16, count: u16) {
        self.todo_rows = (first, count);
    }

    /// Whether a terminal row belongs to the task panel drawn in the last frame.
    #[must_use]
    pub(crate) fn is_todo_row(&self, row: u16) -> bool {
        let (first, count) = self.todo_rows;
        row >= first && row - first < count
    }

    pub fn toggle_thinking(&mut self) {
        self.show_thinking = !self.show_thinking;
    }

    pub fn toggle_tool_expansion(&mut self) {
        self.expand_tools = !self.expand_tools;
    }

    /// Toggles one expandable entry (a tool card, a compaction divider, a hook note)
    /// between its preview and its full content. Returns whether `index` names one.
    pub fn toggle_entry(&mut self, index: usize) -> bool {
        let expanded = match self.transcript.get_mut(index) {
            Some(TranscriptEntry::Tool(tool)) => &mut tool.expanded,
            Some(
                TranscriptEntry::Compaction { expanded, .. }
                | TranscriptEntry::HookNote { expanded, .. },
            ) => expanded,
            _ => return false,
        };
        *expanded = !*expanded;
        self.touch(index);
        true
    }

    // --- accessors ----------------------------------------------------------------

    #[must_use]
    pub const fn session_id(&self) -> SessionId {
        self.session_id
    }

    #[must_use]
    pub fn title(&self) -> &str {
        &self.title
    }

    #[must_use]
    pub fn workspace(&self) -> &Path {
        &self.workspace
    }

    #[must_use]
    pub fn model(&self) -> &str {
        &self.model
    }

    #[must_use]
    pub fn git_branch(&self) -> Option<&str> {
        self.git_branch.as_deref()
    }

    #[must_use]
    pub fn transcript(&self) -> &[TranscriptEntry] {
        &self.transcript
    }

    /// A number that changes whenever the entry at `index` changes.
    #[must_use]
    pub fn entry_revision(&self, index: usize) -> u64 {
        self.revisions.get(index).copied().unwrap_or(0)
    }

    /// A number that changes whenever the whole transcript is rebuilt.
    #[must_use]
    pub const fn epoch(&self) -> u64 {
        self.epoch
    }

    /// Tool calls in the order they started.
    pub fn tools(&self) -> impl Iterator<Item = &ToolStatus> {
        self.transcript.iter().filter_map(|entry| match entry {
            TranscriptEntry::Tool(tool) => Some(tool),
            _ => None,
        })
    }

    #[must_use]
    pub fn tool(&self, id: &ToolCallId) -> Option<&ToolStatus> {
        match self.transcript.get(*self.tool_index.get(id)?) {
            Some(TranscriptEntry::Tool(tool)) => Some(tool),
            _ => None,
        }
    }

    /// Text of the most recent assistant message, for `/copy`.
    #[must_use]
    pub fn last_assistant_text(&self) -> Option<&str> {
        self.transcript.iter().rev().find_map(|entry| match entry {
            TranscriptEntry::Message { role: Role::Assistant, text, .. }
                if !text.trim().is_empty() =>
            {
                Some(text.as_str())
            }
            _ => None,
        })
    }

    /// The most recent fenced code block the model wrote, for `/copy code`: the last
    /// block of the newest response that has one.
    #[must_use]
    pub fn last_code_block(&self) -> Option<String> {
        self.transcript.iter().rev().find_map(|entry| match entry {
            TranscriptEntry::Message { role: Role::Assistant, text, .. } => {
                crate::markdown::code_blocks(text).pop()
            }
            _ => None,
        })
    }

    #[must_use]
    pub const fn usage(&self) -> Usage {
        self.usage
    }

    #[must_use]
    pub const fn cost(&self) -> RunCost {
        self.cost
    }

    #[must_use]
    pub const fn pricing(&self) -> Option<ModelPricing> {
        self.pricing
    }

    /// Records the size of what is actually sent to the model: the estimated tokens of
    /// the model's view of the session (after pruning and compaction), measured by the
    /// shell whenever it holds the session. Messages that arrive later are added to it.
    pub fn set_context_view_tokens(&mut self, tokens: u64) {
        self.context_base = Some((tokens, self.last_sequence));
        self.context_live = 0;
    }

    /// Estimated tokens in the model's context: the last measured view plus what has
    /// arrived since. Before any measurement it falls back to an estimate over every
    /// message in the transcript, which overstates a compacted session.
    #[must_use]
    pub fn context_tokens(&self) -> u64 {
        self.context_base.map_or(0, |(tokens, _)| tokens).saturating_add(self.context_live)
    }

    /// Whether [`AppState::context_tokens`] starts from a measured model view rather
    /// than from the transcript-wide fallback.
    #[must_use]
    pub const fn context_is_measured(&self) -> bool {
        self.context_base.is_some()
    }

    /// Estimated share of the model's context window in use, when the window is known.
    #[must_use]
    pub fn context_percent(&self) -> Option<u8> {
        let window = self.context_window?;
        let percent = self.context_tokens().saturating_mul(100) / window;
        Some(u8::try_from(percent.min(100)).unwrap_or(100))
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
    pub const fn history(&self) -> &PromptHistory {
        &self.history
    }

    pub fn history_mut(&mut self) -> &mut PromptHistory {
        &mut self.history
    }

    /// Prompts waiting behind the active run, oldest first.
    pub fn queued(&self) -> impl ExactSizeIterator<Item = &str> {
        self.queued.iter().map(String::as_str)
    }

    #[must_use]
    pub const fn scroll(&self) -> ScrollState {
        self.scroll
    }

    pub fn scroll_mut(&mut self) -> &mut ScrollState {
        &mut self.scroll
    }

    #[must_use]
    pub const fn shows_thinking(&self) -> bool {
        self.show_thinking
    }

    #[must_use]
    pub const fn expands_tools(&self) -> bool {
        self.expand_tools
    }
}

fn queue_full_message() -> String {
    format!("{MAX_QUEUED_PROMPTS} prompts are already queued; wait for the run to catch up")
}

/// The size the runtime reports a compaction shrank the context to, from its warning
/// text (`… (about 90000 → 12000 tokens)`).
fn tokens_after_compaction(detail: &str) -> Option<u64> {
    let (_, after) = detail.rsplit_once('→')?;
    let digits: String =
        after.trim_start().chars().take_while(|character| character.is_ascii_digit()).collect();
    digits.parse().ok()
}

/// Truncates `text` to at most `limit` bytes on a character boundary.
fn bounded(mut text: String, limit: usize) -> (String, bool) {
    if text.len() <= limit {
        return (text, false);
    }
    let mut end = limit;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text.truncate(end);
    (text, true)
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

    fn type_text(state: &mut AppState, text: &str) {
        state.input_mut().insert_str(text);
        state.refresh_completion();
    }

    fn notices(state: &AppState) -> Vec<(NoticeLevel, &str)> {
        state
            .transcript()
            .iter()
            .filter_map(|entry| match entry {
                TranscriptEntry::Notice { level, text } => Some((*level, text.as_str())),
                _ => None,
            })
            .collect()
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
        assert!(matches!(
            &state.transcript()[1],
            TranscriptEntry::Message { streaming: true, text, .. } if text == "Hello, "
        ));
        let streaming_revision = state.entry_revision(1);
        state.apply(event(
            &session,
            5,
            EventKind::TextDelta { message_id: message.id, delta: "world.".into() },
        ));
        assert!(state.entry_revision(1) > streaming_revision, "each delta bumps the revision");
        assert_eq!(state.entry_revision(0), 1, "other entries keep theirs");
        state.apply(event(&session, 6, EventKind::Message(message.clone())));
        state.apply(event(
            &session,
            7,
            EventKind::RunFinished { reason: FinishReason::Completed, usage },
        ));

        assert_eq!(state.transcript().len(), 2);
        assert!(matches!(
            &state.transcript()[1],
            TranscriptEntry::Message { id, role: Role::Assistant, text, reasoning, streaming: false }
                if *id == message.id && text == "Hello, world." && reasoning == "Think"
        ));
        assert_eq!(state.last_assistant_text(), Some("Hello, world."));
        assert_eq!(state.usage(), usage);
        assert_eq!(state.run_state(), RunState::Idle);
        assert_eq!(state.last_finish(), Some(FinishReason::Completed));
    }

    #[test]
    fn tool_only_assistant_messages_do_not_create_empty_entries() {
        let session = session();
        let mut state = AppState::new(&session);
        let call = ToolCall::new("read_file", json!({"path": "a"}));
        let message = Message::assistant("").with_tool_calls(vec![call.clone()]);
        state.apply(event(&session, 1, EventKind::Message(message)));
        state.apply(event(&session, 2, EventKind::ToolCallStarted(call.clone())));
        state.apply(event(
            &session,
            3,
            EventKind::Message(Message::tool(call.id, "read_file", "x")),
        ));
        assert_eq!(state.transcript().len(), 1);
        assert!(matches!(state.transcript()[0], TranscriptEntry::Tool(_)));
    }

    #[test]
    fn tool_events_reduce_to_a_correlated_card_in_transcript_order() {
        let session = session();
        let call = ToolCall::new("read_file", json!({"path": "src/lib.rs"}));
        let mut result = ToolResult::failure(call.id.clone(), "permission denied");
        result.duration = Duration::from_millis(17);
        result.truncated = true;
        let mut state = AppState::new(&session);
        state.tick(Duration::from_secs(5));
        state.apply(event(&session, 1, EventKind::Message(Message::user("go"))));
        state.apply(event(&session, 2, EventKind::ToolCallStarted(call.clone())));
        let running = state.tool(&call.id).unwrap();
        assert_eq!(
            (running.state, running.started_at),
            (ToolState::Running, Duration::from_secs(5))
        );
        state.apply(event(&session, 3, EventKind::ToolCallFinished(result)));

        assert_eq!(state.tools().count(), 1);
        assert!(matches!(state.transcript()[1], TranscriptEntry::Tool(_)));
        let tool = state.tool(&call.id).unwrap();
        assert_eq!(tool.name, "read_file");
        assert_eq!(tool.state, ToolState::Failed);
        assert_eq!(tool.output, "permission denied");
        assert_eq!(tool.duration, Some(Duration::from_millis(17)));
        assert!(tool.truncated);
    }

    #[test]
    fn orphan_results_and_oversized_output_are_handled() {
        let session = session();
        let mut state = AppState::new(&session);
        let output = "界".repeat(MAX_TOOL_OUTPUT_BYTES);
        state.apply(event(
            &session,
            1,
            EventKind::ToolCallFinished(ToolResult::success("orphan".into(), output)),
        ));
        let tool = state.tool(&"orphan".into()).unwrap();
        assert_eq!(tool.name, "unknown tool");
        assert_eq!(tool.state, ToolState::Succeeded);
        assert!(tool.output.len() <= MAX_TOOL_OUTPUT_BYTES);
        assert!(tool.truncated);
    }

    /// Applies a finished tool call with a structured result, as the runtime emits it.
    fn finish_tool(
        state: &mut AppState,
        session: &Session,
        sequence: u64,
        name: &str,
        structured: Value,
        is_error: bool,
    ) -> ToolCallId {
        let call = ToolCall::new(name, json!({}));
        state.apply(event(session, sequence, EventKind::ToolCallStarted(call.clone())));
        let mut result = ToolResult::success(call.id.clone(), "text output");
        result.structured = structured;
        result.is_error = is_error;
        state.apply(event(session, sequence + 1, EventKind::ToolCallFinished(result)));
        call.id
    }

    #[test]
    fn the_task_list_follows_the_latest_successful_todo_write() {
        let session = session();
        let mut state = AppState::new(&session);
        assert!(state.todos().is_empty());
        let list = json!({"todos": [
            {"id": "a", "content": "Read  the\ncode", "status": "completed", "priority": "high"},
            {"id": "b", "content": "Write the fix", "status": "in_progress"},
            {"id": 3, "content": "Run the tests", "status": "pending"},
            {"id": "bad", "content": "unknown status", "status": "done"},
            {"id": "empty", "content": "   ", "status": "pending"},
            "not an object",
        ], "counts": {"pending": 1, "in_progress": 1, "completed": 1}});
        finish_tool(&mut state, &session, 1, "todo_write", list.clone(), false);
        let todos = state.todos();
        assert_eq!(todos.len(), 3, "malformed entries are skipped: {todos:?}");
        assert_eq!(
            todos[0],
            TodoEntry {
                id: "a".into(),
                content: "Read the code".into(),
                state: TodoState::Completed
            }
        );
        assert_eq!((todos[2].id.as_str(), todos[2].state), ("3", TodoState::Pending));
        assert_eq!(state.todo_counts(), TodoCounts { pending: 1, in_progress: 1, completed: 1 });
        assert_eq!(state.todo_counts().total(), 3);

        // A failed write, another tool, and a result without a list change nothing.
        finish_tool(&mut state, &session, 3, "todo_write", json!({"todos": []}), true);
        finish_tool(&mut state, &session, 5, "mcp__x__todos", json!({"todos": []}), false);
        finish_tool(&mut state, &session, 7, "todo_write", json!({"other": 1}), false);
        finish_tool(&mut state, &session, 9, "todo_write", Value::Null, false);
        assert_eq!(state.todos().len(), 3);

        // todo_read reports the same shape; an empty list clears the panel.
        finish_tool(&mut state, &session, 11, "todo_read", json!({"todos": []}), false);
        assert!(state.todos().is_empty());
    }

    #[test]
    fn sub_agent_results_keep_their_steps_usage_and_finish_reason() {
        let session = session();
        let mut state = AppState::new(&session);
        let structured = json!({
            "agent": "explore",
            "session_id": SessionId::new(),
            "finish_reason": "max_steps",
            "steps": 12,
            "usage": {"input_tokens": 9_000, "output_tokens": 400},
        });
        let id = finish_tool(&mut state, &session, 1, "task", structured, false);
        let report = state.tool(&id).unwrap().report.clone().unwrap();
        assert_eq!(report.agent, "explore");
        assert_eq!(report.steps, 12);
        assert_eq!((report.usage.input_tokens, report.usage.output_tokens), (9_000, 400));
        assert_eq!(report.finish_reason, Some(FinishReason::MaxSteps));

        // Malformed fields degrade to neutral values; other tools never get a report.
        let odd = json!({"agent": 7, "steps": "many", "usage": [], "finish_reason": "odd"});
        let id = finish_tool(&mut state, &session, 3, "task", odd, false);
        assert_eq!(
            state.tool(&id).unwrap().report,
            Some(TaskReport {
                agent: String::new(),
                steps: 0,
                usage: Usage::default(),
                finish_reason: None
            })
        );
        let id = finish_tool(&mut state, &session, 5, "task", Value::Null, true);
        assert_eq!(state.tool(&id).unwrap().report, None, "a failure has no report");
        let id = finish_tool(&mut state, &session, 7, "read_file", json!({"steps": 1}), false);
        assert_eq!(state.tool(&id).unwrap().report, None);
    }

    #[test]
    fn the_task_list_is_bounded_and_rebuilt_on_replay() {
        let session = session();
        let many: Vec<Value> = (0..MAX_TODOS + 50)
            .map(|n| json!({"id": n.to_string(), "content": "界".repeat(400), "status": "pending"}))
            .collect();
        let call = ToolCall::new("todo_write", json!({}));
        let mut result = ToolResult::success(call.id.clone(), "");
        result.structured = json!({"todos": many});
        let events = vec![
            event(&session, 1, EventKind::ToolCallStarted(call)),
            event(&session, 2, EventKind::ToolCallFinished(result)),
        ];
        let mut state = AppState::resume(&session, events.clone());
        assert_eq!(state.todos().len(), MAX_TODOS);
        assert!(state.todos().iter().all(|todo| todo.content.len() <= MAX_TODO_BYTES));

        state.toggle_todos();
        state.clear_transcript();
        assert_eq!(state.todos().len(), MAX_TODOS, "/clear hides history, not the task list");
        state.replay(events.into_iter().take(1));
        assert!(state.todos().is_empty(), "a replay starts from nothing");
        assert!(state.todos_collapsed(), "and keeps the panel preference");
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
        assert_eq!(resumed.usage(), live.usage());
        assert_eq!(resumed.run_state(), live.run_state());

        let mut reloaded = resumed;
        let epoch = reloaded.epoch();
        reloaded.input_mut().insert_str("unsent draft");
        reloaded.scroll_mut().set_max_offset(10);
        reloaded.scroll_mut().up(3);
        reloaded.replay(events);
        assert_eq!(reloaded.input().value(), "unsent draft");
        assert!(!reloaded.scroll().is_following());
        assert_eq!(reloaded.transcript(), live.transcript());
        assert!(reloaded.epoch() > epoch, "a rebuild invalidates render caches");
    }

    #[test]
    fn resuming_an_interrupted_run_closes_it_out() {
        let session = session();
        let call = ToolCall::new("run_command", json!({"command": "sleep"}));
        let message = Message::assistant("partial");
        let events = vec![
            event(&session, 1, EventKind::RunStarted { model: "mock".into() }),
            event(
                &session,
                2,
                EventKind::TextDelta { message_id: message.id, delta: "par".into() },
            ),
            event(&session, 3, EventKind::ToolCallStarted(call.clone())),
            event(
                &session,
                4,
                EventKind::ApprovalRequested { call_id: call.id.clone(), reason: "why".into() },
            ),
        ];
        let state = AppState::resume(&session, events);
        assert_eq!(state.run_state(), RunState::Idle);
        assert!(state.approval().is_none());
        assert_eq!(state.tool(&call.id).unwrap().state, ToolState::Cancelled);
        assert!(matches!(state.transcript()[0], TranscriptEntry::Message { streaming: false, .. }));
        assert!(notices(&state).iter().any(|(_, text)| text.contains("interrupted")));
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
    fn submission_runs_when_idle_and_queues_behind_an_active_run() {
        let session = session();
        let mut state = AppState::new(&session);
        assert_eq!(state.submit(), Submission::Nothing);
        type_text(&mut state, "  investigate  ");
        assert_eq!(state.submit(), Submission::Run("investigate".into()));
        assert_eq!(state.run_state(), RunState::Running);
        assert!(state.input().is_empty());

        type_text(&mut state, "second");
        assert_eq!(state.submit(), Submission::Queued);
        type_text(&mut state, "third\nline");
        assert_eq!(state.submit(), Submission::Queued);
        assert_eq!(state.queued().collect::<Vec<_>>(), ["second", "third\nline"]);
        assert_eq!(state.next_queued(), None, "nothing dequeues while running");

        state.apply(event(
            &session,
            1,
            EventKind::RunFinished { reason: FinishReason::Completed, usage: Usage::default() },
        ));
        assert_eq!(state.next_queued().as_deref(), Some("second"));
        assert_eq!(state.run_state(), RunState::Running);
        assert_eq!(state.take_unsaved_history(), ["investigate", "second", "third\nline"]);
        assert!(state.take_unsaved_history().is_empty());
    }

    #[test]
    fn the_queue_is_bounded_and_cancel_returns_it_to_the_editor() {
        let session = session();
        let mut state = AppState::new(&session);
        state.begin_run();
        for index in 0..MAX_QUEUED_PROMPTS {
            type_text(&mut state, &format!("prompt {index}"));
            assert_eq!(state.submit(), Submission::Queued);
        }
        type_text(&mut state, "one too many");
        assert_eq!(state.submit(), Submission::Nothing);
        assert_eq!(state.input().value(), "one too many", "the rejected prompt is not lost");
        assert_eq!(state.queued().len(), MAX_QUEUED_PROMPTS);

        assert!(state.cancel());
        assert!(!state.cancel());
        assert_eq!(state.run_state(), RunState::Cancelling);
        assert_eq!(state.queued().len(), 0);
        assert!(state.input().value().starts_with("prompt 0\n\nprompt 1"));
        assert!(state.input().value().ends_with("one too many"));
        state.apply(event(&session, 1, EventKind::RunCancelled));
        assert_eq!(state.run_state(), RunState::Idle);
        assert_eq!(state.last_finish(), Some(FinishReason::Cancelled));
    }

    #[test]
    fn slash_commands_are_parsed_gated_and_reported() {
        let session = session();
        let mut state = AppState::new(&session);
        type_text(&mut state, "/theme light");
        assert_eq!(state.submit(), Submission::Command(Command::Theme(Some(ThemeName::Light))));
        assert!(state.input().is_empty());

        type_text(&mut state, "/thme");
        assert_eq!(state.submit(), Submission::Nothing);
        assert_eq!(state.input().value(), "/thme", "a typo stays editable");
        assert!(notices(&state).last().unwrap().1.contains("did you mean /theme"));
        state.input_mut().clear();

        state.begin_run();
        type_text(&mut state, "/new");
        assert_eq!(state.submit(), Submission::Nothing);
        assert!(notices(&state).last().unwrap().1.contains("while a run is active"));
        state.input_mut().clear();
        type_text(&mut state, "/help");
        assert_eq!(state.submit(), Submission::Command(Command::Help));

        state.input_mut().clear();
        type_text(&mut state, "/usr/bin/env is missing");
        assert_eq!(state.submit(), Submission::Queued, "paths are prompts, not commands");
    }

    #[test]
    fn custom_commands_are_handed_to_the_shell_and_their_prompts_queue() {
        let session = session();
        let mut state = AppState::new(&session);
        state.set_custom_commands(vec![
            ("review".into(), "Review the diff".into()),
            ("team:deploy_v2".into(), "Deploy".into()),
            ("help".into(), "never reached: built-ins win".into()),
        ]);
        assert_eq!(state.custom_commands().len(), 3);

        type_text(&mut state, "/review src/lib.rs");
        assert_eq!(state.submit(), Submission::Custom("/review src/lib.rs".into()));
        assert!(state.input().is_empty());
        assert_eq!(state.run_state(), RunState::Idle, "nothing runs until it is expanded");
        assert_eq!(
            state.submit_prompt("Review src/lib.rs carefully.".into()),
            Submission::Run("Review src/lib.rs carefully.".into())
        );
        assert_eq!(state.run_state(), RunState::Running);

        // Names that are not valid built-in command names still resolve when listed.
        type_text(&mut state, "/team:deploy_v2 now");
        assert_eq!(state.submit(), Submission::Custom("/team:deploy_v2 now".into()));
        assert_eq!(state.submit_prompt("Deploy now.".into()), Submission::Queued);
        assert_eq!(state.queued().collect::<Vec<_>>(), ["Deploy now."]);
        assert_eq!(state.submit_prompt("  ".into()), Submission::Nothing);

        type_text(&mut state, "/help");
        assert_eq!(state.submit(), Submission::Command(Command::Help));
        type_text(&mut state, "/reviews");
        assert_eq!(state.submit(), Submission::Nothing, "an unlisted name is still unknown");
        assert!(notices(&state).last().unwrap().1.contains("unknown command /reviews"));
        state.input_mut().clear();

        for index in 1..MAX_QUEUED_PROMPTS {
            assert_eq!(state.submit_prompt(format!("p{index}")), Submission::Queued);
        }
        assert_eq!(state.submit_prompt("overflow".into()), Submission::Nothing);
        assert!(notices(&state).last().unwrap().1.contains("already queued"));
        assert_eq!(
            state.take_unsaved_history(),
            ["/review src/lib.rs", "/team:deploy_v2 now", "/help"],
            "the typed line is what history remembers"
        );
    }

    #[test]
    fn history_navigation_recalls_prompts_and_restores_the_draft() {
        let session = session();
        let mut state = AppState::new(&session);
        state
            .set_history(PromptHistory::from_entries(["older".to_owned(), "newer".to_owned()], 10));
        type_text(&mut state, "draft");
        assert!(state.history_previous());
        assert_eq!(state.input().value(), "newer");
        assert!(state.history_previous());
        assert_eq!(state.input().value(), "older");
        assert!(!state.history_previous());
        assert!(state.history_next());
        assert!(state.history_next());
        assert_eq!(state.input().value(), "draft");
        assert!(!state.history_next());
    }

    #[test]
    fn approvals_queue_resolve_and_clear_with_the_run() {
        let session = session();
        let mut state = AppState::new(&session);
        let first = ToolCall::new("write_file", json!({"path": "a", "content": "x"}));
        let second = ToolCall::new("run_command", json!({"command": "rm"}));
        state.apply(event(&session, 1, EventKind::RunStarted { model: "mock".into() }));
        state.apply(event(&session, 2, EventKind::ToolCallStarted(first.clone())));
        for (sequence, call) in [(3, &first), (4, &first), (5, &second)] {
            state.apply(event(
                &session,
                sequence,
                EventKind::ApprovalRequested { call_id: call.id.clone(), reason: "risky".into() },
            ));
        }
        let request = state.approval().unwrap().request();
        assert_eq!(request.tool_name.as_deref(), Some("write_file"));
        assert_eq!(request.arguments["path"], "a");
        assert_eq!(state.resolve_approval().unwrap().call_id, first.id);
        let unknown = state.approval().unwrap().request();
        assert_eq!((unknown.tool_name.as_deref(), &unknown.arguments), (None, &Value::Null));

        state.apply(event(
            &session,
            6,
            EventKind::ApprovalResolved { call_id: second.id.clone(), approved: false },
        ));
        assert!(state.approval().is_none());
        assert!(notices(&state).iter().any(|(_, text)| text.starts_with("denied")));

        state.apply(event(
            &session,
            7,
            EventKind::ApprovalRequested { call_id: second.id, reason: "again".into() },
        ));
        state.apply(event(&session, 8, EventKind::RunCancelled));
        assert!(state.approval().is_none(), "a finished run cannot be waiting for approval");
    }

    #[test]
    fn cost_and_context_estimates_track_usage() {
        let session = session();
        let mut state = AppState::new(&session);
        state.set_context_window(Some(1_000));
        assert_eq!(state.context_percent(), Some(0));
        let usage = Usage { input_tokens: 1_000_000, output_tokens: 500_000, ..Usage::default() };
        let prompt = Message::user("word ".repeat(400));
        let prompt_tokens = harness_context::estimate_message(&prompt);
        assert!((300..700).contains(&prompt_tokens), "{prompt_tokens}");
        state.apply(event(&session, 1, EventKind::Message(prompt)));
        state.apply(event(
            &session,
            2,
            EventKind::RunFinished { reason: FinishReason::Completed, usage },
        ));
        assert_eq!(state.context_tokens(), prompt_tokens, "a run's usage is not prompt size");
        assert_eq!(state.context_percent(), Some((prompt_tokens / 10) as u8));
        assert!(!state.context_is_measured());
        assert_eq!(state.cost().total_micros(), None, "unpriced usage has no total");

        state.set_pricing(Some(ModelPricing::new(2_000_000, 10_000_000, 0, 0)));
        assert_eq!(state.cost().total_micros(), Some(7_000_000));
        state.apply(event(&session, 3, EventKind::Message(Message::user("y ".repeat(40_000)))));
        assert_eq!(state.context_percent(), Some(100), "the estimate is capped");
        state.set_context_window(Some(0));
        assert_eq!(state.context_percent(), None);
    }

    fn compaction_marker(summary: &str) -> Message {
        let mut marker = harness_context::summary_message(summary, 1, "model");
        marker.metadata[harness_runtime::COMPACTION_METADATA_KEY] = json!({"kept_from": null});
        marker
    }

    #[test]
    fn a_measured_model_view_replaces_the_transcript_estimate() {
        let session = session();
        let mut state = AppState::new(&session);
        let first = Message::user("a long prompt ".repeat(200));
        let reply = Message::assistant("a long answer ".repeat(200));
        let (first_tokens, reply_tokens) =
            (harness_context::estimate_message(&first), harness_context::estimate_message(&reply));
        let events = vec![
            event(&session, 1, EventKind::Message(first)),
            event(&session, 2, EventKind::Message(reply.clone())),
        ];
        for event in events.clone() {
            state.apply(event);
        }
        assert_eq!(state.context_tokens(), first_tokens + reply_tokens);

        // The shell measured the model view (say, after a compaction): that is the base.
        state.set_context_view_tokens(120);
        assert!(state.context_is_measured());
        assert_eq!(state.context_tokens(), 120);
        let next = Message::user("and one more thing");
        let next_tokens = harness_context::estimate_message(&next);
        let later = event(&session, 3, EventKind::Message(next));
        state.apply(later.clone());
        assert_eq!(state.context_tokens(), 120 + next_tokens, "later messages add to it");

        // A lag replay re-applies every event without counting the measured ones twice.
        let mut all = events;
        all.push(later);
        state.replay(all);
        assert_eq!(state.context_tokens(), 120 + next_tokens);

        // Tool calls and results are counted once, from their messages.
        let call = ToolCall::new("read_file", json!({"path": "src/lib.rs"}));
        let assistant = Message::assistant("").with_tool_calls(vec![call.clone()]);
        let result = Message::tool(call.id.clone(), "read_file", "contents ".repeat(100));
        let expected = state.context_tokens()
            + harness_context::estimate_message(&assistant)
            + harness_context::estimate_message(&result);
        state.apply(event(&session, 4, EventKind::Message(assistant)));
        state.apply(event(&session, 5, EventKind::ToolCallStarted(call.clone())));
        state.apply(event(
            &session,
            6,
            EventKind::ToolCallFinished(ToolResult::success(call.id, "contents ".repeat(100))),
        ));
        state.apply(event(&session, 7, EventKind::Message(result)));
        assert_eq!(state.context_tokens(), expected);
    }

    #[test]
    fn a_compaction_becomes_a_divider_and_restarts_the_context_estimate() {
        let session = session();
        let mut state = AppState::new(&session);
        state.apply(event(&session, 1, EventKind::Message(Message::user("x ".repeat(5_000)))));
        let before = state.context_tokens();
        state.apply(event(
            &session,
            2,
            EventKind::Message(compaction_marker("## 1. User goals\nShip the parser fix.")),
        ));
        assert_eq!(state.context_tokens(), before, "the summary is not added on top");
        let warning =
            "context compacted: 42 earlier messages summarised (about 90000 → 1200 tokens)";
        let compacted = event(&session, 3, EventKind::Warning { message: warning.into() });
        state.apply(compacted.clone());

        assert_eq!(state.transcript().len(), 2, "one divider, no user message, no notice");
        assert_eq!(
            state.transcript()[1],
            TranscriptEntry::Compaction {
                summary: "## 1. User goals\nShip the parser fix.".into(),
                detail: "42 earlier messages summarised (about 90000 → 1200 tokens)".into(),
                expanded: false,
            }
        );
        assert!(notices(&state).is_empty());
        assert_eq!(state.context_tokens(), 1_200, "the estimate restarts from the reported size");
        assert!(state.context_is_measured());

        let revision = state.entry_revision(1);
        assert!(state.toggle_entry(1));
        assert!(matches!(
            state.transcript()[1],
            TranscriptEntry::Compaction { expanded: true, .. }
        ));
        assert!(state.entry_revision(1) > revision);

        // A warning with no persisted summary still gets a divider; a second warning
        // never overwrites an earlier divider.
        state.apply(event(
            &session,
            4,
            EventKind::Warning {
                message: "context compacted: 3 earlier messages summarised".into(),
            },
        ));
        assert_eq!(
            state.transcript()[2],
            TranscriptEntry::Compaction {
                summary: String::new(),
                detail: "3 earlier messages summarised".into(),
                expanded: false,
            }
        );
        assert_eq!(state.context_tokens(), 1_200, "an unparseable size changes nothing");

        // A newer exact measurement wins over the reported size, also across a replay.
        state.set_context_view_tokens(900);
        state.replay(vec![compacted]);
        assert_eq!(state.context_tokens(), 900);
        assert_eq!(tokens_after_compaction("(about 5 → 77 tokens)"), Some(77));
        assert_eq!(tokens_after_compaction("no numbers"), None);
    }

    #[test]
    fn hook_messages_are_notes_and_other_warnings_are_notices() {
        let session = session();
        let mut state = AppState::new(&session);
        let mut injected = Message::user("Remember: run cargo fmt before finishing.");
        injected.metadata = json!({"source": "hook"});
        state.apply(event(&session, 1, EventKind::Message(injected)));
        let mut other = Message::user("typed by the user");
        other.metadata = json!({"source": "editor"});
        state.apply(event(&session, 2, EventKind::Message(other)));
        state.apply(event(&session, 3, EventKind::Warning { message: "rate limited".into() }));
        // The prefix must match exactly; similar text is an ordinary warning.
        state.apply(event(
            &session,
            4,
            EventKind::Warning { message: "the context compacted: is not a prefix".into() },
        ));

        assert_eq!(
            state.transcript()[0],
            TranscriptEntry::HookNote {
                text: "Remember: run cargo fmt before finishing.".into(),
                expanded: false
            }
        );
        assert!(matches!(
            &state.transcript()[1],
            TranscriptEntry::Message { role: Role::User, text, .. } if text == "typed by the user"
        ));
        assert_eq!(
            notices(&state),
            [
                (NoticeLevel::Warning, "rate limited"),
                (NoticeLevel::Warning, "the context compacted: is not a prefix")
            ]
        );
        assert!(state.toggle_entry(0), "a long hook note can be expanded");
        assert!(state.context_tokens() > 0, "hook text is sent to the model, so it counts");
    }

    #[test]
    fn clear_hides_history_even_across_a_lag_replay() {
        let session = session();
        let mut state = AppState::new(&session);
        let events = vec![
            event(&session, 1, EventKind::Message(Message::user("old"))),
            event(&session, 2, EventKind::Warning { message: "old warning".into() }),
        ];
        for event in events.clone() {
            state.apply(event);
        }
        state.clear_transcript();
        assert!(state.transcript().is_empty());
        let newer = event(&session, 3, EventKind::Message(Message::user("new")));
        let mut all = events;
        all.push(newer);
        state.replay(all.clone());
        assert_eq!(state.transcript().len(), 1);
        assert!(
            matches!(&state.transcript()[0], TranscriptEntry::Message { text, .. } if text == "new")
        );
        state.replay(all.into_iter().take(2));
        assert!(state.transcript().is_empty());
    }

    #[test]
    fn finish_reasons_that_need_explaining_produce_notices() {
        let session = session();
        let mut state = AppState::new(&session);
        state.apply(event(
            &session,
            1,
            EventKind::RunFinished { reason: FinishReason::MaxSteps, usage: Usage::default() },
        ));
        assert_eq!(notices(&state)[0].0, NoticeLevel::Warning);
        assert!(notices(&state)[0].1.contains("step limit"));
        state.push_notice(NoticeLevel::Info, "x".repeat(MAX_NOTICE_BYTES * 2));
        assert_eq!(notices(&state)[1].1.len(), MAX_NOTICE_BYTES);
    }

    #[test]
    fn switching_sessions_keeps_preferences_and_the_draft() {
        let first = session();
        let second = session();
        let mut state = AppState::new(&first);
        state.set_theme(ThemeName::Light);
        state.set_history(PromptHistory::from_entries(["remembered".to_owned()], 10));
        state.toggle_thinking();
        type_text(&mut state, "draft");
        state.apply(event(&first, 1, EventKind::Message(Message::user("first session"))));
        let epoch = state.epoch();

        state.switch_session(
            &second,
            vec![event(&second, 1, EventKind::Message(Message::user("hello")))],
        );
        assert_eq!(state.session_id(), second.id);
        assert_eq!(state.theme().name, ThemeName::Light);
        assert_eq!(state.history().entries(), ["remembered"]);
        assert!(state.shows_thinking());
        assert_eq!(state.input().value(), "draft");
        assert_eq!(state.transcript().len(), 1);
        assert!(state.epoch() > epoch);
    }

    #[test]
    fn completion_follows_edits_and_accepting_replaces_the_word() {
        let session = session();
        let mut state = AppState::new(&session);
        state.set_files(Arc::new(vec!["src/lib.rs".into(), "src/main.rs".into()]));
        type_text(&mut state, "open @ma");
        assert_eq!(state.completion().unwrap().items[0].label, "src/main.rs");
        assert!(!state.accept_completion());
        assert_eq!(state.input().value(), "open @src/main.rs ");
        assert!(state.completion().is_none());

        state.input_mut().clear();
        type_text(&mut state, "/c");
        state.completion_mut().unwrap().select_next();
        type_text(&mut state, "o");
        let popup = state.completion().unwrap();
        assert_eq!(popup.selected_item().unwrap().label, "/compact [focus]", "selection is stable");
        state.completion_mut().unwrap().select_next();
        assert!(state.accept_completion(), "an argument-less command can run on accept");
        assert_eq!(state.input().value(), "/cost");
        state.dismiss_completion();
        assert!(state.completion().is_none());
    }

    #[test]
    fn tool_cards_toggle_individually_and_globally() {
        let session = session();
        let mut state = AppState::new(&session);
        let call = ToolCall::new("read_file", json!({"path": "a"}));
        state.apply(event(&session, 1, EventKind::Message(Message::user("go"))));
        state.apply(event(&session, 2, EventKind::ToolCallStarted(call.clone())));
        let revision = state.entry_revision(1);
        assert!(!state.toggle_entry(0), "messages are not expandable");
        assert!(!state.toggle_entry(99));
        assert!(state.toggle_entry(1));
        assert!(state.tool(&call.id).unwrap().expanded);
        assert!(state.entry_revision(1) > revision);
        state.toggle_tool_expansion();
        assert!(state.expands_tools());
    }

    #[test]
    fn the_clock_drives_animation_only_while_running() {
        let session = session();
        let mut state = AppState::new(&session);
        assert!(!state.tick(Duration::from_millis(500)));
        state.begin_run();
        assert!(state.tick(Duration::from_millis(900)));
        assert_eq!(state.run_elapsed(), Some(Duration::from_millis(400)));
        assert_eq!(state.animation_frame(), 11);
        state.tick(Duration::from_millis(100));
        assert_eq!(state.clock(), Duration::from_millis(900), "the clock never runs backwards");
        state.complete_run();
        assert_eq!(state.run_elapsed(), None);
    }

    #[test]
    fn session_picker_filters_and_wraps() {
        let choice = |title: &str| SessionChoice {
            id: SessionId::new(),
            title: title.into(),
            detail: String::new(),
        };
        let mut picker =
            SessionPicker::new(vec![choice("Fix parser"), choice("Add tests"), choice("fix docs")]);
        assert_eq!(picker.visible().len(), 3);
        picker.select_previous();
        assert_eq!(picker.selected(), 2);
        picker.select_next();
        assert_eq!(picker.selected(), 0);
        for character in "FIX".chars() {
            picker.push_filter(character);
        }
        let titles: Vec<&str> =
            picker.visible().iter().map(|choice| choice.title.as_str()).collect();
        assert_eq!(titles, ["Fix parser", "fix docs"]);
        picker.select_next();
        assert_eq!(picker.selected_id(), Some(picker.visible()[1].id));
        picker.push_filter('z');
        assert_eq!(picker.selected_id(), None);
        picker.pop_filter();
        assert_eq!(picker.filter(), "FIX");

        // Every term must match somewhere: title, detail, or id.
        let detailed = SessionChoice {
            id: SessionId::new(),
            title: "Refactor the store".into(),
            detail: "3d ago · 12 msgs".into(),
        };
        let id_prefix = detailed.id.to_string()[..6].to_owned();
        let mut picker = SessionPicker::new(vec![choice("Store notes"), detailed.clone()]);
        for character in "store 12 msgs".chars() {
            picker.push_filter(character);
        }
        assert_eq!(picker.visible(), [&detailed]);
        let mut picker = SessionPicker::new(vec![choice("Store notes"), detailed.clone()]);
        for character in id_prefix.chars() {
            picker.push_filter(character);
        }
        assert_eq!(picker.visible(), [&detailed], "sessions can be found by id");
    }

    #[test]
    fn scrolling_clamps_to_bounds_and_returns_to_follow_at_bottom() {
        let mut scroll = ScrollState::following();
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
        scroll.top();
        assert_eq!(scroll.offset(), 0);
        scroll.set_max_offset(30);
        assert_eq!(scroll.offset(), 0, "a scrolled-up view stays put as content grows");
        scroll.bottom();
        assert!(scroll.is_following());
        scroll.set_offset(12);
        assert_eq!((scroll.offset(), scroll.is_following()), (12, false));
        scroll.set_offset(10_000);
        assert_eq!((scroll.offset(), scroll.is_following()), (30, true));
        let mut empty = ScrollState::following();
        empty.up(3);
        assert!(empty.is_following(), "scrolling up with nothing above keeps following");
    }
}
