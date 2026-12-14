//! Event-sourced, cancellable agent execution.

#![forbid(unsafe_code)]

mod agent;
mod error;
mod file_store;
mod memory_store;
mod store;
mod verify;

pub use agent::{Agent, RunReport};
pub use error::RuntimeError;
pub use file_store::FileSessionStore;
pub use memory_store::MemoryStore;
pub use store::{SessionStore, SessionSummary, StoreError};
pub use verify::{
    EventHash, IssueCode, SnapshotDivergence, SnapshotField, VerificationError, VerificationIssue,
    VerificationReport, event_hash, transcript_hash, verify_session, verify_session_with_hash,
    verify_transcript, verify_transcript_with_hash,
};
