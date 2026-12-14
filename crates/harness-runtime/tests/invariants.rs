//! Adversarial checks of the agent loop's global invariants.

use std::sync::Arc;

use async_trait::async_trait;
use harness_context::validate_transcript;
use harness_core::{
    Event, EventKind, FinishReason, Role, RuntimeConfig, Session, SessionStatus, ToolCall,
    ToolKind, ToolSpec, Usage,
};
use harness_provider::{ScriptedProvider, StopReason, StreamEvent, text_response};
use harness_runtime::{Agent, MemoryStore, SessionStore};
use harness_tools::{Tool, ToolContext, ToolError, ToolOutput, ToolRegistry};
use serde_json::{Value, json};
use tempfile::tempdir;
use tokio_util::sync::CancellationToken;

fn tool_turn(calls: impl IntoIterator<Item = ToolCall>) -> Vec<StreamEvent> {
    calls
        .into_iter()
        .map(StreamEvent::ToolCall)
        .chain([StreamEvent::Done(StopReason::ToolUse)])
        .collect()
}

/// A tool with a fixed behaviour, chosen by its name.
struct Fixed {
    name: &'static str,
    behaviour: Behaviour,
}

#[derive(Clone)]
enum Behaviour {
    Succeed,
    Fail,
    Panic,
}

#[async_trait]
impl Tool for Fixed {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: self.name.into(),
            description: "test".into(),
            input_schema: json!({"type": "object"}),
        }
    }

    async fn execute(&self, _: Value, _: &ToolContext) -> Result<ToolOutput, ToolError> {
        tokio::task::yield_now().await;
        match &self.behaviour {
            Behaviour::Succeed => Ok(ToolOutput::text(self.name)),
            Behaviour::Fail => Err(ToolError::Failed(format!("{} failed", self.name))),
            Behaviour::Panic => panic!("{} exploded", self.name),
        }
    }
}

/// `look` and `boom_read` are read-only (and so run in parallel batches);
/// `change`, `fail`, and `boom` run one at a time.
fn registry() -> ToolRegistry {
    let mut registry = ToolRegistry::new();
    for (name, behaviour) in [
        ("look", Behaviour::Succeed),
        ("boom_read", Behaviour::Panic),
        ("change", Behaviour::Succeed),
        ("fail", Behaviour::Fail),
        ("boom", Behaviour::Panic),
    ] {
        registry.register(Fixed { name, behaviour }).unwrap();
    }
    registry.classify(ToolKind::Read, &["look", "boom_read"]);
    registry.classify(ToolKind::Edit, &["change", "fail", "boom"]);
    registry
}

/// The invariants that must hold after every run, however it ended.
async fn assert_invariants(store: &MemoryStore, session: &Session) -> Vec<Event> {
    validate_transcript(&session.messages).expect("every tool call has exactly one result");
    assert!(
        !matches!(session.status, SessionStatus::Running | SessionStatus::WaitingForApproval),
        "a finished run must not leave the session {:?}",
        session.status
    );
    assert_eq!(&store.load(session.id).await.unwrap(), session, "snapshot equals memory");

    let events = store.events(session.id).await.unwrap();
    for (index, event) in events.iter().enumerate() {
        assert_eq!(event.sequence, index as u64 + 1, "event sequences are contiguous");
    }
    assert_eq!(session.next_sequence, events.len() as u64 + 1);
    let mut open = None;
    for event in &events {
        match &event.kind {
            EventKind::RunStarted { .. } => {
                assert!(open.is_none(), "a run started before the previous one finished");
                open = event.run_id;
                assert!(open.is_some());
            }
            EventKind::RunFinished { .. } => {
                assert_eq!(event.run_id, open, "a run finished that was not the open one");
                assert!(open.take().is_some(), "RunFinished without RunStarted");
            }
            _ => {}
        }
    }
    assert!(open.is_none(), "the last run never finished");
    let transcript: Vec<_> = events
        .iter()
        .filter_map(|event| match &event.kind {
            EventKind::Message(message) => Some(message.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(transcript, session.messages, "the event log replays to the transcript");
    let spent = events.iter().fold(Usage::default(), |mut total, event| {
        if let EventKind::RunFinished { usage, .. } = &event.kind {
            total.accumulate(*usage);
        }
        total
    });
    assert_eq!(spent, session.usage, "session usage is the sum of its runs");
    events
}

#[tokio::test]
async fn a_panicking_tool_becomes_a_failed_result_in_parallel_and_sequential_batches() {
    let temp = tempdir().unwrap();
    let parallel = vec![
        ToolCall::new("look", json!({})),
        ToolCall::new("boom_read", json!({})),
        ToolCall::new("look", json!({})),
    ];
    let sequential = vec![ToolCall::new("boom", json!({})), ToolCall::new("change", json!({}))];
    let provider = Arc::new(ScriptedProvider::new([
        tool_turn(parallel),
        tool_turn(sequential),
        text_response("Recovered.", Usage::default()),
    ]));
    let store = Arc::new(MemoryStore::new());
    let agent = Agent::new(provider, store.clone(), registry(), RuntimeConfig::default());
    let mut session = agent.create_session(temp.path().to_path_buf()).await.unwrap();

    let report = agent.run(&mut session, "go", CancellationToken::new()).await.unwrap();
    assert_eq!(report.reason, FinishReason::Completed);
    assert_eq!(report.steps, 3);
    let results: Vec<_> =
        session.messages.iter().filter(|message| message.role == Role::Tool).collect();
    let errors: Vec<bool> =
        results.iter().map(|message| message.metadata["is_error"] == json!(true)).collect();
    assert_eq!(errors, [false, true, false, true, false]);
    assert!(results[1].text().contains("boom_read exploded"), "{}", results[1].text());
    assert!(results[3].text().contains("panicked"), "{}", results[3].text());
    assert_invariants(&store, &session).await;
}
