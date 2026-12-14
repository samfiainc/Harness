use std::{
    io,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};

use async_trait::async_trait;
use futures::stream;
use harness_core::{
    Event, EventKind, FinishReason, Role, RuntimeConfig, Session, SessionId, SessionStatus, Usage,
};
use harness_provider::{
    CompletionRequest, ModelProvider, ProviderError, ProviderStream, ScriptedProvider, StopReason,
    StreamEvent, text_response,
};
use harness_runtime::{
    Agent, FileSessionStore, MemoryStore, RuntimeError, SessionStore, SessionSummary, StoreError,
};
use harness_tools::ToolRegistry;
use tempfile::tempdir;
use tokio_util::sync::CancellationToken;

type AppendPredicate = Box<dyn Fn(&Event) -> bool + Send + Sync>;
type SavePredicate = Box<dyn Fn(&Session) -> bool + Send + Sync>;

#[derive(Default)]
struct FaultInjectingStore {
    inner: MemoryStore,
    append_failure: Mutex<Option<AppendPredicate>>,
    save_failure: Mutex<Option<SavePredicate>>,
}

impl FaultInjectingStore {
    fn fail_next_append_when(&self, predicate: impl Fn(&Event) -> bool + Send + Sync + 'static) {
        *self.append_failure.lock().expect("append failure lock poisoned") =
            Some(Box::new(predicate));
    }

    fn fail_next_save_when(&self, predicate: impl Fn(&Session) -> bool + Send + Sync + 'static) {
        *self.save_failure.lock().expect("save failure lock poisoned") = Some(Box::new(predicate));
    }
}

#[async_trait]
impl SessionStore for FaultInjectingStore {
    async fn save(&self, session: &Session) -> Result<(), StoreError> {
        let should_fail = {
            let mut failure = self.save_failure.lock().expect("save failure lock poisoned");
            failure.as_ref().is_some_and(|predicate| predicate(session)) && failure.take().is_some()
        };
        if should_fail {
            return Err(injected_failure("snapshot save"));
        }
        self.inner.save(session).await
    }

    async fn append(&self, event: &Event) -> Result<(), StoreError> {
        let should_fail = {
            let mut failure = self.append_failure.lock().expect("append failure lock poisoned");
            failure.as_ref().is_some_and(|predicate| predicate(event)) && failure.take().is_some()
        };
        if should_fail {
            return Err(injected_failure("event append"));
        }
        self.inner.append(event).await
    }

    async fn load(&self, id: SessionId) -> Result<Session, StoreError> {
        self.inner.load(id).await
    }

    async fn events(&self, id: SessionId) -> Result<Vec<Event>, StoreError> {
        self.inner.events(id).await
    }

    async fn list(&self) -> Result<Vec<SessionSummary>, StoreError> {
        self.inner.list().await
    }
}

fn injected_failure(operation: &str) -> StoreError {
    StoreError::Io {
        path: PathBuf::from(format!("injected {operation}")),
        source: io::Error::other(format!("injected {operation} failure")),
    }
}

fn agent(provider: Arc<dyn ModelProvider>, store: Arc<FaultInjectingStore>) -> Agent {
    Agent::new(provider, store, ToolRegistry::new(), RuntimeConfig::default())
}

#[tokio::test]
async fn append_failure_leaves_session_and_event_log_at_last_durable_state() {
    let temp = tempdir().unwrap();
    let provider = Arc::new(ScriptedProvider::text("not reached"));
    let store = Arc::new(FaultInjectingStore::default());
    let agent = agent(provider.clone(), store.clone());
    let mut session = agent.create_session(temp.path().to_path_buf()).await.unwrap();
    let before_run = store.load(session.id).await.unwrap();
    store.fail_next_append_when(|event| matches!(event.kind, EventKind::RunStarted { .. }));

    let result = agent.run(&mut session, "Do not start", CancellationToken::new()).await;

    assert!(matches!(result, Err(RuntimeError::Store(StoreError::Io { .. }))));
    assert_eq!(provider.requests(), 0);
    assert_eq!(session, before_run);
    assert_eq!(store.load(session.id).await.unwrap(), before_run);
    let events = store.events(session.id).await.unwrap();
    assert_eq!(events.len(), 1);
    assert!(matches!(events[0].kind, EventKind::SessionCreated { .. }));
}

#[tokio::test]
async fn terminal_snapshot_failure_returns_error_despite_durable_terminal_event() {
    let temp = tempdir().unwrap();
    let store = Arc::new(FaultInjectingStore::default());
    let agent = agent(Arc::new(ScriptedProvider::text("done")), store.clone());
    let mut session = agent.create_session(temp.path().to_path_buf()).await.unwrap();
    store.fail_next_save_when(|snapshot| {
        snapshot.status == SessionStatus::Idle
            && snapshot.messages.last().is_some_and(|message| message.role == Role::Assistant)
    });

    let result = agent.run(&mut session, "Finish", CancellationToken::new()).await;

    assert!(matches!(result, Err(RuntimeError::Store(StoreError::Io { .. }))));
    assert_eq!(session.status, SessionStatus::Idle);
    let events = store.events(session.id).await.unwrap();
    assert!(matches!(
        events.last().unwrap().kind,
        EventKind::RunFinished { reason: FinishReason::Completed, .. }
    ));
    let recovered = store.load(session.id).await.unwrap();
    assert_eq!(recovered.status, SessionStatus::Running);
    assert_ne!(recovered, session);
}

#[tokio::test]
async fn terminal_append_failure_never_claims_durable_completion() {
    let temp = tempdir().unwrap();
    let store = Arc::new(FaultInjectingStore::default());
    let agent = agent(Arc::new(ScriptedProvider::text("done")), store.clone());
    let mut session = agent.create_session(temp.path().to_path_buf()).await.unwrap();
    store.fail_next_append_when(|event| {
        matches!(event.kind, EventKind::RunFinished { reason: FinishReason::Completed, .. })
    });

    let result = agent.run(&mut session, "Finish", CancellationToken::new()).await;

    assert!(matches!(result, Err(RuntimeError::Store(StoreError::Io { .. }))));
    assert_eq!(session.status, SessionStatus::Running);
    assert_eq!(store.load(session.id).await.unwrap(), session);
    let events = store.events(session.id).await.unwrap();
    assert!(!events.iter().any(|event| matches!(event.kind, EventKind::RunFinished { .. })));
    assert!(matches!(
        events.last().unwrap().kind,
        EventKind::Message(ref message) if message.role == Role::Assistant
    ));
}

struct CancelWithReadyDoneProvider;

#[async_trait]
impl ModelProvider for CancelWithReadyDoneProvider {
    fn id(&self) -> &str {
        "cancel-with-ready-done"
    }

    async fn complete(
        &self,
        _: CompletionRequest,
        cancellation: CancellationToken,
    ) -> Result<ProviderStream, ProviderError> {
        cancellation.cancel();
        Ok(Box::pin(stream::iter([
            Ok(StreamEvent::TextDelta("too late".into())),
            Ok(StreamEvent::Done(StopReason::EndTurn)),
        ])))
    }
}

#[tokio::test]
async fn pre_cancelled_run_persists_cancellation_without_calling_provider() {
    let temp = tempdir().unwrap();
    let provider = Arc::new(ScriptedProvider::text("not reached"));
    let store = Arc::new(FaultInjectingStore::default());
    let agent = agent(provider.clone(), store.clone());
    let mut session = agent.create_session(temp.path().to_path_buf()).await.unwrap();
    let cancellation = CancellationToken::new();
    cancellation.cancel();

    let result = agent.run(&mut session, "Cancel before polling", cancellation).await;

    assert!(matches!(result, Err(RuntimeError::Cancelled)));
    assert_eq!(provider.requests(), 0);
    assert_eq!(session.status, SessionStatus::Idle);
    assert_eq!(store.load(session.id).await.unwrap(), session);
    let events = store.events(session.id).await.unwrap();
    assert_eq!(
        events.iter().filter(|event| matches!(event.kind, EventKind::RunFinished { .. })).count(),
        1
    );
    assert!(matches!(
        events.last().unwrap().kind,
        EventKind::RunFinished { reason: FinishReason::Cancelled, .. }
    ));
    assert_eq!(
        events.iter().filter(|event| matches!(event.kind, EventKind::Message(_))).count(),
        1
    );
}

#[tokio::test]
async fn cancellation_wins_when_provider_done_is_already_ready() {
    let temp = tempdir().unwrap();
    let store = Arc::new(FaultInjectingStore::default());
    let agent = agent(Arc::new(CancelWithReadyDoneProvider), store.clone());
    let mut session = agent.create_session(temp.path().to_path_buf()).await.unwrap();

    let result = agent.run(&mut session, "Race cancellation", CancellationToken::new()).await;

    assert!(matches!(result, Err(RuntimeError::Cancelled)));
    assert_eq!(session.status, SessionStatus::Idle);
    assert_eq!(store.load(session.id).await.unwrap(), session);
    let events = store.events(session.id).await.unwrap();
    assert!(!events.iter().any(|event| matches!(event.kind, EventKind::TextDelta { .. })));
    assert!(!events.iter().any(|event| {
        matches!(
            event.kind,
            EventKind::Message(ref message) if message.role == Role::Assistant
        )
    }));
    assert_eq!(
        events.iter().filter(|event| matches!(event.kind, EventKind::RunFinished { .. })).count(),
        1
    );
    assert!(matches!(
        events.last().unwrap().kind,
        EventKind::RunFinished { reason: FinishReason::Cancelled, .. }
    ));
}

#[derive(Default)]
struct DisconnectOnceProvider {
    calls: AtomicUsize,
}

#[async_trait]
impl ModelProvider for DisconnectOnceProvider {
    fn id(&self) -> &str {
        "disconnect-once"
    }

    async fn complete(
        &self,
        _: CompletionRequest,
        _: CancellationToken,
    ) -> Result<ProviderStream, ProviderError> {
        let events = if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
            vec![StreamEvent::TextDelta("partial".into())]
        } else {
            text_response("recovered", Usage::default())
        };
        Ok(Box::pin(stream::iter(events.into_iter().map(Ok))))
    }
}

#[tokio::test]
async fn provider_disconnect_persists_failed_state_and_allows_recovery_run() {
    let temp = tempdir().unwrap();
    let provider = Arc::new(DisconnectOnceProvider::default());
    let store = Arc::new(FaultInjectingStore::default());
    let agent = agent(provider.clone(), store.clone());
    let mut session = agent.create_session(temp.path().to_path_buf()).await.unwrap();

    let error = agent.run(&mut session, "Disconnect", CancellationToken::new()).await.unwrap_err();

    assert!(matches!(
        error,
        RuntimeError::Protocol(ref message) if message.contains("without a terminal Done event")
    ));
    assert_eq!(session.status, SessionStatus::Failed);
    assert_eq!(store.load(session.id).await.unwrap(), session);
    let events = store.events(session.id).await.unwrap();
    assert!(events.iter().any(|event| matches!(
        event.kind,
        EventKind::TextDelta { ref delta, .. } if delta == "partial"
    )));
    assert!(events.iter().any(|event| matches!(
        event.kind,
        EventKind::Error { ref message, .. } if message.contains("without a terminal Done event")
    )));
    assert!(matches!(
        events.last().unwrap().kind,
        EventKind::RunFinished { reason: FinishReason::ProviderError, .. }
    ));
    assert!(!events.iter().any(|event| {
        matches!(
            event.kind,
            EventKind::Message(ref message) if message.role == Role::Assistant
        )
    }));

    let report = agent.run(&mut session, "Retry", CancellationToken::new()).await.unwrap();

    assert_eq!(report.reason, FinishReason::Completed);
    assert_eq!(report.response, "recovered");
    assert_eq!(session.status, SessionStatus::Idle);
    assert_eq!(store.load(session.id).await.unwrap(), session);
    assert_eq!(provider.calls.load(Ordering::SeqCst), 2);
    assert_eq!(
        session.messages.iter().map(|message| message.role).collect::<Vec<_>>(),
        vec![Role::User, Role::User, Role::Assistant]
    );
    let events = store.events(session.id).await.unwrap();
    let terminal_reasons = events
        .iter()
        .filter_map(|event| match event.kind {
            EventKind::RunFinished { reason, .. } => Some(reason),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(terminal_reasons, vec![FinishReason::ProviderError, FinishReason::Completed]);
}

fn file_agent(provider: Arc<dyn ModelProvider>, store: Arc<FileSessionStore>) -> Agent {
    Agent::new(provider, store, ToolRegistry::new(), RuntimeConfig::default())
}

#[tokio::test]
async fn a_run_on_the_file_store_ends_with_a_current_snapshot_and_a_contiguous_log() {
    let temp = tempdir().unwrap();
    let store = Arc::new(FileSessionStore::new(temp.path().join("sessions")).await.unwrap());
    let agent = file_agent(Arc::new(ScriptedProvider::text("done")), store.clone());
    let mut session = agent.create_session(temp.path().to_path_buf()).await.unwrap();

    agent.run(&mut session, "Finish", CancellationToken::new()).await.unwrap();

    // What another process would read from disk right now.
    let reopened = FileSessionStore::new(temp.path().join("sessions")).await.unwrap();
    assert_eq!(reopened.load(session.id).await.unwrap(), session);
    let journal = reopened.journal(session.id).await.unwrap();
    assert!(journal.is_complete(), "{:?}", journal.recovery);
    assert_eq!(journal.events.len() as u64 + 1, session.next_sequence);
    assert!(matches!(
        journal.events.last().unwrap().kind,
        EventKind::RunFinished { reason: FinishReason::Completed, .. }
    ));
    let listed = reopened.list().await.unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].message_count, session.messages.len());
    assert_eq!(listed[0].status, SessionStatus::Idle);
}

#[tokio::test]
async fn a_failed_stream_on_the_file_store_keeps_its_deltas_and_the_next_run_continues() {
    let temp = tempdir().unwrap();
    let store = Arc::new(FileSessionStore::new(temp.path().join("sessions")).await.unwrap());
    let agent = file_agent(Arc::new(DisconnectOnceProvider::default()), store.clone());
    let mut session = agent.create_session(temp.path().to_path_buf()).await.unwrap();

    agent.run(&mut session, "Disconnect", CancellationToken::new()).await.unwrap_err();

    assert_eq!(session.status, SessionStatus::Failed);
    assert_eq!(store.load(session.id).await.unwrap(), session);
    let events = store.events(session.id).await.unwrap();
    assert!(events.iter().any(|event| matches!(
        event.kind,
        EventKind::TextDelta { ref delta, .. } if delta == "partial"
    )));

    agent.run(&mut session, "Retry", CancellationToken::new()).await.unwrap();

    assert_eq!(store.load(session.id).await.unwrap(), session);
    assert!(store.journal(session.id).await.unwrap().is_complete());
}

#[tokio::test]
async fn a_session_whose_process_died_mid_stream_resumes_from_disk() {
    let temp = tempdir().unwrap();
    let root = temp.path().join("sessions");
    let store = Arc::new(FileSessionStore::new(&root).await.unwrap());
    let agent = file_agent(Arc::new(ScriptedProvider::text("first")), store.clone());
    let mut session = agent.create_session(temp.path().to_path_buf()).await.unwrap();
    agent.run(&mut session, "First", CancellationToken::new()).await.unwrap();
    // The next response was streaming when the process died: its deltas are
    // in the log, and the snapshot was last written before them.
    let message_id = harness_core::MessageId::new();
    for offset in 0..3 {
        let delta = EventKind::TextDelta { message_id, delta: format!("token {offset}") };
        store.append(&Event::new(session.id, session.next_sequence + offset, delta)).await.unwrap();
    }
    drop(agent);
    drop(store);

    let store = Arc::new(FileSessionStore::new(&root).await.unwrap());
    let mut resumed = store.load(session.id).await.unwrap();
    assert_eq!(resumed.next_sequence, session.next_sequence + 3);
    let agent = file_agent(Arc::new(ScriptedProvider::text("second")), store.clone());

    let report = agent.run(&mut resumed, "Second", CancellationToken::new()).await.unwrap();

    assert_eq!(report.response, "second");
    assert_eq!(store.load(session.id).await.unwrap(), resumed);
    let journal = store.journal(session.id).await.unwrap();
    assert!(journal.is_complete(), "{:?}", journal.recovery);
    assert_eq!(journal.events.len() as u64 + 1, resumed.next_sequence);
}

#[tokio::test]
async fn a_run_is_refused_when_its_event_cannot_be_appended_in_sequence() {
    let temp = tempdir().unwrap();
    let root = temp.path().join("sessions");
    let store = Arc::new(FileSessionStore::new(&root).await.unwrap());
    let provider = Arc::new(ScriptedProvider::text("not reached"));
    let agent = file_agent(provider.clone(), store.clone());
    let mut session = agent.create_session(temp.path().to_path_buf()).await.unwrap();
    // Another writer got ahead of this copy of the session.
    let other = FileSessionStore::new(&root).await.unwrap();
    other
        .append(&Event::new(
            session.id,
            session.next_sequence,
            EventKind::Checkpoint { label: "written elsewhere".into() },
        ))
        .await
        .unwrap();
    let before = session.clone();

    let result = agent.run(&mut session, "Do not start", CancellationToken::new()).await;

    assert!(matches!(result, Err(RuntimeError::Store(StoreError::SequenceConflict { .. }))));
    assert_eq!(provider.requests(), 0);
    assert_eq!(session, before);
    assert_eq!(store.events(session.id).await.unwrap().len(), 2);
}
