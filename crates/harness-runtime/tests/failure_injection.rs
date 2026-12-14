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
use harness_runtime::{Agent, MemoryStore, RuntimeError, SessionStore, SessionSummary, StoreError};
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
