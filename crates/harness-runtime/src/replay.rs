use std::collections::{BTreeMap, BTreeSet, btree_map::Entry};

use chrono::{DateTime, Utc};
use harness_core::{
    ContentPart, Event, EventId, EventKind, FinishReason, Message, MessageId, RunId, Session,
    SessionId, SessionStatus, ToolCallId, Usage,
};
use serde::Deserialize;
use serde_json::Value;
use thiserror::Error;

/// The result of rebuilding a session from its durable event history.
#[derive(Clone, Debug, PartialEq)]
pub struct Replay {
    pub session: Session,
    pub recovery: Recovery,
    /// Deltas that were retained because their final assistant `Message` never arrived.
    pub recovered_streams: Vec<RecoveredStream>,
    /// Non-fatal compatibility losses. Callers needing a lossless audit must inspect these.
    pub warnings: Vec<ReplayWarning>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ReplayWarning {
    /// The envelope was validated, but the unknown payload could not affect reconstructed state.
    UnknownEvent { sequence: u64, event_type: String },
}

/// Whether every known run reached a durable terminal event.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Recovery {
    Complete,
    /// The log ends during a run. The session retains its last known running/waiting state;
    /// replay does not fabricate cancellation or failure events.
    InterruptedRun {
        run_id: RunId,
        last_sequence: u64,
        kind: InterruptionKind,
    },
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum InterruptionKind {
    AwaitingModelResponse,
    ReceivingModelResponse { message_ids: Vec<MessageId> },
    ExecutingTools { call_ids: Vec<ToolCallId> },
    WaitingForApproval { call_ids: Vec<ToolCallId> },
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RecoveredStream {
    pub run_id: RunId,
    pub message_id: MessageId,
    pub text: String,
    pub reasoning: String,
    /// Whether the run subsequently reached a terminal event without a final `Message`.
    pub terminal: bool,
}

#[derive(Clone, Debug, Error, Eq, PartialEq)]
pub enum ReplayError {
    #[error("cannot replay an empty event log")]
    EmptyLog,
    #[error("event {sequence} must create the session")]
    ExpectedSessionCreated { sequence: u64 },
    #[error("unexpected session_created event at sequence {sequence}")]
    UnexpectedSessionCreated { sequence: u64 },
    #[error("event {sequence} belongs to session {actual}, expected session {expected}")]
    SessionMismatch { sequence: u64, expected: SessionId, actual: SessionId },
    #[error("event sequence conflict: expected {expected}, got {actual}")]
    SequenceMismatch { expected: u64, actual: u64 },
    #[error("event sequence overflow after {0}")]
    SequenceOverflow(u64),
    #[error("{event} event at sequence {sequence} requires a run ID")]
    MissingRunId { sequence: u64, event: &'static str },
    #[error("session_created event at sequence {sequence} cannot belong to run {run_id}")]
    UnexpectedRunId { sequence: u64, run_id: RunId },
    #[error("run {run_id} started again at sequence {sequence}")]
    DuplicateRunStart { sequence: u64, run_id: RunId },
    #[error(
        "run {attempted} started at sequence {sequence} while run {active} has no terminal event"
    )]
    ConcurrentRuns { sequence: u64, active: RunId, attempted: RunId },
    #[error(
        "event at sequence {sequence} belongs to inactive run {run_id} (active run: {active:?})"
    )]
    RunNotActive { sequence: u64, run_id: RunId, active: Option<RunId> },
    #[error("event at sequence {sequence} occurs after terminal event for run {run_id}")]
    RunAlreadyFinished { sequence: u64, run_id: RunId },
    #[error("invalid JSON event at input index {index}: {message}")]
    InvalidJsonEvent { index: usize, message: String },
    #[error("invalid {event_type} payload at sequence {sequence}: {message}")]
    InvalidEventKind { sequence: u64, event_type: String, message: String },
}

/// Rebuilds a session by folding events in their durable order.
///
/// Sequences must start at one and be contiguous, all events must belong to one session, and
/// the first event must be `SessionCreated`. Every known run-scoped event must name the active
/// run. A run has exactly one terminal event (`RunFinished` or legacy `RunCancelled`), after
/// which no more events for that run are accepted. An unterminated final run is reported through
/// [`Recovery`] so callers can apply an explicit recovery policy.
///
/// Stream deltas are folded into provisional assistant messages in their original positions.
/// A subsequent `Message` with the same ID replaces the provisional message; otherwise the
/// partial text and reasoning are retained and reported in [`Replay::recovered_streams`].
/// Timestamps and all other rebuilt state derive only from the input events.
pub fn replay(events: &[Event]) -> Result<Replay, ReplayError> {
    if events.is_empty() {
        return Err(ReplayError::EmptyLog);
    }

    replay_inputs(events.iter().cloned().map(InputEvent::from))
}

/// Replays serialized events with forward compatibility for unknown event kinds.
///
/// Unknown kinds are skipped only after their complete envelope (including session ID and
/// sequence) is validated, and each produces a [`ReplayWarning`]. Their payloads cannot update
/// session or run state. In particular, replay never guesses whether an unknown event starts or
/// finishes a run. Malformed payloads for kinds known to this build remain hard errors rather
/// than being silently reclassified as forward-compatible events.
pub fn replay_json(events: &[Value]) -> Result<Replay, ReplayError> {
    if events.is_empty() {
        return Err(ReplayError::EmptyLog);
    }
    let inputs = events
        .iter()
        .enumerate()
        .map(|(index, value)| InputEvent::from_json(index, value))
        .collect::<Result<Vec<_>, _>>()?;
    replay_inputs(inputs)
}

fn replay_inputs(events: impl IntoIterator<Item = InputEvent>) -> Result<Replay, ReplayError> {
    let mut fold = Fold::default();
    for event in events {
        fold.apply(event)?;
    }
    fold.finish()
}

struct InputEvent {
    session_id: SessionId,
    sequence: u64,
    timestamp: DateTime<Utc>,
    run_id: Option<RunId>,
    kind: InputKind,
}

enum InputKind {
    Known(EventKind),
    Unknown(String),
}

impl From<Event> for InputEvent {
    fn from(event: Event) -> Self {
        Self {
            session_id: event.session_id,
            sequence: event.sequence,
            timestamp: event.timestamp,
            run_id: event.run_id,
            kind: InputKind::Known(event.kind),
        }
    }
}

impl InputEvent {
    fn from_json(index: usize, value: &Value) -> Result<Self, ReplayError> {
        let envelope: JsonEnvelope = serde_json::from_value(value.clone())
            .map_err(|error| ReplayError::InvalidJsonEvent { index, message: error.to_string() })?;
        let event_type =
            envelope.kind.get("type").and_then(Value::as_str).map(str::to_owned).ok_or_else(
                || ReplayError::InvalidEventKind {
                    sequence: envelope.sequence,
                    event_type: "<missing>".into(),
                    message: "kind.type must be a string".into(),
                },
            )?;
        let kind = match serde_json::from_value::<EventKind>(envelope.kind) {
            Ok(kind) => InputKind::Known(kind),
            Err(error) if is_known_event_type(&event_type) => {
                return Err(ReplayError::InvalidEventKind {
                    sequence: envelope.sequence,
                    event_type,
                    message: error.to_string(),
                });
            }
            Err(_) => InputKind::Unknown(event_type),
        };
        Ok(Self {
            session_id: envelope.session_id,
            sequence: envelope.sequence,
            timestamp: envelope.timestamp,
            run_id: envelope.run_id,
            kind,
        })
    }
}

#[derive(Deserialize)]
struct JsonEnvelope {
    #[serde(rename = "id")]
    _id: EventId,
    session_id: SessionId,
    sequence: u64,
    timestamp: DateTime<Utc>,
    #[serde(default)]
    run_id: Option<RunId>,
    kind: Value,
}

struct Fold {
    session_id: Option<SessionId>,
    session: Option<Session>,
    active: Option<RunState>,
    finished_runs: BTreeSet<RunId>,
    recovered_streams: Vec<RecoveredStream>,
    warnings: Vec<ReplayWarning>,
    next_sequence: u64,
    last_sequence: u64,
}

struct RunState {
    id: RunId,
    pending: BTreeMap<MessageId, PendingStream>,
    pending_order: Vec<MessageId>,
    open_tools: BTreeSet<ToolCallId>,
    approvals: BTreeSet<ToolCallId>,
}

#[derive(Default)]
struct PendingStream {
    message_index: usize,
    text: String,
    reasoning: String,
}

impl Fold {
    fn apply(&mut self, event: InputEvent) -> Result<(), ReplayError> {
        self.validate_envelope(&event)?;
        let is_session_created =
            matches!(event.kind, InputKind::Known(EventKind::SessionCreated { .. }));
        if self.next_sequence == 1 && !is_session_created {
            return Err(ReplayError::ExpectedSessionCreated { sequence: event.sequence });
        }
        if self.next_sequence != 1 && is_session_created {
            return Err(ReplayError::UnexpectedSessionCreated { sequence: event.sequence });
        }

        match &event.kind {
            InputKind::Known(kind) => self.apply_kind(&event, kind)?,
            InputKind::Unknown(event_type) => {
                self.warnings.push(ReplayWarning::UnknownEvent {
                    sequence: event.sequence,
                    event_type: event_type.clone(),
                });
            }
        }
        let next =
            event.sequence.checked_add(1).ok_or(ReplayError::SequenceOverflow(event.sequence))?;
        let session = self.session.as_mut().expect("session created before folding events");
        session.next_sequence = next;
        session.updated_at = event.timestamp;
        self.next_sequence = next;
        self.last_sequence = event.sequence;
        Ok(())
    }

    fn validate_envelope(&self, event: &InputEvent) -> Result<(), ReplayError> {
        if event.sequence != self.next_sequence {
            return Err(ReplayError::SequenceMismatch {
                expected: self.next_sequence,
                actual: event.sequence,
            });
        }
        if let Some(expected) = self.session_id {
            if event.session_id != expected {
                return Err(ReplayError::SessionMismatch {
                    sequence: event.sequence,
                    expected,
                    actual: event.session_id,
                });
            }
        }
        Ok(())
    }

    fn apply_kind(&mut self, event: &InputEvent, kind: &EventKind) -> Result<(), ReplayError> {
        if let EventKind::SessionCreated { title, workspace, model } = kind {
            if let Some(run_id) = event.run_id {
                return Err(ReplayError::UnexpectedRunId { sequence: event.sequence, run_id });
            }
            self.session_id = Some(event.session_id);
            self.session = Some(Session {
                id: event.session_id,
                title: title.clone(),
                workspace: workspace.clone(),
                model: model.clone(),
                status: SessionStatus::Idle,
                created_at: event.timestamp,
                updated_at: event.timestamp,
                messages: Vec::new(),
                usage: Usage::default(),
                next_sequence: 1,
                // The parent link is snapshot metadata; the event log of a
                // session describes only that session.
                parent_id: None,
            });
            return Ok(());
        }

        if matches!(kind, EventKind::RunStarted { .. }) {
            return self.start_run(event, kind);
        }

        let required = requires_run(kind);
        let run_id = match (event.run_id, required) {
            (Some(run_id), _) => run_id,
            (None, true) => {
                return Err(ReplayError::MissingRunId {
                    sequence: event.sequence,
                    event: event_name(kind),
                });
            }
            (None, false) => return Ok(()),
        };
        self.ensure_active(event.sequence, run_id)?;

        match kind {
            EventKind::RunFinished { reason, usage } => {
                self.finish_run(run_id, true);
                let session = self.session.as_mut().expect("session exists during a run");
                session.status = match reason {
                    FinishReason::ProviderError | FinishReason::ToolError => SessionStatus::Failed,
                    _ => SessionStatus::Idle,
                };
                session.usage.accumulate(*usage);
            }
            EventKind::RunCancelled => {
                self.finish_run(run_id, true);
                self.session.as_mut().expect("session exists during a run").status =
                    SessionStatus::Idle;
            }
            EventKind::Message(message) => {
                let pending =
                    self.active.as_mut().expect("active run validated").pending.remove(&message.id);
                let session = self.session.as_mut().expect("session exists during a run");
                if let Some(pending) = pending {
                    session.messages[pending.message_index] = message.clone();
                    session.updated_at = event.timestamp;
                } else {
                    session.push(message.clone());
                    session.updated_at = event.timestamp;
                }
            }
            EventKind::TextDelta { message_id, delta } => {
                self.apply_delta(event.timestamp, run_id, *message_id, Delta::Text(delta));
            }
            EventKind::ReasoningDelta { message_id, delta } => {
                self.apply_delta(event.timestamp, run_id, *message_id, Delta::Reasoning(delta));
            }
            EventKind::ToolCallStarted(call) => {
                self.active
                    .as_mut()
                    .expect("active run validated")
                    .open_tools
                    .insert(call.id.clone());
            }
            EventKind::ToolCallFinished(result) => {
                self.active
                    .as_mut()
                    .expect("active run validated")
                    .open_tools
                    .remove(&result.call_id);
            }
            EventKind::ApprovalRequested { call_id, .. } => {
                self.active
                    .as_mut()
                    .expect("active run validated")
                    .approvals
                    .insert(call_id.clone());
                self.session.as_mut().expect("session exists during a run").status =
                    SessionStatus::WaitingForApproval;
            }
            EventKind::ApprovalResolved { call_id, .. } => {
                let run = self.active.as_mut().expect("active run validated");
                run.approvals.remove(call_id);
                self.session.as_mut().expect("session exists during a run").status =
                    if run.approvals.is_empty() {
                        SessionStatus::Running
                    } else {
                        SessionStatus::WaitingForApproval
                    };
            }
            EventKind::Warning { .. } | EventKind::Error { .. } | EventKind::Checkpoint { .. } => {}
            EventKind::SessionCreated { .. } | EventKind::RunStarted { .. } => {
                unreachable!("session and run start events handled above")
            }
        }
        Ok(())
    }

    fn start_run(&mut self, event: &InputEvent, kind: &EventKind) -> Result<(), ReplayError> {
        let EventKind::RunStarted { model } = kind else {
            unreachable!("only called for run starts")
        };
        let run_id = event
            .run_id
            .ok_or(ReplayError::MissingRunId { sequence: event.sequence, event: "run_started" })?;
        if self.finished_runs.contains(&run_id) {
            return Err(ReplayError::RunAlreadyFinished { sequence: event.sequence, run_id });
        }
        if let Some(active) = &self.active {
            return if active.id == run_id {
                Err(ReplayError::DuplicateRunStart { sequence: event.sequence, run_id })
            } else {
                Err(ReplayError::ConcurrentRuns {
                    sequence: event.sequence,
                    active: active.id,
                    attempted: run_id,
                })
            };
        }

        self.active = Some(RunState {
            id: run_id,
            pending: BTreeMap::new(),
            pending_order: Vec::new(),
            open_tools: BTreeSet::new(),
            approvals: BTreeSet::new(),
        });
        let session = self.session.as_mut().expect("session created before a run");
        session.model = model.clone();
        session.status = SessionStatus::Running;
        Ok(())
    }

    fn ensure_active(&self, sequence: u64, run_id: RunId) -> Result<(), ReplayError> {
        if self.finished_runs.contains(&run_id) {
            return Err(ReplayError::RunAlreadyFinished { sequence, run_id });
        }
        if self.active.as_ref().is_some_and(|active| active.id == run_id) {
            return Ok(());
        }
        Err(ReplayError::RunNotActive {
            sequence,
            run_id,
            active: self.active.as_ref().map(|active| active.id),
        })
    }

    fn apply_delta(
        &mut self,
        timestamp: DateTime<Utc>,
        run_id: RunId,
        message_id: MessageId,
        delta: Delta<'_>,
    ) {
        let run = self.active.as_mut().expect("active run validated");
        if let Entry::Vacant(entry) = run.pending.entry(message_id) {
            let session = self.session.as_mut().expect("session exists during a run");
            let message_index = session.messages.len();
            let mut message = Message::assistant("");
            message.id = message_id;
            message.created_at = timestamp;
            session.push(message);
            session.updated_at = timestamp;
            entry.insert(PendingStream { message_index, ..PendingStream::default() });
            run.pending_order.push(message_id);
        }

        let stream = run.pending.get_mut(&message_id).expect("pending stream inserted");
        match delta {
            Delta::Text(delta) => stream.text.push_str(delta),
            Delta::Reasoning(delta) => stream.reasoning.push_str(delta),
        }
        let text = stream.text.clone();
        self.session.as_mut().expect("session exists during a run").messages
            [stream.message_index]
            .content = vec![ContentPart::text(text)];
        debug_assert_eq!(run.id, run_id);
    }

    fn finish_run(&mut self, run_id: RunId, terminal: bool) {
        let mut run = self.active.take().expect("active run validated");
        self.recover_pending(&mut run, terminal);
        self.finished_runs.insert(run_id);
    }

    fn recover_pending(&mut self, run: &mut RunState, terminal: bool) {
        for message_id in run.pending_order.drain(..) {
            if let Some(stream) = run.pending.remove(&message_id) {
                self.recovered_streams.push(RecoveredStream {
                    run_id: run.id,
                    message_id,
                    text: stream.text,
                    reasoning: stream.reasoning,
                    terminal,
                });
            }
        }
    }

    fn finish(mut self) -> Result<Replay, ReplayError> {
        let recovery = if let Some(mut active) = self.active.take() {
            let run_id = active.id;
            let kind = if !active.approvals.is_empty() {
                InterruptionKind::WaitingForApproval {
                    call_ids: active.approvals.iter().cloned().collect(),
                }
            } else if !active.open_tools.is_empty() {
                InterruptionKind::ExecutingTools {
                    call_ids: active.open_tools.iter().cloned().collect(),
                }
            } else if active.pending.is_empty() {
                InterruptionKind::AwaitingModelResponse
            } else {
                InterruptionKind::ReceivingModelResponse {
                    message_ids: active
                        .pending_order
                        .iter()
                        .filter(|id| active.pending.contains_key(*id))
                        .copied()
                        .collect(),
                }
            };
            self.recover_pending(&mut active, false);
            Recovery::InterruptedRun { run_id, last_sequence: self.last_sequence, kind }
        } else {
            Recovery::Complete
        };

        Ok(Replay {
            session: self.session.expect("non-empty replay creates a session"),
            recovery,
            recovered_streams: self.recovered_streams,
            warnings: self.warnings,
        })
    }
}

impl Default for Fold {
    fn default() -> Self {
        Self {
            session_id: None,
            session: None,
            active: None,
            finished_runs: BTreeSet::new(),
            recovered_streams: Vec::new(),
            warnings: Vec::new(),
            next_sequence: 1,
            last_sequence: 0,
        }
    }
}

enum Delta<'a> {
    Text(&'a str),
    Reasoning(&'a str),
}

fn is_known_event_type(event_type: &str) -> bool {
    matches!(
        event_type,
        "session_created"
            | "run_started"
            | "run_finished"
            | "run_cancelled"
            | "message"
            | "text_delta"
            | "reasoning_delta"
            | "tool_call_started"
            | "tool_call_finished"
            | "approval_requested"
            | "approval_resolved"
            | "warning"
            | "error"
            | "checkpoint"
    )
}

fn requires_run(kind: &EventKind) -> bool {
    !matches!(
        kind,
        EventKind::SessionCreated { .. } | EventKind::Warning { .. } | EventKind::Checkpoint { .. }
    )
}

fn event_name(kind: &EventKind) -> &'static str {
    match kind {
        EventKind::SessionCreated { .. } => "session_created",
        EventKind::RunStarted { .. } => "run_started",
        EventKind::RunFinished { .. } => "run_finished",
        EventKind::RunCancelled => "run_cancelled",
        EventKind::Message(_) => "message",
        EventKind::TextDelta { .. } => "text_delta",
        EventKind::ReasoningDelta { .. } => "reasoning_delta",
        EventKind::ToolCallStarted(_) => "tool_call_started",
        EventKind::ToolCallFinished(_) => "tool_call_finished",
        EventKind::ApprovalRequested { .. } => "approval_requested",
        EventKind::ApprovalResolved { .. } => "approval_resolved",
        EventKind::Warning { .. } => "warning",
        EventKind::Error { .. } => "error",
        EventKind::Checkpoint { .. } => "checkpoint",
    }
}

#[cfg(test)]
mod tests {
    use harness_core::{Role, ToolCall, ToolResult};
    use serde_json::json;

    use super::*;

    struct Events {
        session_id: SessionId,
        run_id: RunId,
        next_sequence: u64,
        values: Vec<Event>,
    }

    impl Events {
        fn new() -> Self {
            let mut events = Self {
                session_id: SessionId::new(),
                run_id: RunId::new(),
                next_sequence: 1,
                values: Vec::new(),
            };
            events.push(
                None,
                EventKind::SessionCreated {
                    title: "New session".into(),
                    workspace: "/workspace".into(),
                    model: "initial".into(),
                },
            );
            events
        }

        fn start(&mut self) {
            self.push(Some(self.run_id), EventKind::RunStarted { model: "test-model".into() });
        }

        fn push(&mut self, run_id: Option<RunId>, kind: EventKind) -> &Event {
            let mut event = Event::new(self.session_id, self.next_sequence, kind);
            event.run_id = run_id;
            self.next_sequence += 1;
            self.values.push(event);
            self.values.last().unwrap()
        }
    }

    #[test]
    fn complete_log_is_deterministic_and_supersedes_stream_deltas() {
        let mut events = Events::new();
        events.start();
        events.push(Some(events.run_id), EventKind::Message(Message::user("Fix the harness")));
        let message_id = MessageId::new();
        events.push(
            Some(events.run_id),
            EventKind::TextDelta { message_id, delta: "partial".into() },
        );
        let mut assistant = Message::assistant("complete");
        assistant.id = message_id;
        events.push(Some(events.run_id), EventKind::Message(assistant));
        events.push(
            Some(events.run_id),
            EventKind::RunFinished {
                reason: FinishReason::Completed,
                usage: Usage { input_tokens: 10, output_tokens: 4, ..Usage::default() },
            },
        );

        let first = replay(&events.values).unwrap();
        let second = replay(&events.values).unwrap();
        assert_eq!(first, second);
        assert_eq!(first.recovery, Recovery::Complete);
        assert!(first.recovered_streams.is_empty());
        assert_eq!(first.session.messages.len(), 2);
        assert_eq!(first.session.messages[1].text(), "complete");
        assert_eq!(first.session.title, "Fix the harness");
        assert_eq!(first.session.model, "test-model");
        assert_eq!(first.session.status, SessionStatus::Idle);
        assert_eq!(first.session.usage.total(), 14);
        assert_eq!(first.session.next_sequence, 7);
        assert_eq!(first.session.created_at, events.values[0].timestamp);
        assert_eq!(first.session.updated_at, events.values[5].timestamp);
    }

    #[test]
    fn json_replay_matches_typed_replay_and_surfaces_unknown_events() {
        let mut events = Events::new();
        events.start();
        events.push(Some(events.run_id), EventKind::RunCancelled);
        let known_json = events
            .values
            .iter()
            .map(|event| serde_json::to_value(event).unwrap())
            .collect::<Vec<_>>();
        assert_eq!(replay_json(&known_json).unwrap(), replay(&events.values).unwrap());

        let mut with_unknown = known_json;
        let mut unknown = with_unknown[2].clone();
        unknown["kind"] = json!({
            "type": "future_provider_trace",
            "data": {"vendor": "example", "payload": [1, 2, 3]}
        });
        with_unknown[2]["sequence"] = json!(4);
        with_unknown.insert(2, unknown);

        let replayed = replay_json(&with_unknown).unwrap();
        assert_eq!(replayed.recovery, Recovery::Complete);
        assert_eq!(replayed.session.status, SessionStatus::Idle);
        assert_eq!(replayed.session.next_sequence, 5);
        assert_eq!(
            replayed.warnings,
            vec![ReplayWarning::UnknownEvent {
                sequence: 3,
                event_type: "future_provider_trace".into(),
            }]
        );
    }

    #[test]
    fn json_replay_rejects_malformed_known_and_invalid_unknown_envelopes() {
        let events = Events::new();
        let mut malformed = serde_json::to_value(&events.values[0]).unwrap();
        malformed["kind"]["data"]["title"] = Value::Null;
        assert!(matches!(
            replay_json(&[malformed]),
            Err(ReplayError::InvalidEventKind {
                sequence: 1,
                ref event_type,
                ..
            }) if event_type == "session_created"
        ));

        let mut unknown = serde_json::to_value(&events.values[0]).unwrap();
        unknown["kind"] = json!({"type": "future_checkpoint", "data": {}});
        unknown["sequence"] = json!(3);
        assert_eq!(
            replay_json(&[serde_json::to_value(&events.values[0]).unwrap(), unknown.clone()]),
            Err(ReplayError::SequenceMismatch { expected: 2, actual: 3 })
        );

        unknown["id"] = json!("not-an-event-id");
        assert!(matches!(
            replay_json(&[unknown]),
            Err(ReplayError::InvalidJsonEvent { index: 0, .. })
        ));
    }

    #[test]
    fn validates_session_and_contiguous_sequences() {
        let events = Events::new();
        assert!(matches!(replay(&[]), Err(ReplayError::EmptyLog)));

        let mut wrong_first = events.values.clone();
        wrong_first[0].kind = EventKind::RunCancelled;
        assert_eq!(replay(&wrong_first), Err(ReplayError::ExpectedSessionCreated { sequence: 1 }));

        let mut gap = events.values.clone();
        gap[0].sequence = 2;
        assert_eq!(replay(&gap), Err(ReplayError::SequenceMismatch { expected: 1, actual: 2 }));

        let mut other_session = events.values.clone();
        other_session[0].session_id = SessionId::new();
        // The first event establishes the session; a later event must retain that identity.
        let mut pair = events.values.clone();
        pair[0].run_id = None;
        let mut second = pair[0].clone();
        second.sequence = 2;
        second.session_id = other_session[0].session_id;
        second.kind = EventKind::Checkpoint { label: "other".into() };
        pair.push(second);
        assert!(matches!(replay(&pair), Err(ReplayError::SessionMismatch { sequence: 2, .. })));
    }

    #[test]
    fn validates_run_membership_and_terminal_invariants() {
        let mut missing_run = Events::new();
        missing_run.push(None, EventKind::RunCancelled);
        assert_eq!(
            replay(&missing_run.values),
            Err(ReplayError::MissingRunId { sequence: 2, event: "run_cancelled" })
        );

        let mut wrong_run = Events::new();
        wrong_run.start();
        wrong_run.push(Some(RunId::new()), EventKind::RunCancelled);
        assert!(matches!(replay(&wrong_run.values), Err(ReplayError::RunNotActive { .. })));

        let mut duplicate_terminal = Events::new();
        duplicate_terminal.start();
        duplicate_terminal.push(Some(duplicate_terminal.run_id), EventKind::RunCancelled);
        duplicate_terminal.push(
            Some(duplicate_terminal.run_id),
            EventKind::RunFinished { reason: FinishReason::Completed, usage: Usage::default() },
        );
        assert_eq!(
            replay(&duplicate_terminal.values),
            Err(ReplayError::RunAlreadyFinished { sequence: 4, run_id: duplicate_terminal.run_id })
        );

        let mut late_event = Events::new();
        late_event.start();
        late_event.push(Some(late_event.run_id), EventKind::RunCancelled);
        late_event
            .push(Some(late_event.run_id), EventKind::Message(Message::assistant("too late")));
        assert_eq!(
            replay(&late_event.values),
            Err(ReplayError::RunAlreadyFinished { sequence: 4, run_id: late_event.run_id })
        );
    }

    #[test]
    fn rejects_overlapping_and_repeated_run_starts() {
        let mut duplicate = Events::new();
        duplicate.start();
        duplicate.start();
        assert_eq!(
            replay(&duplicate.values),
            Err(ReplayError::DuplicateRunStart { sequence: 3, run_id: duplicate.run_id })
        );

        let mut concurrent = Events::new();
        concurrent.start();
        let attempted = RunId::new();
        concurrent.push(Some(attempted), EventKind::RunStarted { model: "other".into() });
        assert_eq!(
            replay(&concurrent.values),
            Err(ReplayError::ConcurrentRuns { sequence: 3, active: concurrent.run_id, attempted })
        );
    }

    #[test]
    fn recovers_partial_terminal_stream_without_fabricating_a_final_message() {
        let mut events = Events::new();
        events.start();
        let message_id = MessageId::new();
        events.push(
            Some(events.run_id),
            EventKind::TextDelta { message_id, delta: "partial ".into() },
        );
        events.push(Some(events.run_id), EventKind::TextDelta { message_id, delta: "text".into() });
        events.push(
            Some(events.run_id),
            EventKind::ReasoningDelta { message_id, delta: "thinking".into() },
        );
        events.push(
            Some(events.run_id),
            EventKind::RunFinished { reason: FinishReason::ProviderError, usage: Usage::default() },
        );

        let replayed = replay(&events.values).unwrap();
        assert_eq!(replayed.recovery, Recovery::Complete);
        assert_eq!(replayed.session.status, SessionStatus::Failed);
        assert_eq!(replayed.session.messages.len(), 1);
        assert_eq!(replayed.session.messages[0].role, Role::Assistant);
        assert_eq!(replayed.session.messages[0].id, message_id);
        assert_eq!(replayed.session.messages[0].text(), "partial text");
        assert_eq!(
            replayed.recovered_streams,
            vec![RecoveredStream {
                run_id: events.run_id,
                message_id,
                text: "partial text".into(),
                reasoning: "thinking".into(),
                terminal: true,
            }]
        );
    }

    #[test]
    fn classifies_unterminated_stream_and_preserves_running_state() {
        let mut events = Events::new();
        events.start();
        let message_id = MessageId::new();
        events.push(
            Some(events.run_id),
            EventKind::TextDelta { message_id, delta: "unfinished".into() },
        );

        let replayed = replay(&events.values).unwrap();
        assert_eq!(replayed.session.status, SessionStatus::Running);
        assert_eq!(
            replayed.recovery,
            Recovery::InterruptedRun {
                run_id: events.run_id,
                last_sequence: 3,
                kind: InterruptionKind::ReceivingModelResponse { message_ids: vec![message_id] },
            }
        );
        assert_eq!(replayed.session.messages[0].text(), "unfinished");
        assert!(!replayed.recovered_streams[0].terminal);
    }

    #[test]
    fn classifies_interrupted_tools_and_approvals() {
        let call = ToolCall::new("read_file", json!({"path": "README.md"}));
        let mut tool_events = Events::new();
        tool_events.start();
        tool_events.push(Some(tool_events.run_id), EventKind::ToolCallStarted(call.clone()));
        let replayed = replay(&tool_events.values).unwrap();
        assert_eq!(
            replayed.recovery,
            Recovery::InterruptedRun {
                run_id: tool_events.run_id,
                last_sequence: 3,
                kind: InterruptionKind::ExecutingTools { call_ids: vec![call.id.clone()] },
            }
        );

        let mut approval_events = Events::new();
        approval_events.start();
        approval_events.push(
            Some(approval_events.run_id),
            EventKind::ApprovalRequested {
                call_id: call.id.clone(),
                reason: "inspect access".into(),
            },
        );
        let replayed = replay(&approval_events.values).unwrap();
        assert_eq!(replayed.session.status, SessionStatus::WaitingForApproval);
        assert_eq!(
            replayed.recovery,
            Recovery::InterruptedRun {
                run_id: approval_events.run_id,
                last_sequence: 3,
                kind: InterruptionKind::WaitingForApproval { call_ids: vec![call.id.clone()] },
            }
        );
    }

    #[test]
    fn finished_tool_is_not_reported_as_interrupted() {
        let call = ToolCall::new("read_file", json!({}));
        let mut events = Events::new();
        events.start();
        events.push(Some(events.run_id), EventKind::ToolCallStarted(call.clone()));
        events.push(
            Some(events.run_id),
            EventKind::ToolCallFinished(ToolResult::success(call.id.clone(), "contents")),
        );
        assert_eq!(
            replay(&events.values).unwrap().recovery,
            Recovery::InterruptedRun {
                run_id: events.run_id,
                last_sequence: 4,
                kind: InterruptionKind::AwaitingModelResponse,
            }
        );
    }
}
