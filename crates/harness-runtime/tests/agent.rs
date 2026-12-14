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
use harness_runtime::{Agent, MemoryStore, RunOptions, RuntimeError, SessionStore, Steering};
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

/// Records every request so tests can inspect what the model was sent.
#[derive(Default)]
struct RecordingProvider {
    requests: std::sync::Mutex<Vec<CompletionRequest>>,
    script: std::sync::Mutex<std::collections::VecDeque<Vec<StreamEvent>>>,
}

impl RecordingProvider {
    fn new(script: impl IntoIterator<Item = Vec<StreamEvent>>) -> Self {
        Self {
            requests: std::sync::Mutex::default(),
            script: std::sync::Mutex::new(script.into_iter().collect()),
        }
    }

    fn requests(&self) -> Vec<CompletionRequest> {
        self.requests.lock().unwrap().clone()
    }
}

#[async_trait]
impl ModelProvider for RecordingProvider {
    fn id(&self) -> &str {
        "recording"
    }

    async fn complete(
        &self,
        request: CompletionRequest,
        _: CancellationToken,
    ) -> Result<ProviderStream, ProviderError> {
        self.requests.lock().unwrap().push(request);
        let events = self
            .script
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| text_response("done", Usage::default()));
        Ok(Box::pin(stream::iter(events.into_iter().map(Ok))))
    }
}

#[tokio::test]
async fn system_prompt_is_identical_across_steps_and_includes_repository_instructions() {
    let temp = tempdir().unwrap();
    tokio::fs::write(temp.path().join("AGENTS.md"), "Always run the linter.").await.unwrap();
    tokio::fs::write(temp.path().join("a.txt"), "a").await.unwrap();
    let provider = Arc::new(RecordingProvider::new([
        vec![
            StreamEvent::ToolCall(ToolCall::new("read_file", json!({"path":"a.txt"}))),
            StreamEvent::Done(StopReason::ToolUse),
        ],
        text_response("ok", Usage::default()),
    ]));
    let agent = Agent::new(
        provider.clone(),
        Arc::new(MemoryStore::new()),
        standard_registry(),
        RuntimeConfig::default(),
    )
    .with_prompt_section("Project facts", "The answer is 42.");
    let mut session = agent.create_session(temp.path().to_path_buf()).await.unwrap();
    agent.run(&mut session, "go", CancellationToken::new()).await.unwrap();

    let requests = provider.requests();
    assert_eq!(requests.len(), 2);
    let system = requests[0].messages[0].text();
    assert_eq!(requests[0].messages[0].role, Role::System);
    assert_eq!(system, requests[1].messages[0].text(), "prefix must be cache-stable");
    assert!(system.contains("Always run the linter."));
    assert!(system.contains("# Project facts\nThe answer is 42."));
    assert!(system.contains("# Environment"));
    assert!(session.messages.iter().all(|message| message.role != Role::System));
}

#[tokio::test]
async fn steering_messages_are_delivered_before_the_run_can_finish() {
    let temp = tempdir().unwrap();
    let provider = Arc::new(RecordingProvider::new([
        text_response("First answer.", Usage::default()),
        text_response("Second answer.", Usage::default()),
    ]));
    let agent = Agent::new(
        provider.clone(),
        Arc::new(MemoryStore::new()),
        ToolRegistry::new(),
        RuntimeConfig::default(),
    );
    let mut session = agent.create_session(temp.path().to_path_buf()).await.unwrap();
    let steering = Steering::new();
    // Queued before the first completion returns, as if typed during the run.
    steering.push("also handle the edge case");
    let options = RunOptions { steering: steering.clone(), ..RunOptions::default() };

    let report = agent.run_with(&mut session, "start", options).await.unwrap();
    assert_eq!(report.response, "First answer.");
    let roles: Vec<Role> = session.messages.iter().map(|message| message.role).collect();
    assert_eq!(roles, [Role::User, Role::User, Role::Assistant]);
    assert_eq!(session.messages[1].text(), "also handle the edge case");
    assert!(steering.is_empty());
}

/// Queues a steering message while its first completion is being produced.
struct SteersWhileAnswering {
    steering: Steering,
    calls: std::sync::atomic::AtomicUsize,
}

#[async_trait]
impl ModelProvider for SteersWhileAnswering {
    fn id(&self) -> &str {
        "steers"
    }

    async fn complete(
        &self,
        _: CompletionRequest,
        _: CancellationToken,
    ) -> Result<ProviderStream, ProviderError> {
        let call = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if call == 0 {
            self.steering.push("one more thing");
        }
        let events = text_response(format!("answer {call}"), Usage::default());
        Ok(Box::pin(stream::iter(events.into_iter().map(Ok))))
    }
}

#[tokio::test]
async fn a_message_queued_while_the_model_answers_extends_the_run() {
    let temp = tempdir().unwrap();
    let steering = Steering::new();
    let provider = Arc::new(SteersWhileAnswering {
        steering: steering.clone(),
        calls: std::sync::atomic::AtomicUsize::new(0),
    });
    let agent = Agent::new(
        provider.clone(),
        Arc::new(MemoryStore::new()),
        ToolRegistry::new(),
        RuntimeConfig::default(),
    );
    let mut session = agent.create_session(temp.path().to_path_buf()).await.unwrap();
    let options = RunOptions { steering, ..RunOptions::default() };

    let report = agent.run_with(&mut session, "start", options).await.unwrap();
    assert_eq!(report.steps, 2);
    assert_eq!(report.response, "answer 1");
    let roles: Vec<Role> = session.messages.iter().map(|message| message.role).collect();
    assert_eq!(roles, [Role::User, Role::Assistant, Role::User, Role::Assistant]);
    assert_eq!(session.messages[2].text(), "one more thing");
}

#[tokio::test]
async fn interrupted_sessions_recover_and_dangling_tool_calls_are_closed() {
    let temp = tempdir().unwrap();
    let provider =
        Arc::new(RecordingProvider::new([text_response("Recovered.", Usage::default())]));
    let store = Arc::new(MemoryStore::new());
    let agent =
        Agent::new(provider.clone(), store.clone(), standard_registry(), RuntimeConfig::default());
    let mut session = agent.create_session(temp.path().to_path_buf()).await.unwrap();

    // Simulate a crash: an assistant turn with two calls, one result, status Running.
    let first = ToolCall::new("read_file", json!({"path": "a"}));
    let second = ToolCall::new("write_file", json!({"path": "b", "content": ""}));
    session.push(Message::user("do it"));
    session.push(Message::assistant("").with_tool_calls(vec![first.clone(), second.clone()]));
    session.push(Message::tool(first.id.clone(), "read_file", "contents"));
    session.status = SessionStatus::Running;
    store.save(&session).await.unwrap();

    let error = agent.run(&mut session, "continue", CancellationToken::new()).await.unwrap_err();
    assert!(matches!(error, RuntimeError::InvalidState(SessionStatus::Running)));

    assert!(agent.recover_interrupted(&mut session).await.unwrap());
    assert!(!agent.recover_interrupted(&mut session).await.unwrap(), "recovery is idempotent");
    assert_eq!(session.status, SessionStatus::Idle);

    agent.run(&mut session, "continue", CancellationToken::new()).await.unwrap();
    let sent = &provider.requests()[0].messages;
    let repaired = sent
        .iter()
        .find(|message| message.tool_call_id.as_ref() == Some(&second.id))
        .expect("the unanswered call must receive a synthetic result");
    assert!(repaired.text().contains("interrupted"));
    assert_eq!(repaired.metadata["synthetic"], true);
    let results = sent.iter().filter(|message| message.role == Role::Tool).count();
    assert_eq!(results, 2, "answered calls are not duplicated");
    let position = |id| sent.iter().position(|m: &Message| m.tool_call_id.as_ref() == Some(id));
    assert!(position(&second.id) < sent.iter().rposition(|m| m.role == Role::User));
}

#[tokio::test]
async fn identical_tool_turns_are_warned_about_and_then_stopped() {
    let temp = tempdir().unwrap();
    tokio::fs::write(temp.path().join("a.txt"), "a").await.unwrap();
    let turn = || {
        vec![
            StreamEvent::ToolCall(ToolCall::new("read_file", json!({"path": "a.txt"}))),
            StreamEvent::Done(StopReason::ToolUse),
        ]
    };
    let provider = Arc::new(ScriptedProvider::new((0..6).map(|_| turn())));
    let store = Arc::new(MemoryStore::new());
    let agent = Agent::new(provider, store.clone(), standard_registry(), RuntimeConfig::default());
    let mut session = agent.create_session(temp.path().to_path_buf()).await.unwrap();

    let error = agent.run(&mut session, "loop", CancellationToken::new()).await.unwrap_err();
    assert!(matches!(error, RuntimeError::Stalled { repeats: 6 }), "{error}");
    assert_eq!(session.status, SessionStatus::Idle);

    let results: Vec<String> = session
        .messages
        .iter()
        .filter(|message| message.role == Role::Tool)
        .map(Message::text)
        .collect();
    assert_eq!(results.len(), 6, "every call, including the unrun last one, has a result");
    assert!(!results[1].contains("[harness]"));
    assert!(results[2].contains("[harness]"), "the third identical turn carries the warning");
    assert!(results[5].contains("Not run"));
    let events = store.events(session.id).await.unwrap();
    assert!(matches!(
        events.last().unwrap().kind,
        EventKind::RunFinished { reason: FinishReason::ToolError, .. }
    ));
}

#[tokio::test]
async fn varying_tool_calls_never_trip_the_repetition_guard() {
    let temp = tempdir().unwrap();
    let turns = (0..8).map(|index| {
        vec![
            StreamEvent::ToolCall(ToolCall::new("read_file", json!({"path": format!("{index}")}))),
            StreamEvent::Done(StopReason::ToolUse),
        ]
    });
    let provider =
        Arc::new(ScriptedProvider::new(turns.chain([text_response("done", Usage::default())])));
    let agent = Agent::new(
        provider,
        Arc::new(MemoryStore::new()),
        standard_registry(),
        RuntimeConfig::default(),
    );
    let mut session = agent.create_session(temp.path().to_path_buf()).await.unwrap();
    let report = agent.run(&mut session, "go", CancellationToken::new()).await.unwrap();
    assert_eq!(report.reason, FinishReason::Completed);
    assert!(session.messages.iter().all(|message| !message.text().contains("[harness]")));
}

#[tokio::test]
async fn an_empty_end_of_turn_completes_the_run() {
    let temp = tempdir().unwrap();
    let provider = Arc::new(ScriptedProvider::new([vec![StreamEvent::Done(StopReason::EndTurn)]]));
    let agent = Agent::new(
        provider,
        Arc::new(MemoryStore::new()),
        ToolRegistry::new(),
        RuntimeConfig::default(),
    );
    let mut session = agent.create_session(temp.path().to_path_buf()).await.unwrap();
    let report = agent.run(&mut session, "hi", CancellationToken::new()).await.unwrap();
    assert_eq!(report.reason, FinishReason::Completed);
    assert_eq!(report.response, "");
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

/// Reports usage, then cancels the run while the reply is still streaming.
struct CancelAfterUsage(CancellationToken);

#[async_trait]
impl ModelProvider for CancelAfterUsage {
    fn id(&self) -> &str {
        "cancel-after-usage"
    }

    async fn complete(
        &self,
        _: CompletionRequest,
        _: CancellationToken,
    ) -> Result<ProviderStream, ProviderError> {
        use futures::StreamExt as _;
        let token = self.0.clone();
        let usage = Usage { input_tokens: 70, output_tokens: 3, ..Usage::default() };
        Ok(Box::pin(stream::iter([Ok(StreamEvent::Usage(usage))]).chain(stream::once(
            async move {
                token.cancel();
                std::future::pending().await
            },
        ))))
    }
}

#[tokio::test]
async fn tokens_reported_before_a_reply_was_interrupted_are_still_counted() {
    let spent = Usage { input_tokens: 70, output_tokens: 3, ..Usage::default() };
    let finished_usage = |events: &[harness_core::Event]| match events.last().unwrap().kind {
        EventKind::RunFinished { usage, .. } => usage,
        ref other => panic!("expected RunFinished, got {other:?}"),
    };

    // The stream breaks after the provider said what the request cost.
    let temp = tempdir().unwrap();
    let provider = Arc::new(ScriptedProvider::new([]));
    provider.push_stream(vec![
        Ok(StreamEvent::Usage(spent)),
        Ok(StreamEvent::TextDelta("partial".into())),
        Err(ProviderError::new(harness_provider::ProviderErrorKind::Protocol, "connection reset")),
    ]);
    let store = Arc::new(MemoryStore::new());
    let agent = Agent::new(provider, store.clone(), ToolRegistry::new(), RuntimeConfig::default());
    let mut session = agent.create_session(temp.path().to_path_buf()).await.unwrap();
    let error = agent.run(&mut session, "go", CancellationToken::new()).await.unwrap_err();
    assert!(matches!(error, RuntimeError::Provider(_)));
    assert_eq!(finished_usage(&store.events(session.id).await.unwrap()), spent);
    assert_eq!(session.usage, spent);

    // The user cancels after the provider said what the request cost.
    let cancellation = CancellationToken::new();
    let store = Arc::new(MemoryStore::new());
    let agent = Agent::new(
        Arc::new(CancelAfterUsage(cancellation.clone())),
        store.clone(),
        ToolRegistry::new(),
        RuntimeConfig::default(),
    );
    let mut session = agent.create_session(temp.path().to_path_buf()).await.unwrap();
    let error = agent.run(&mut session, "go", cancellation).await.unwrap_err();
    assert!(matches!(error, RuntimeError::Cancelled));
    assert_eq!(finished_usage(&store.events(session.id).await.unwrap()), spent);
    assert_eq!(session.usage, spent);
}

#[tokio::test]
async fn a_session_locked_by_someone_else_cannot_be_run_or_recovered() {
    let temp = tempdir().unwrap();
    let store = Arc::new(MemoryStore::new());
    let provider = Arc::new(ScriptedProvider::new([text_response("ok", Usage::default())]));
    let agent = Agent::new(provider, store.clone(), ToolRegistry::new(), RuntimeConfig::default());
    let mut session = agent.create_session(temp.path().to_path_buf()).await.unwrap();

    let held = store.lock(session.id).await.unwrap();
    let error = agent.run(&mut session, "go", CancellationToken::new()).await.unwrap_err();
    assert!(
        matches!(error, RuntimeError::Store(harness_runtime::StoreError::Locked { .. })),
        "{error}"
    );
    assert!(session.messages.is_empty(), "a refused run writes nothing");

    // A session that looks interrupted but is held is still running elsewhere.
    session.status = SessionStatus::Running;
    assert!(agent.recover_interrupted(&mut session).await.is_err());
    assert_eq!(session.status, SessionStatus::Running);

    drop(held);
    session.status = SessionStatus::Idle;
    agent.run(&mut session, "go", CancellationToken::new()).await.unwrap();
    // The run released its own lock when it finished.
    assert!(store.lock(session.id).await.is_ok());
}
