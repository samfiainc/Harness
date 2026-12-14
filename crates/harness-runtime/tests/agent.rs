use std::sync::Arc;

use async_trait::async_trait;
use futures::stream;
use harness_core::{
    EventKind, FinishReason, Message, Role, RuntimeConfig, SessionStatus, ToolCall, Usage,
};
use harness_provider::{
    CompletionRequest, ModelProvider, ProviderError, ProviderStream, ScriptedProvider, StopReason,
    StreamEvent, text_response,
};
use harness_runtime::{Agent, MemoryStore, RuntimeError, SessionStore};
use harness_tools::{Checkpoint, ToolRegistry, Workspace, standard_registry};
use serde_json::json;
use tempfile::tempdir;
use tokio_util::sync::CancellationToken;

#[tokio::test]
async fn text_run_persists_contiguous_events_and_usage() {
    let temp = tempdir().unwrap();
    let provider = Arc::new(ScriptedProvider::new([text_response(
        "Implemented and tested.",
        Usage { input_tokens: 20, output_tokens: 5, ..Usage::default() },
    )]));
    let store = Arc::new(MemoryStore::new());
    let agent =
        Agent::new(provider.clone(), store.clone(), ToolRegistry::new(), RuntimeConfig::default());
    let mut session = agent.create_session(temp.path().to_path_buf()).await.unwrap();

    let report = agent.run(&mut session, "Fix it", CancellationToken::new()).await.unwrap();
    assert_eq!(report.reason, FinishReason::Completed);
    assert_eq!(report.response, "Implemented and tested.");
    assert_eq!(report.usage.total(), 25);
    assert_eq!(provider.requests(), 1);
    assert_eq!(session.messages.len(), 2);
    assert_eq!(session.status, SessionStatus::Idle);

    let events = store.events(session.id).await.unwrap();
    assert!(events.windows(2).all(|pair| pair[1].sequence == pair[0].sequence + 1));
    assert!(events.iter().any(|event| matches!(event.kind, EventKind::TextDelta { .. })));
    assert!(matches!(
        events.last().unwrap().kind,
        EventKind::RunFinished { reason: FinishReason::Completed, .. }
    ));
    assert_eq!(store.load(session.id).await.unwrap(), session);
}

#[tokio::test]
async fn tool_results_feed_the_next_completion() {
    let temp = tempdir().unwrap();
    tokio::fs::write(temp.path().join("answer.txt"), "42").await.unwrap();
    let provider = Arc::new(ScriptedProvider::new([
        vec![
            StreamEvent::ToolCall(ToolCall::new("read_file", json!({"path":"answer.txt"}))),
            StreamEvent::Done(StopReason::ToolUse),
        ],
        text_response("The answer is 42.", Usage::default()),
    ]));
    let store = Arc::new(MemoryStore::new());
    let agent = Agent::new(provider, store.clone(), standard_registry(), RuntimeConfig::default());
    let mut session = agent.create_session(temp.path().to_path_buf()).await.unwrap();

    let report =
        agent.run(&mut session, "Read the answer", CancellationToken::new()).await.unwrap();
    assert_eq!(report.steps, 2);
    assert_eq!(session.messages.len(), 4);
    assert_eq!(session.messages[1].role, Role::Assistant);
    assert_eq!(session.messages[2].role, Role::Tool);
    assert!(session.messages[2].text().contains("42"));
    assert_eq!(report.response, "The answer is 42.");
}

#[tokio::test]
async fn max_steps_has_a_terminal_report() {
    let temp = tempdir().unwrap();
    let provider = Arc::new(ScriptedProvider::new([vec![
        StreamEvent::ToolCall(ToolCall::new("not_registered", json!({}))),
        StreamEvent::Done(StopReason::ToolUse),
    ]]));
    let store = Arc::new(MemoryStore::new());
    let config = RuntimeConfig { max_steps: 1, ..RuntimeConfig::default() };
    let agent = Agent::new(provider, store.clone(), ToolRegistry::new(), config);
    let mut session = agent.create_session(temp.path().to_path_buf()).await.unwrap();

    let report = agent.run(&mut session, "Loop", CancellationToken::new()).await.unwrap();
    assert_eq!(report.reason, FinishReason::MaxSteps);
    assert_eq!(report.steps, 1);
    assert!(session.messages[2].text().contains("unknown tool"));
}

#[tokio::test]
async fn run_checkpoint_restores_agent_writes() {
    let workspace = tempdir().unwrap();
    let checkpoints = tempdir().unwrap();
    tokio::fs::write(workspace.path().join("file.txt"), "original").await.unwrap();
    let provider = Arc::new(ScriptedProvider::new([
        vec![
            StreamEvent::ToolCall(ToolCall::new(
                "write_file",
                json!({"path":"file.txt","content":"agent edit"}),
            )),
            StreamEvent::Done(StopReason::ToolUse),
        ],
        text_response("Edited.", Usage::default()),
    ]));
    let agent = Agent::new(
        provider,
        Arc::new(MemoryStore::new()),
        standard_registry(),
        RuntimeConfig::default(),
    )
    .with_checkpoint_root(checkpoints.path());
    let mut session = agent.create_session(workspace.path().to_path_buf()).await.unwrap();

    let report = agent.run(&mut session, "Edit the file", CancellationToken::new()).await.unwrap();
    assert_eq!(
        tokio::fs::read_to_string(workspace.path().join("file.txt")).await.unwrap(),
        "agent edit"
    );
    let id = report.checkpoint_id.unwrap();
    let restored = Checkpoint::restore(
        checkpoints.path(),
        &Workspace::new(workspace.path()).unwrap(),
        id,
        false,
    )
    .await
    .unwrap();
    assert_eq!(restored.restored, vec!["file.txt"]);
    assert_eq!(
        tokio::fs::read_to_string(workspace.path().join("file.txt")).await.unwrap(),
        "original"
    );
}

struct PendingProvider;

#[async_trait]
impl ModelProvider for PendingProvider {
    fn id(&self) -> &str {
        "pending"
    }

    async fn complete(
        &self,
        _: CompletionRequest,
        _: CancellationToken,
    ) -> Result<ProviderStream, ProviderError> {
        Ok(Box::pin(stream::pending()))
    }
}

#[tokio::test]
async fn cancellation_persists_exactly_one_terminal_event() {
    let temp = tempdir().unwrap();
    let store = Arc::new(MemoryStore::new());
    let agent = Agent::new(
        Arc::new(PendingProvider),
        store.clone(),
        ToolRegistry::new(),
        RuntimeConfig::default(),
    );
    let mut session = agent.create_session(temp.path().to_path_buf()).await.unwrap();
    let session_id = session.id;
    let cancellation = CancellationToken::new();
    let run_cancellation = cancellation.clone();
    let run_agent = agent.clone();
    let task =
        tokio::spawn(
            async move { run_agent.run(&mut session, "Wait forever", run_cancellation).await },
        );
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    cancellation.cancel();
    assert!(matches!(task.await.unwrap(), Err(RuntimeError::Cancelled)));

    let events = store.events(session_id).await.unwrap();
    let terminal_count =
        events.iter().filter(|event| matches!(event.kind, EventKind::RunFinished { .. })).count();
    assert_eq!(terminal_count, 1);
    assert!(matches!(
        events.last().unwrap().kind,
        EventKind::RunFinished { reason: FinishReason::Cancelled, .. }
    ));
    assert_eq!(store.load(session_id).await.unwrap().status, SessionStatus::Idle);
}

struct PendingHandshakeProvider;

#[async_trait]
impl ModelProvider for PendingHandshakeProvider {
    fn id(&self) -> &str {
        "pending-handshake"
    }

    async fn complete(
        &self,
        _: CompletionRequest,
        _: CancellationToken,
    ) -> Result<ProviderStream, ProviderError> {
        std::future::pending().await
    }
}

#[tokio::test]
async fn cancellation_interrupts_provider_handshake() {
    let temp = tempdir().unwrap();
    let store = Arc::new(MemoryStore::new());
    let agent = Agent::new(
        Arc::new(PendingHandshakeProvider),
        store.clone(),
        ToolRegistry::new(),
        RuntimeConfig::default(),
    );
    let mut session = agent.create_session(temp.path().to_path_buf()).await.unwrap();
    let session_id = session.id;
    let cancellation = CancellationToken::new();
    let run_cancellation = cancellation.clone();
    let task = tokio::spawn(async move {
        agent.run(&mut session, "Wait for connection", run_cancellation).await
    });
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    cancellation.cancel();
    assert!(matches!(task.await.unwrap(), Err(RuntimeError::Cancelled)));
    let events = store.events(session_id).await.unwrap();
    assert!(matches!(
        events.last().unwrap().kind,
        EventKind::RunFinished { reason: FinishReason::Cancelled, .. }
    ));
}

#[tokio::test]
async fn provider_failure_is_observable_and_durable() {
    let temp = tempdir().unwrap();
    let provider = Arc::new(ScriptedProvider::default());
    let store = Arc::new(MemoryStore::new());
    let agent = Agent::new(provider, store.clone(), ToolRegistry::new(), RuntimeConfig::default());
    let mut session = agent.create_session(temp.path().to_path_buf()).await.unwrap();

    let error = agent.run(&mut session, "Fail", CancellationToken::new()).await.unwrap_err();
    assert!(matches!(error, RuntimeError::Provider(_)));
    let events = store.events(session.id).await.unwrap();
    assert!(events.iter().any(|event| matches!(event.kind, EventKind::Error { .. })));
    assert!(matches!(
        events.last().unwrap().kind,
        EventKind::RunFinished { reason: FinishReason::ProviderError, .. }
    ));
    assert_eq!(session.status, SessionStatus::Failed);
}

#[test]
fn assistant_constructor_is_used_by_contract_tests() {
    assert_eq!(Message::assistant("ok").role, Role::Assistant);
}
