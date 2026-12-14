use std::{
    collections::{BTreeMap, btree_map::Entry},
    sync::{Arc, Mutex, PoisonError},
};

use async_trait::async_trait;
use harness_core::{Event, Session, SessionId};

use crate::{LockHolder, SessionGuard, SessionStore, SessionSummary, StoreError};

#[derive(Debug, Default)]
pub struct MemoryStore {
    sessions: Mutex<BTreeMap<SessionId, Session>>,
    events: Mutex<BTreeMap<SessionId, Vec<Event>>>,
    /// Sessions that are locked, and by whom. Shared with the guards.
    locks: Arc<Mutex<BTreeMap<SessionId, LockHolder>>>,
}

impl MemoryStore {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

#[async_trait]
impl SessionStore for MemoryStore {
    async fn save(&self, session: &Session) -> Result<(), StoreError> {
        self.sessions
            .lock()
            .expect("memory session lock poisoned")
            .insert(session.id, session.clone());
        Ok(())
    }

    async fn append(&self, event: &Event) -> Result<(), StoreError> {
        let mut events = self.events.lock().expect("memory event lock poisoned");
        let session_events = events.entry(event.session_id).or_default();
        let expected = session_events.last().map_or(1, |last| last.sequence + 1);
        if event.sequence != expected {
            return Err(StoreError::SequenceConflict {
                session: event.session_id,
                expected,
                actual: event.sequence,
            });
        }
        session_events.push(event.clone());
        Ok(())
    }

    async fn load(&self, id: SessionId) -> Result<Session, StoreError> {
        self.sessions
            .lock()
            .expect("memory session lock poisoned")
            .get(&id)
            .cloned()
            .ok_or(StoreError::NotFound(id))
    }

    async fn events(&self, id: SessionId) -> Result<Vec<Event>, StoreError> {
        if !self.sessions.lock().expect("memory session lock poisoned").contains_key(&id) {
            return Err(StoreError::NotFound(id));
        }
        Ok(self
            .events
            .lock()
            .expect("memory event lock poisoned")
            .get(&id)
            .cloned()
            .unwrap_or_default())
    }

    async fn list(&self) -> Result<Vec<SessionSummary>, StoreError> {
        let mut sessions = self
            .sessions
            .lock()
            .expect("memory session lock poisoned")
            .values()
            .map(SessionSummary::from)
            .collect::<Vec<_>>();
        sessions.sort_by_key(|session| std::cmp::Reverse(session.updated_at));
        Ok(sessions)
    }

    async fn delete(&self, id: SessionId) -> Result<(), StoreError> {
        // Held across the removal so the session cannot be locked meanwhile.
        let locks = self.locks.lock().expect("memory lock table poisoned");
        if let Some(holder) = locks.get(&id) {
            return Err(StoreError::Locked { session: id, holder: holder.clone() });
        }
        if self.sessions.lock().expect("memory session lock poisoned").remove(&id).is_none() {
            return Err(StoreError::NotFound(id));
        }
        self.events.lock().expect("memory event lock poisoned").remove(&id);
        Ok(())
    }

    /// Locks the session against other users of this store. Clones of the
    /// surrounding `Arc` share the lock; separate stores share nothing.
    async fn lock(&self, id: SessionId) -> Result<SessionGuard, StoreError> {
        if !self.sessions.lock().expect("memory session lock poisoned").contains_key(&id) {
            return Err(StoreError::NotFound(id));
        }
        match self.locks.lock().expect("memory lock table poisoned").entry(id) {
            Entry::Occupied(held) => {
                Err(StoreError::Locked { session: id, holder: held.get().clone() })
            }
            Entry::Vacant(free) => {
                free.insert(LockHolder::current());
                let locks = Arc::clone(&self.locks);
                Ok(SessionGuard::new(move || {
                    // Runs in a destructor, so it must not panic on poison.
                    locks.lock().unwrap_or_else(PoisonError::into_inner).remove(&id);
                }))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use harness_core::{Event, EventKind, Session};

    use super::*;

    #[tokio::test]
    async fn enforces_contiguous_sequences_per_session() {
        let store = MemoryStore::new();
        let session = Session::new("/workspace".into(), "mock");
        store.save(&session).await.unwrap();
        let event = harness_core::Event::new(session.id, 2, EventKind::RunCancelled);
        assert!(matches!(
            store.append(&event).await,
            Err(StoreError::SequenceConflict { expected: 1, .. })
        ));
    }

    #[tokio::test]
    async fn a_locked_session_is_refused_until_its_guard_is_dropped() {
        let store = MemoryStore::new();
        let session = Session::new("/workspace".into(), "mock");
        let other = Session::new("/workspace".into(), "mock");
        store.save(&session).await.unwrap();
        store.save(&other).await.unwrap();

        let guard = store.lock(session.id).await.unwrap();
        assert!(guard.is_exclusive() && !guard.is_lost());

        match store.lock(session.id).await {
            Err(StoreError::Locked { session: id, holder }) => {
                assert_eq!(id, session.id);
                assert_eq!(holder.pid, std::process::id());
            }
            other => panic!("expected the session to be locked, got {other:?}"),
        }
        let _other = store.lock(other.id).await.unwrap();

        drop(guard);
        let _reacquired = store.lock(session.id).await.unwrap();
    }

    #[tokio::test]
    async fn locking_an_unknown_session_is_not_found() {
        let store = MemoryStore::new();
        let id = harness_core::SessionId::new();

        assert!(
            matches!(store.lock(id).await, Err(StoreError::NotFound(missing)) if missing == id)
        );
    }

    #[tokio::test]
    async fn a_guard_may_outlive_its_store() {
        let store = MemoryStore::new();
        let session = Session::new("/workspace".into(), "mock");
        store.save(&session).await.unwrap();
        let guard = store.lock(session.id).await.unwrap();

        drop(store);
        drop(guard);
    }

    #[tokio::test]
    async fn deleting_removes_the_snapshot_and_the_events() {
        let store = MemoryStore::new();
        let session = Session::new("/workspace".into(), "mock");
        let kept = Session::new("/workspace".into(), "mock");
        store.save(&session).await.unwrap();
        store.save(&kept).await.unwrap();
        store.append(&Event::new(session.id, 1, EventKind::RunCancelled)).await.unwrap();

        store.delete(session.id).await.unwrap();

        assert!(matches!(store.load(session.id).await, Err(StoreError::NotFound(_))));
        assert!(matches!(store.events(session.id).await, Err(StoreError::NotFound(_))));
        assert!(matches!(store.delete(session.id).await, Err(StoreError::NotFound(_))));
        assert_eq!(store.list().await.unwrap().len(), 1);
        // A session saved again under the same ID starts a new history.
        store.save(&session).await.unwrap();
        store.append(&Event::new(session.id, 1, EventKind::RunCancelled)).await.unwrap();
    }

    #[tokio::test]
    async fn a_locked_session_cannot_be_deleted() {
        let store = MemoryStore::new();
        let session = Session::new("/workspace".into(), "mock");
        store.save(&session).await.unwrap();
        let guard = store.lock(session.id).await.unwrap();

        assert!(matches!(
            store.delete(session.id).await,
            Err(StoreError::Locked { session: id, .. }) if id == session.id
        ));
        assert_eq!(store.load(session.id).await.unwrap(), session);

        drop(guard);
        store.delete(session.id).await.unwrap();
    }
}
