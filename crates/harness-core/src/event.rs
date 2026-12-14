use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::{EventId, Message, RunId, SessionId, ToolCall, ToolCallId, ToolResult, Usage};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Event {
    pub id: EventId,
    pub session_id: SessionId,
    pub sequence: u64,
    pub timestamp: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<RunId>,
    pub kind: EventKind,
}

impl Event {
    #[must_use]
    pub fn new(session_id: SessionId, sequence: u64, kind: EventKind) -> Self {
        Self { id: EventId::new(), session_id, sequence, timestamp: Utc::now(), run_id: None, kind }
    }

    #[must_use]
    pub fn in_run(mut self, run_id: RunId) -> Self {
        self.run_id = Some(run_id);
        self
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", content = "data", rename_all = "snake_case")]
pub enum EventKind {
    SessionCreated { title: String, workspace: std::path::PathBuf, model: String },
    RunStarted { model: String },
    RunFinished { reason: FinishReason, usage: Usage },
    /// Reserved: never emitted. A cancelled run ends with
    /// [`RunFinished`](EventKind::RunFinished) and [`FinishReason::Cancelled`];
    /// kept so logs from early versions still decode and verify.
    RunCancelled,
    Message(Message),
    TextDelta { message_id: crate::MessageId, delta: String },
    ReasoningDelta { message_id: crate::MessageId, delta: String },
    ToolCallStarted(ToolCall),
    ToolCallFinished(ToolResult),
    ApprovalRequested { call_id: ToolCallId, reason: String },
    ApprovalResolved { call_id: ToolCallId, approved: bool },
    Warning { message: String },
    Error { message: String, recoverable: bool },
    /// Emitted after [`RunStarted`](EventKind::RunStarted) when the run
    /// records file changes into its own checkpoint; the label names it.
    Checkpoint { label: String },
}

impl EventKind {
    /// Whether this event only carries incremental stream output.
    ///
    /// Transient events never change the session snapshot: the complete
    /// [`Message`](EventKind::Message) that follows supersedes them. Stores may
    /// therefore persist them with relaxed durability, and runtimes may skip
    /// re-writing the snapshot when one is emitted.
    #[must_use]
    pub const fn is_transient(&self) -> bool {
        matches!(self, Self::TextDelta { .. } | Self::ReasoningDelta { .. })
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FinishReason {
    Completed,
    MaxSteps,
    MaxTokens,
    Cancelled,
    ProviderError,
    ToolError,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn event_json_is_explicitly_versionable_and_tagged() {
        let session_id = SessionId::new();
        let event = Event::new(session_id, 7, EventKind::Warning { message: "careful".into() });
        let json = serde_json::to_value(&event).unwrap();
        assert_eq!(json["sequence"], 7);
        assert_eq!(json["kind"]["type"], "warning");
        assert_eq!(json["kind"]["data"]["message"], "careful");
        let decoded: Event = serde_json::from_value(json).unwrap();
        assert_eq!(decoded.sequence, 7);
    }

    #[test]
    fn only_stream_deltas_are_transient() {
        let message_id = crate::MessageId::new();
        assert!(EventKind::TextDelta { message_id, delta: "a".into() }.is_transient());
        assert!(EventKind::ReasoningDelta { message_id, delta: "a".into() }.is_transient());
        assert!(!EventKind::Message(Message::user("hi")).is_transient());
        assert!(!EventKind::RunCancelled.is_transient());
    }
}
