//! Event-sourced, cancellable agent execution.

#![forbid(unsafe_code)]

mod agent;
mod error;
mod file_store;
mod journal;
mod memory_store;
mod store;

pub use agent::{Agent, RunReport};
pub use error::RuntimeError;
pub use file_store::FileSessionStore;
pub use journal::{JournalIssue, JournalRead, read_journal};
pub use memory_store::MemoryStore;
pub use store::{SessionStore, SessionSummary, StoreError};
