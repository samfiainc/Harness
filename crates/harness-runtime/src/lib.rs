//! Event-sourced, cancellable agent execution.

#![forbid(unsafe_code)]

mod agent;
mod error;
mod file_store;
mod isolation;
mod memory_store;
mod store;

pub use agent::{Agent, RunReport};
pub use error::RuntimeError;
pub use file_store::FileSessionStore;
pub use isolation::{
    BaseRevision, IntegrationPlan, IsolationError, OwnedPath, WorktreePlan, WriterSpec,
};
pub use memory_store::MemoryStore;
pub use store::{SessionStore, SessionSummary, StoreError};
