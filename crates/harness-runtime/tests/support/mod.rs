//! Helpers shared by the file store tests.
#![allow(dead_code, reason = "each test binary uses a different subset")]

use std::path::{Path, PathBuf};

use async_trait::async_trait;
use harness_core::{Event, EventKind, MessageId, Session, SessionId};
use harness_runtime::{FileSessionStore, SessionStore, SessionSummary, StoreError};

pub fn session_dir(root: &Path, id: SessionId) -> PathBuf {
    root.join(id.into_uuid().simple().to_string())
}

pub fn events_path(root: &Path, id: SessionId) -> PathBuf {
    session_dir(root, id).join("events.jsonl")
}

pub fn snapshot_path(root: &Path, id: SessionId) -> PathBuf {
    session_dir(root, id).join("session.json")
}

pub async fn saved_session(store: &FileSessionStore) -> Session {
    let session = Session::new("/workspace".into(), "mock");
    store.save(&session).await.unwrap();
    session
}

pub fn delta(session: &Session, sequence: u64) -> Event {
    Event::new(
        session.id,
        sequence,
        EventKind::TextDelta { message_id: MessageId::nil(), delta: format!("delta {sequence}") },
    )
}

pub fn durable(session: &Session, sequence: u64) -> Event {
    Event::new(session.id, sequence, EventKind::Checkpoint { label: format!("event {sequence}") })
}

pub fn lines(events: &[Event]) -> Vec<u8> {
    let mut bytes = Vec::new();
    for event in events {
        serde_json::to_writer(&mut bytes, event).unwrap();
        bytes.push(b'\n');
    }
    bytes
}

/// A store that implements only the required methods.
pub struct MinimalStore;

#[async_trait]
impl SessionStore for MinimalStore {
    async fn save(&self, _: &Session) -> Result<(), StoreError> {
        Ok(())
    }

    async fn append(&self, _: &Event) -> Result<(), StoreError> {
        Ok(())
    }

    async fn load(&self, id: SessionId) -> Result<Session, StoreError> {
        Err(StoreError::NotFound(id))
    }

    async fn events(&self, id: SessionId) -> Result<Vec<Event>, StoreError> {
        Err(StoreError::NotFound(id))
    }

    async fn list(&self) -> Result<Vec<SessionSummary>, StoreError> {
        Ok(Vec::new())
    }
}
