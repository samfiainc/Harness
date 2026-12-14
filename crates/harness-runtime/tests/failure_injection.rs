use std::{
    io,
    path::PathBuf,
    sync::{Arc, Mutex},
};

use async_trait::async_trait;
use harness_core::{
    Event, EventKind, FinishReason, Role, RuntimeConfig, Session, SessionId, SessionStatus,
};
use harness_provider::{ModelProvider, ScriptedProvider};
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
