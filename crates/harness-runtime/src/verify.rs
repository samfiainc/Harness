//! Independent integrity and lifecycle checks for persisted event transcripts.
//!
//! Hashing uses the events' canonical JSON representation. The transcript hash
//! is a SHA-256 chain over individual event hashes, so consumers can compare it
//! with a digest obtained from a separate trusted source.

use std::collections::BTreeMap;

use harness_core::{
    Event, EventId, EventKind, FinishReason, MessageId, Role, RunId, Session, SessionId,
    SessionStatus, ToolCall, ToolCallId, ToolResult, Usage,
};
use serde::Serialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use thiserror::Error;

const EVENT_HASH_DOMAIN: &[u8] = b"harness.event.sha256.v1\0";
const TRANSCRIPT_HASH_DOMAIN: &[u8] = b"harness.transcript.sha256.v1\0";

/// The content digest of one event in a transcript.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EventHash {
    pub event_id: EventId,
    pub sequence: u64,
    pub hash: String,
}

/// A machine-readable category for a verification failure.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum IssueCode {
    HashMismatch,
    ConflictingEventHash,
    DuplicateEventId,
    SessionMismatch,
    SequenceMismatch,
    MissingRunId,
    MissingRunStart,
    DuplicateRunStart,
    MissingTerminal,
    MultipleTerminals,
    EventAfterTerminal,
    UndeclaredToolCall,
    ToolCallMismatch,
    DuplicateToolCall,
    ToolResultWithoutCall,
    DuplicateToolResult,
    MissingToolResult,
    ToolMessageWithoutResult,
    ToolMessageMismatch,
    DuplicateToolMessage,
    MissingToolMessage,
    TranscriptMismatch,
}

/// One integrity or lifecycle failure, located within the transcript when possible.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VerificationIssue {
    pub code: IssueCode,
    pub event_id: Option<EventId>,
    pub sequence: Option<u64>,
    pub run_id: Option<RunId>,
    pub call_id: Option<ToolCallId>,
    pub message: String,
}

impl VerificationIssue {
    fn at(code: IssueCode, event: &Event, message: impl Into<String>) -> Self {
        Self {
            code,
            event_id: Some(event.id),
            sequence: Some(event.sequence),
            run_id: event.run_id,
            call_id: None,
            message: message.into(),
        }
    }

    fn global(code: IssueCode, message: impl Into<String>) -> Self {
        Self {
            code,
            event_id: None,
            sequence: None,
            run_id: None,
            call_id: None,
            message: message.into(),
        }
    }

    fn for_run(code: IssueCode, run_id: RunId, message: impl Into<String>) -> Self {
        Self { run_id: Some(run_id), ..Self::global(code, message) }
    }
}

/// A session field that can be reconstructed from events.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SnapshotField {
    Title,
    Workspace,
    Model,
    Status,
    Messages,
    Usage,
    NextSequence,
}

/// A structured difference between event-derived state and a stored snapshot.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SnapshotDivergence {
    pub field: SnapshotField,
    pub replayed: Value,
    pub snapshot: Value,
}

/// All findings from a read-only verification pass.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VerificationReport {
    pub transcript_hash: String,
    pub event_hashes: Vec<EventHash>,
    pub recomputed_usage: Usage,
    pub issues: Vec<VerificationIssue>,
    pub snapshot_divergences: Vec<SnapshotDivergence>,
}

impl VerificationReport {
    /// Returns `true` only when no integrity, lifecycle, or snapshot failures were found.
    #[must_use]
    pub fn is_valid(&self) -> bool {
        self.issues.is_empty() && self.snapshot_divergences.is_empty()
    }
}

/// Serialization failed while hashing events or encoding a snapshot divergence.
#[derive(Debug, Error)]
#[error("failed to canonicalize verification data as JSON: {0}")]
pub struct VerificationError(#[from] serde_json::Error);

/// Hash one event, including its identity, sequence, timestamp, and payload.
///
/// The digest is lowercase hexadecimal SHA-256 over a versioned domain separator,
/// a length prefix, and the event's JSON representation.
pub fn event_hash(event: &Event) -> Result<String, VerificationError> {
    event_digest(event).map(|digest| encode_hex(&digest))
}

/// Compute the chained hash of an event transcript in its supplied order.
pub fn transcript_hash(events: &[Event]) -> Result<String, VerificationError> {
    hash_events(events).map(|(_, hash)| hash)
}

/// Verify transcript integrity, run lifecycles, tool correlation, and usage.
pub fn verify_transcript(events: &[Event]) -> Result<VerificationReport, VerificationError> {
    verify_inner(events, None, None)
}

/// Verify a transcript and compare its chained hash with a trusted expected value.
pub fn verify_transcript_with_hash(
    events: &[Event],
    expected_hash: &str,
) -> Result<VerificationReport, VerificationError> {
    verify_inner(events, None, Some(expected_hash))
}

/// Verify a transcript and compare a stored session snapshot with event-derived state.
///
/// Timestamps are intentionally excluded because the current runtime does not derive
/// them deterministically from event timestamps. Legacy logs without `SessionCreated`
/// retain the snapshot's initial workspace and model.
pub fn verify_session(
    snapshot: &Session,
    events: &[Event],
) -> Result<VerificationReport, VerificationError> {
    verify_inner(events, Some(snapshot), None)
}

/// Verify a session and compare its transcript hash with a trusted expected value.
pub fn verify_session_with_hash(
    snapshot: &Session,
    events: &[Event],
    expected_hash: &str,
) -> Result<VerificationReport, VerificationError> {
    verify_inner(events, Some(snapshot), Some(expected_hash))
}

fn verify_inner(
    events: &[Event],
    snapshot: Option<&Session>,
    expected_hash: Option<&str>,
) -> Result<VerificationReport, VerificationError> {
    let (event_hashes, transcript_hash) = hash_events(events)?;
    let expected_session =
        snapshot.map_or_else(|| events.first().map(|event| event.session_id), |s| Some(s.id));
    let mut issues = verify_envelopes(events, &event_hashes, expected_session);
    let recomputed_usage = verify_runs(events, &mut issues);
    if let Some(expected) = expected_hash {
        if expected != transcript_hash {
            issues.push(VerificationIssue::global(
                IssueCode::HashMismatch,
                format!("expected transcript hash {expected}, computed {transcript_hash}"),
            ));
        }
    }
    let snapshot_divergences = match snapshot {
        Some(snapshot) => compare_snapshot(snapshot, events)?,
        None => Vec::new(),
    };
    Ok(VerificationReport {
        transcript_hash,
        event_hashes,
        recomputed_usage,
        issues,
        snapshot_divergences,
    })
}

fn event_digest(event: &Event) -> Result<[u8; 32], VerificationError> {
    let json = serde_json::to_vec(event)?;
    let mut hasher = Sha256::new();
    hasher.update(EVENT_HASH_DOMAIN);
    hasher.update(u64::try_from(json.len()).unwrap_or(u64::MAX).to_be_bytes());
    hasher.update(json);
    Ok(hasher.finalize().into())
}

fn hash_events(events: &[Event]) -> Result<(Vec<EventHash>, String), VerificationError> {
    let mut hashes = Vec::with_capacity(events.len());
    let mut previous = Sha256::digest(TRANSCRIPT_HASH_DOMAIN).into();
    for event in events {
        let digest = event_digest(event)?;
        let mut hasher = Sha256::new();
        hasher.update(TRANSCRIPT_HASH_DOMAIN);
        hasher.update(previous);
        hasher.update(digest);
        previous = hasher.finalize().into();
        hashes.push(EventHash {
            event_id: event.id,
            sequence: event.sequence,
            hash: encode_hex(&digest),
        });
    }
    Ok((hashes, encode_hex(&previous)))
}

fn encode_hex(digest: &[u8; 32]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut encoded = String::with_capacity(64);
    for byte in digest {
        encoded.push(HEX[usize::from(byte >> 4)] as char);
        encoded.push(HEX[usize::from(byte & 0x0f)] as char);
    }
    encoded
}

fn verify_envelopes(
    events: &[Event],
    hashes: &[EventHash],
    expected_session: Option<SessionId>,
) -> Vec<VerificationIssue> {
    let mut issues = Vec::new();
    let mut seen_ids: BTreeMap<EventId, &str> = BTreeMap::new();
    let mut expected_sequence = 1_u64;
    for (event, hash) in events.iter().zip(hashes) {
        if event.sequence != expected_sequence {
            issues.push(VerificationIssue::at(
                IssueCode::SequenceMismatch,
                event,
                format!("expected sequence {expected_sequence}, got {}", event.sequence),
            ));
        }
        expected_sequence = expected_sequence.saturating_add(1);
        if let Some(expected_session) = expected_session {
            if event.session_id != expected_session {
                issues.push(VerificationIssue::at(
                    IssueCode::SessionMismatch,
                    event,
                    format!(
                        "event belongs to session {}, expected {expected_session}",
                        event.session_id
                    ),
                ));
            }
        }
        if let Some(previous_hash) = seen_ids.insert(event.id, &hash.hash) {
            let code = if previous_hash == hash.hash {
                IssueCode::DuplicateEventId
            } else {
                IssueCode::ConflictingEventHash
            };
            issues.push(VerificationIssue::at(
                code,
                event,
                format!("event ID {} already appears in the transcript", event.id),
            ));
        }
    }
    issues
}

fn compare_snapshot(
    snapshot: &Session,
    events: &[Event],
) -> Result<Vec<SnapshotDivergence>, VerificationError> {
    let replayed = replay_session(snapshot, events);
    let mut divergences = Vec::new();
    compare_field(SnapshotField::Title, &replayed.title, &snapshot.title, &mut divergences)?;
    compare_field(
        SnapshotField::Workspace,
        &replayed.workspace,
        &snapshot.workspace,
        &mut divergences,
    )?;
    compare_field(SnapshotField::Model, &replayed.model, &snapshot.model, &mut divergences)?;
    compare_field(SnapshotField::Status, &replayed.status, &snapshot.status, &mut divergences)?;
    compare_field(
        SnapshotField::Messages,
        &replayed.messages,
        &snapshot.messages,
        &mut divergences,
    )?;
    compare_field(SnapshotField::Usage, &replayed.usage, &snapshot.usage, &mut divergences)?;
    compare_field(
        SnapshotField::NextSequence,
        &replayed.next_sequence,
        &snapshot.next_sequence,
        &mut divergences,
    )?;
    Ok(divergences)
}

fn compare_field<T>(
    field: SnapshotField,
    replayed: &T,
    snapshot: &T,
    divergences: &mut Vec<SnapshotDivergence>,
) -> Result<(), VerificationError>
where
    T: PartialEq + Serialize,
{
    if replayed != snapshot {
        divergences.push(SnapshotDivergence {
            field,
            replayed: serde_json::to_value(replayed)?,
            snapshot: serde_json::to_value(snapshot)?,
        });
    }
    Ok(())
}

fn replay_session(snapshot: &Session, events: &[Event]) -> Session {
    let mut replayed = snapshot.clone();
    replayed.title = "New session".into();
    replayed.status = SessionStatus::Idle;
    replayed.messages.clear();
    replayed.usage = Usage::default();
    replayed.next_sequence = 1;

    for event in events {
        match &event.kind {
            EventKind::SessionCreated { title, workspace, model } => {
                replayed.title = title.clone();
                replayed.workspace = workspace.clone();
                replayed.model = model.clone();
            }
            EventKind::RunStarted { model } => {
                replayed.status = SessionStatus::Running;
                replayed.model = model.clone();
            }
            EventKind::Message(message) => replayed.push(message.clone()),
            EventKind::RunFinished { reason, usage } => {
                replayed.status = if *reason == FinishReason::ProviderError {
                    SessionStatus::Failed
                } else {
                    SessionStatus::Idle
                };
                replayed.usage.accumulate(*usage);
            }
            EventKind::RunCancelled => replayed.status = SessionStatus::Idle,
            _ => {}
        }
        replayed.next_sequence = replayed.next_sequence.saturating_add(1);
    }
    replayed
}

#[derive(Default)]
struct RunState {
    start_count: usize,
    terminal_count: usize,
    first_terminal_sequence: Option<u64>,
    missing_start_reported: bool,
    declared_calls: BTreeMap<ToolCallId, ToolCall>,
    started_calls: BTreeMap<ToolCallId, TrackedCall>,
    finished_calls: BTreeMap<ToolCallId, ToolResult>,
    tool_messages: BTreeMap<ToolCallId, u64>,
    text_deltas: BTreeMap<MessageId, String>,
}

struct TrackedCall {
    call: ToolCall,
    event_id: EventId,
    sequence: u64,
}

fn verify_runs(events: &[Event], issues: &mut Vec<VerificationIssue>) -> Usage {
    let mut runs: BTreeMap<RunId, RunState> = BTreeMap::new();
    let mut usage = Usage::default();

    for event in events {
        let Some(run_id) = event.run_id else {
            if requires_run_id(event) {
                issues.push(VerificationIssue::at(
                    IssueCode::MissingRunId,
                    event,
                    "run-scoped event has no run ID",
                ));
            }
            continue;
        };
        let is_start = matches!(event.kind, EventKind::RunStarted { .. });
        let state = runs.entry(run_id).or_default();
        if state.start_count == 0 && !is_start && !state.missing_start_reported {
            issues.push(VerificationIssue::at(
                IssueCode::MissingRunStart,
                event,
                "run contains events before its RunStarted event",
            ));
            state.missing_start_reported = true;
        }
        if let Some(sequence) = state.first_terminal_sequence {
            issues.push(VerificationIssue::at(
                IssueCode::EventAfterTerminal,
                event,
                format!("event follows terminal event at sequence {sequence}"),
            ));
        }

        match &event.kind {
            EventKind::RunStarted { .. } => {
                state.start_count += 1;
                if state.start_count > 1 {
                    issues.push(VerificationIssue::at(
                        IssueCode::DuplicateRunStart,
                        event,
                        "run has more than one RunStarted event",
                    ));
                }
            }
            EventKind::RunFinished { usage: finished_usage, .. } => {
                state.terminal_count += 1;
                state.first_terminal_sequence.get_or_insert(event.sequence);
                usage.accumulate(*finished_usage);
            }
            EventKind::RunCancelled => {
                state.terminal_count += 1;
                state.first_terminal_sequence.get_or_insert(event.sequence);
            }
            EventKind::TextDelta { message_id, delta } => {
                state.text_deltas.entry(*message_id).or_default().push_str(delta);
            }
            EventKind::Message(message) if message.role == Role::Assistant => {
                if let Some(delta) = state.text_deltas.remove(&message.id) {
                    if delta != message.text() {
                        issues.push(VerificationIssue::at(
                            IssueCode::TranscriptMismatch,
                            event,
                            format!(
                                "text deltas do not reconstruct assistant message {}",
                                message.id
                            ),
                        ));
                    }
                }
                for call in &message.tool_calls {
                    if state.declared_calls.insert(call.id.clone(), call.clone()).is_some() {
                        issues.push(VerificationIssue::at(
                            IssueCode::DuplicateToolCall,
                            event,
                            format!("tool call {} is declared more than once", call.id),
                        ));
                    }
                }
            }
            EventKind::ToolCallStarted(call) => {
                match state.declared_calls.get(&call.id) {
                    None => issues.push(VerificationIssue::at(
                        IssueCode::UndeclaredToolCall,
                        event,
                        format!("tool call {} was not declared by an assistant message", call.id),
                    )),
                    Some(declared) if declared != call => issues.push(VerificationIssue::at(
                        IssueCode::ToolCallMismatch,
                        event,
                        format!("tool call {} differs from its assistant declaration", call.id),
                    )),
                    Some(_) => {}
                }
                if state.started_calls.contains_key(&call.id) {
                    issues.push(VerificationIssue::at(
                        IssueCode::DuplicateToolCall,
                        event,
                        format!("tool call {} was started more than once", call.id),
                    ));
                } else {
                    state.started_calls.insert(
                        call.id.clone(),
                        TrackedCall {
                            call: call.clone(),
                            event_id: event.id,
                            sequence: event.sequence,
                        },
                    );
                }
            }
            EventKind::ToolCallFinished(result) => {
                if !state.started_calls.contains_key(&result.call_id) {
                    issues.push(VerificationIssue::at(
                        IssueCode::ToolResultWithoutCall,
                        event,
                        format!("tool result {} has no preceding start", result.call_id),
                    ));
                }
                if state.finished_calls.insert(result.call_id.clone(), result.clone()).is_some() {
                    issues.push(VerificationIssue::at(
                        IssueCode::DuplicateToolResult,
                        event,
                        format!("tool result {} appears more than once", result.call_id),
                    ));
                }
            }
            EventKind::Message(message) if message.role == Role::Tool => {
                verify_tool_message(event, message, state, issues);
            }
            _ => {}
        }
    }

    for (run_id, state) in runs {
        match state.terminal_count {
            0 => issues.push(VerificationIssue::for_run(
                IssueCode::MissingTerminal,
                run_id,
                "run has no terminal event",
            )),
            1 => {}
            count => issues.push(VerificationIssue::for_run(
                IssueCode::MultipleTerminals,
                run_id,
                format!("run has {count} terminal events; expected exactly one"),
            )),
        }
        for (call_id, started) in state.started_calls {
            if !state.finished_calls.contains_key(&call_id) {
                issues.push(VerificationIssue {
                    code: IssueCode::MissingToolResult,
                    event_id: Some(started.event_id),
                    sequence: Some(started.sequence),
                    run_id: Some(run_id),
                    call_id: Some(call_id.clone()),
                    message: format!("tool call {call_id} has no result"),
                });
            } else if !state.tool_messages.contains_key(&call_id) {
                issues.push(VerificationIssue {
                    code: IssueCode::MissingToolMessage,
                    event_id: Some(started.event_id),
                    sequence: Some(started.sequence),
                    run_id: Some(run_id),
                    call_id: Some(call_id.clone()),
                    message: format!("tool call {call_id} has no tool message"),
                });
            }
        }
    }
    usage
}

fn requires_run_id(event: &Event) -> bool {
    match &event.kind {
        EventKind::RunStarted { .. }
        | EventKind::RunFinished { .. }
        | EventKind::RunCancelled
        | EventKind::TextDelta { .. }
        | EventKind::ReasoningDelta { .. }
        | EventKind::ToolCallStarted(_)
        | EventKind::ToolCallFinished(_)
        | EventKind::ApprovalRequested { .. }
        | EventKind::ApprovalResolved { .. } => true,
        EventKind::Message(message) => {
            message.role == Role::Tool
                || (message.role == Role::Assistant && !message.tool_calls.is_empty())
        }
        _ => false,
    }
}

fn verify_tool_message(
    event: &Event,
    message: &harness_core::Message,
    state: &mut RunState,
    issues: &mut Vec<VerificationIssue>,
) {
    let Some(call_id) = message.tool_call_id.as_ref() else {
        issues.push(VerificationIssue::at(
            IssueCode::ToolMessageMismatch,
            event,
            "tool message has no tool call ID",
        ));
        return;
    };
    if state.tool_messages.insert(call_id.clone(), event.sequence).is_some() {
        issues.push(VerificationIssue::at(
            IssueCode::DuplicateToolMessage,
            event,
            format!("tool call {call_id} has more than one tool message"),
        ));
    }
    let Some(result) = state.finished_calls.get(call_id) else {
        issues.push(VerificationIssue::at(
            IssueCode::ToolMessageWithoutResult,
            event,
            format!("tool message {call_id} has no preceding result"),
        ));
        return;
    };
    if let Some(started) = state.started_calls.get(call_id) {
        if message.name.as_deref() != Some(started.call.name.as_str()) {
            issues.push(VerificationIssue::at(
                IssueCode::ToolMessageMismatch,
                event,
                format!("tool message name does not match tool call {call_id}"),
            ));
        }
    }
    if message.text() != result.output {
        issues.push(VerificationIssue::at(
            IssueCode::ToolMessageMismatch,
            event,
            format!("tool message content does not match result {call_id}"),
        ));
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use harness_core::{Message, RuntimeConfig, Session, SessionId};
    use harness_provider::{ScriptedProvider, text_response};
    use harness_tools::ToolRegistry;
    use serde_json::json;
    use tempfile::tempdir;
    use tokio_util::sync::CancellationToken;

    use super::*;
    use crate::{Agent, MemoryStore, SessionStore};

    struct Fixture {
        session_id: SessionId,
        run_id: RunId,
        events: Vec<Event>,
        usage: Usage,
    }

    fn fixture() -> Fixture {
        let session = Session::new("/workspace".into(), "mock");
        let run_id = RunId::new();
        let mut events = Vec::new();
        push(
            &mut events,
            session.id,
            None,
            EventKind::SessionCreated {
                title: session.title.clone(),
                workspace: session.workspace.clone(),
                model: session.model.clone(),
            },
        );
        push(&mut events, session.id, Some(run_id), EventKind::RunStarted { model: "mock".into() });
        push(
            &mut events,
            session.id,
            Some(run_id),
            EventKind::Message(Message::user("Read the answer")),
        );
        let call = ToolCall {
            id: "call-1".into(),
            name: "read_file".into(),
            arguments: json!({"path": "answer.txt"}),
        };
        let assistant = Message::assistant("").with_tool_calls(vec![call.clone()]);
        push(&mut events, session.id, Some(run_id), EventKind::Message(assistant));
        push(&mut events, session.id, Some(run_id), EventKind::ToolCallStarted(call.clone()));
        let result = ToolResult::success(call.id.clone(), "42");
        push(&mut events, session.id, Some(run_id), EventKind::ToolCallFinished(result.clone()));
        push(
            &mut events,
            session.id,
            Some(run_id),
            EventKind::Message(Message::tool(call.id, call.name, result.output)),
        );
        let final_message = Message::assistant("The answer is 42.");
        push(
            &mut events,
            session.id,
            Some(run_id),
            EventKind::TextDelta { message_id: final_message.id, delta: "The answer is ".into() },
        );
        push(
            &mut events,
            session.id,
            Some(run_id),
            EventKind::TextDelta { message_id: final_message.id, delta: "42.".into() },
        );
        push(&mut events, session.id, Some(run_id), EventKind::Message(final_message));
        let usage = Usage {
            input_tokens: 20,
            output_tokens: 7,
            cache_read_tokens: 3,
            cache_write_tokens: 2,
        };
        push(
            &mut events,
            session.id,
            Some(run_id),
            EventKind::RunFinished { reason: harness_core::FinishReason::Completed, usage },
        );
        Fixture { session_id: session.id, run_id, events, usage }
    }

    fn push(
        events: &mut Vec<Event>,
        session_id: SessionId,
        run_id: Option<RunId>,
        kind: EventKind,
    ) {
        let sequence = u64::try_from(events.len()).unwrap() + 1;
        let mut event = Event::new(session_id, sequence, kind);
        event.run_id = run_id;
        events.push(event);
    }

    fn matching_snapshot(fixture: &Fixture) -> Session {
        let mut snapshot = Session::new("/workspace".into(), "mock");
        snapshot.id = fixture.session_id;
        snapshot.title = "Read the answer".into();
        snapshot.messages = fixture
            .events
            .iter()
            .filter_map(|event| match &event.kind {
                EventKind::Message(message) => Some(message.clone()),
                _ => None,
            })
            .collect();
        snapshot.usage = fixture.usage;
        snapshot.next_sequence = u64::try_from(fixture.events.len()).unwrap() + 1;
        snapshot
    }

    fn has_code(report: &VerificationReport, code: IssueCode) -> bool {
        report.issues.iter().any(|issue| issue.code == code)
    }

    fn has_divergence(report: &VerificationReport, field: SnapshotField) -> bool {
        report.snapshot_divergences.iter().any(|divergence| divergence.field == field)
    }

    #[test]
    fn valid_tool_transcript_verifies_and_recomputes_usage() {
        let fixture = fixture();
        let report = verify_transcript(&fixture.events).unwrap();
        assert!(report.is_valid(), "{:#?}", report.issues);
        assert_eq!(report.event_hashes.len(), fixture.events.len());
        assert_eq!(report.recomputed_usage, fixture.usage);
        assert_eq!(report.transcript_hash, transcript_hash(&fixture.events).unwrap());
        assert!(report.event_hashes.iter().all(|event| event.hash.len() == 64));
    }

    #[test]
    fn trusted_hash_detects_tampering() {
        let fixture = fixture();
        let expected = transcript_hash(&fixture.events).unwrap();
        let original_hash = event_hash(&fixture.events[2]).unwrap();
        let mut tampered = fixture.events.clone();
        tampered[2].kind = EventKind::Message(Message::user("Read a different answer"));
        assert_ne!(original_hash, event_hash(&tampered[2]).unwrap());
        let report = verify_transcript_with_hash(&tampered, &expected).unwrap();
        assert!(has_code(&report, IssueCode::HashMismatch));
        assert!(verify_transcript_with_hash(&fixture.events, &expected).unwrap().is_valid());
    }

    #[test]
    fn sequence_order_and_conflicting_duplicate_ids_are_reported() {
        let fixture = fixture();
        let mut reordered = fixture.events.clone();
        reordered.swap(1, 2);
        let report = verify_transcript(&reordered).unwrap();
        assert_eq!(
            report.issues.iter().filter(|issue| issue.code == IssueCode::SequenceMismatch).count(),
            2
        );

        let mut duplicated = fixture.events.clone();
        let mut conflict = duplicated[0].clone();
        conflict.sequence = 2;
        conflict.kind = EventKind::Warning { message: "changed".into() };
        duplicated.insert(1, conflict);
        let report = verify_transcript(&duplicated).unwrap();
        assert!(has_code(&report, IssueCode::ConflictingEventHash));
    }

    #[test]
    fn every_run_requires_one_start_and_one_terminal_in_final_position() {
        let fixture = fixture();
        let mut missing = fixture.events.clone();
        missing.pop();
        let report = verify_transcript(&missing).unwrap();
        assert!(has_code(&report, IssueCode::MissingTerminal));

        let mut multiple = fixture.events.clone();
        push(&mut multiple, fixture.session_id, Some(fixture.run_id), EventKind::RunCancelled);
        let report = verify_transcript(&multiple).unwrap();
        assert!(has_code(&report, IssueCode::MultipleTerminals));
        assert!(has_code(&report, IssueCode::EventAfterTerminal));

        let mut no_start = fixture.events.clone();
        no_start.remove(1);
        let report = verify_transcript(&no_start).unwrap();
        assert!(has_code(&report, IssueCode::MissingRunStart));

        let mut duplicate_start = fixture.events.clone();
        let mut start = duplicate_start[1].clone();
        start.id = EventId::new();
        duplicate_start.insert(2, start);
        let report = verify_transcript(&duplicate_start).unwrap();
        assert!(has_code(&report, IssueCode::DuplicateRunStart));
    }

    #[test]
    fn tool_calls_must_match_declarations_results_and_messages() {
        let fixture = fixture();
        let mut mismatch = fixture.events.clone();
        let EventKind::ToolCallStarted(call) = &mut mismatch[4].kind else {
            panic!("expected tool start")
        };
        call.name = "write_file".into();
        let report = verify_transcript(&mismatch).unwrap();
        assert!(has_code(&report, IssueCode::ToolCallMismatch));
        assert!(has_code(&report, IssueCode::ToolMessageMismatch));

        let mut missing_result = fixture.events.clone();
        missing_result.remove(5);
        let report = verify_transcript(&missing_result).unwrap();
        assert!(has_code(&report, IssueCode::ToolMessageWithoutResult));
        assert!(has_code(&report, IssueCode::MissingToolResult));

        let mut unknown_result = fixture.events.clone();
        let EventKind::ToolCallFinished(result) = &mut unknown_result[5].kind else {
            panic!("expected tool result")
        };
        result.call_id = "unknown".into();
        let report = verify_transcript(&unknown_result).unwrap();
        assert!(has_code(&report, IssueCode::ToolResultWithoutCall));
    }

    #[test]
    fn text_deltas_must_reconstruct_the_assistant_message() {
        let fixture = fixture();
        let mut events = fixture.events;
        let EventKind::TextDelta { delta, .. } = &mut events[8].kind else {
            panic!("expected text delta")
        };
        delta.push_str("not ");
        let report = verify_transcript(&events).unwrap();
        assert!(has_code(&report, IssueCode::TranscriptMismatch));
    }

    #[test]
    fn matching_snapshot_and_legacy_empty_session_verify() {
        let fixture = fixture();
        let snapshot = matching_snapshot(&fixture);
        let expected_hash = transcript_hash(&fixture.events).unwrap();
        let report = verify_session_with_hash(&snapshot, &fixture.events, &expected_hash).unwrap();
        assert!(report.is_valid(), "{report:#?}");
        assert_eq!(report.recomputed_usage, snapshot.usage);

        let empty = Session::new("/workspace".into(), "mock");
        assert!(verify_session(&empty, &[]).unwrap().is_valid());
    }

    #[test]
    fn snapshot_divergences_identify_every_event_derived_field() {
        let fixture = fixture();
        let mut snapshot = matching_snapshot(&fixture);
        snapshot.title = "Changed title".into();
        snapshot.workspace = "/elsewhere".into();
        snapshot.model = "other-model".into();
        snapshot.status = SessionStatus::Running;
        snapshot.messages.pop();
        snapshot.usage.input_tokens += 1;
        snapshot.next_sequence += 1;

        let report = verify_session(&snapshot, &fixture.events).unwrap();
        assert!(!report.is_valid());
        for field in [
            SnapshotField::Title,
            SnapshotField::Workspace,
            SnapshotField::Model,
            SnapshotField::Status,
            SnapshotField::Messages,
            SnapshotField::Usage,
            SnapshotField::NextSequence,
        ] {
            assert!(has_divergence(&report, field), "missing divergence for {field:?}");
        }
        let usage = report
            .snapshot_divergences
            .iter()
            .find(|divergence| divergence.field == SnapshotField::Usage)
            .unwrap();
        assert_eq!(usage.replayed["input_tokens"], fixture.usage.input_tokens);
        assert_eq!(usage.snapshot["input_tokens"], fixture.usage.input_tokens + 1);
    }

    #[test]
    fn snapshot_verification_checks_session_identity_and_ignores_timestamps() {
        let fixture = fixture();
        let mut snapshot = matching_snapshot(&fixture);
        snapshot.created_at += chrono::Duration::seconds(5);
        snapshot.updated_at += chrono::Duration::seconds(10);
        assert!(verify_session(&snapshot, &fixture.events).unwrap().is_valid());

        snapshot.id = SessionId::new();
        let report = verify_session(&snapshot, &fixture.events).unwrap();
        assert!(
            report.issues.iter().filter(|issue| issue.code == IssueCode::SessionMismatch).count()
                == fixture.events.len()
        );
    }

    #[tokio::test]
    async fn persisted_agent_snapshot_and_events_verify_end_to_end() {
        let workspace = tempdir().unwrap();
        let usage = Usage {
            input_tokens: 11,
            output_tokens: 4,
            cache_read_tokens: 2,
            cache_write_tokens: 1,
        };
        let provider = Arc::new(ScriptedProvider::new([text_response("Verified.", usage)]));
        let store = Arc::new(MemoryStore::new());
        let agent =
            Agent::new(provider, store.clone(), ToolRegistry::new(), RuntimeConfig::default());
        let mut session = agent.create_session(workspace.path().to_path_buf()).await.unwrap();
        let run =
            agent.run(&mut session, "Verify this run", CancellationToken::new()).await.unwrap();

        let events = store.events(session.id).await.unwrap();
        let report = verify_session(&session, &events).unwrap();
        assert!(report.is_valid(), "{report:#?}");
        assert_eq!(report.recomputed_usage, run.usage);
        assert_eq!(report.transcript_hash, transcript_hash(&events).unwrap());
    }
}
