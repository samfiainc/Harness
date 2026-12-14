use std::{collections::BTreeMap, sync::Mutex};

use async_trait::async_trait;
use harness_core::{Event, Session, SessionId};

use crate::{SessionStore, SessionSummary, StoreError};

#[derive(Debug, Default)]
pub struct MemoryStore {
    sessions: Mutex<BTreeMap<SessionId, Session>>,
    events: Mutex<BTreeMap<SessionId, Vec<Event>>>,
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
}

#[cfg(test)]
mod tests {
    use harness_core::{EventKind, Session};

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
}
