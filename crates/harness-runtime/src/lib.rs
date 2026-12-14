//! Event-sourced, cancellable agent execution.

#![forbid(unsafe_code)]

mod agent;
mod error;
mod file_store;
mod memory_store;
mod replay;
mod store;

pub use agent::{Agent, RunReport};
pub use error::RuntimeError;
pub use file_store::FileSessionStore;
pub use memory_store::MemoryStore;
pub use replay::{InterruptionKind, RecoveredStream, Recovery, Replay, ReplayError, replay};
pub use store::{SessionStore, SessionSummary, StoreError};
