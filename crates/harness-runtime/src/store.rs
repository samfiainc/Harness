use std::path::PathBuf;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use harness_core::{Event, Session, SessionId, SessionStatus};
use thiserror::Error;

use crate::{JournalIssue, LockHolder, SessionGuard};

#[derive(Debug, Error)]
pub enum StoreError {
    #[error("session not found: {0}")]
    NotFound(SessionId),
    #[error("event sequence conflict in session {session}: expected {expected}, got {actual}")]
    SequenceConflict { session: SessionId, expected: u64, actual: u64 },
    #[error("storage I/O failed for {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    /// The event log holds a record that an interrupted append cannot explain.
    /// Nothing is appended to such a log; `issue` locates the damaged record.
    #[error("event log {path} of session {session} is damaged: {issue}")]
    CorruptJournal { session: SessionId, path: PathBuf, issue: JournalIssue },
    /// Another holder has the session locked; see [`SessionStore::lock`].
    #[error("session {session} is in use by {holder}")]
    Locked { session: SessionId, holder: LockHolder },
    /// The store does not implement an optional operation.
    #[error("this session store does not support {operation}")]
    Unsupported { operation: &'static str },
    #[error("storage serialization failed: {0}")]
    Serialization(#[from] serde_json::Error),
    #[error("storage task failed: {0}")]
    Task(String),
}

impl StoreError {
    pub(crate) fn io(path: impl Into<PathBuf>, source: std::io::Error) -> Self {
        Self::Io { path: path.into(), source }
    }
}

#[derive(Clone, Debug)]
pub struct SessionSummary {
    pub id: SessionId,
    pub title: String,
    pub status: SessionStatus,
    pub updated_at: DateTime<Utc>,
    pub message_count: usize,
    /// Set for sessions spawned by a sub-agent delegation.
    pub parent_id: Option<SessionId>,
    /// The directory the session works in, so callers can pick a workspace's
    /// sessions without loading any of them.
    pub workspace: PathBuf,
}

impl From<&Session> for SessionSummary {
    fn from(session: &Session) -> Self {
        Self {
            id: session.id,
            title: session.title.clone(),
            status: session.status,
            updated_at: session.updated_at,
            message_count: session.messages.len(),
            parent_id: session.parent_id,
            workspace: session.workspace.clone(),
        }
    }
}

#[async_trait]
pub trait SessionStore: Send + Sync + 'static {
    async fn save(&self, session: &Session) -> Result<(), StoreError>;
    async fn append(&self, event: &Event) -> Result<(), StoreError>;
    async fn load(&self, id: SessionId) -> Result<Session, StoreError>;
    async fn events(&self, id: SessionId) -> Result<Vec<Event>, StoreError>;
    async fn list(&self) -> Result<Vec<SessionSummary>, StoreError>;

    /// Claims the session for one holder until the returned guard is dropped,
    /// so that two agents, in this process or another, never run the same
    /// session at once.
    ///
    /// Fails with [`StoreError::Locked`] while someone else holds the session.
    /// The lock is advisory: `save` and `append` do not check it. Stores
    /// without locking return a guard that excludes nobody, which
    /// [`SessionGuard::is_exclusive`] reports.
    async fn lock(&self, id: SessionId) -> Result<SessionGuard, StoreError> {
        let _ = id;
        Ok(SessionGuard::unlocked())
    }

    /// Permanently removes a session: its snapshot and its event log.
    ///
    /// Fails with [`StoreError::Locked`] while the session is locked, by this
    /// caller or anyone else, and with [`StoreError::NotFound`] if it does not
    /// exist. Sessions spawned by the deleted session (its sub-agents) are
    /// separate sessions and are kept. Stores that cannot delete return
    /// [`StoreError::Unsupported`].
    async fn delete(&self, id: SessionId) -> Result<(), StoreError> {
        let _ = id;
        Err(StoreError::Unsupported { operation: "deleting sessions" })
    }
}
