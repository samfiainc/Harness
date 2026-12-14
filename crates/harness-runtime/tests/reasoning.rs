//! Reasoning options and the provider state that must travel with them.

use std::sync::Arc;

use harness_core::{Role, RuntimeConfig, ToolCall, Usage};
use harness_provider::{
    ReasoningConfig, ReasoningEffort, ScriptedProvider, StopReason, StreamEvent, text_response,
};
use harness_runtime::{Agent, MemoryStore};
use harness_tools::standard_registry;
use serde_json::json;
use tempfile::tempdir;
use tokio_util::sync::CancellationToken;

fn read_turn() -> Vec<StreamEvent> {
    vec![
        StreamEvent::ToolCall(ToolCall::new("read_file", json!({"path": "a.txt"}))),
        StreamEvent::Done(StopReason::ToolUse),
    ]
}

fn scripted() -> Arc<ScriptedProvider> {
    let provider = ScriptedProvider::default();
    provider.push_with_provider_state(read_turn(), json!({"thinking": "signed-block-1"}));
    provider.push(text_response("done", Usage::default()));
    provider.push(text_response("again", Usage::default()));
    Arc::new(provider)
}

#[tokio::test]
async fn reasoning_state_is_stored_with_the_turn_and_replayed_on_the_next_step() {
    let temp = tempdir().unwrap();
    std::fs::write(temp.path().join("a.txt"), "a").unwrap();
    let provider = scripted();
    let agent = Agent::new(
        provider.clone(),
        Arc::new(MemoryStore::new()),
        standard_registry(),
        RuntimeConfig::default(),
    )
    .with_reasoning(ReasoningConfig::new(ReasoningEffort::High));
    let mut session = agent.create_session(temp.path().to_path_buf()).await.unwrap();
    agent.run(&mut session, "go", CancellationToken::new()).await.unwrap();

    let assistant = &session.messages[1];
    assert_eq!(assistant.role, Role::Assistant);
    assert_eq!(assistant.provider_state(), Some(&json!({"thinking": "signed-block-1"})));

    let requests = provider.request_log();
    assert_eq!(requests[0].reasoning, Some(ReasoningConfig::new(ReasoningEffort::High)));
    assert!(requests[0].provider_state.is_some(), "the adapter is given somewhere to put state");
    let replayed = requests[1]
        .messages
        .iter()
        .find(|message| message.role == Role::Assistant)
        .expect("the tool turn is sent back");
    assert_eq!(replayed.provider_state(), Some(&json!({"thinking": "signed-block-1"})));
    // A turn that produced no state stores none.
    assert_eq!(session.messages.last().unwrap().provider_state(), None);
}

#[tokio::test]
async fn without_reasoning_no_state_is_requested_stored_or_replayed() {
    let temp = tempdir().unwrap();
    std::fs::write(temp.path().join("a.txt"), "a").unwrap();
    let store = Arc::new(MemoryStore::new());

    // First a run with reasoning, so the transcript holds stored state.
    let provider = scripted();
    let reasoning =
        Agent::new(provider, store.clone(), standard_registry(), RuntimeConfig::default())
            .with_reasoning(ReasoningConfig::new(ReasoningEffort::Low));
    let mut session = reasoning.create_session(temp.path().to_path_buf()).await.unwrap();
    reasoning.run(&mut session, "go", CancellationToken::new()).await.unwrap();
    assert!(session.messages[1].provider_state().is_some());

    // Then the same session continues on an agent that does not reason.
    let provider = Arc::new(ScriptedProvider::new([text_response("plain", Usage::default())]));
    let plain = Agent::new(provider.clone(), store, standard_registry(), RuntimeConfig::default());
    plain.run(&mut session, "continue", CancellationToken::new()).await.unwrap();

    let request = &provider.request_log()[0];
    assert_eq!(request.reasoning, None);
    assert!(request.provider_state.is_none());
    assert!(
        request.messages.iter().all(|message| message.provider_state().is_none()),
        "state made for a reasoning run is not replayed to a run without reasoning"
    );
    // The stored transcript itself is untouched.
    assert!(session.messages[1].provider_state().is_some());
}
