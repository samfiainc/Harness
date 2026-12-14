//! Event-sourced, cancellable agent execution.

#![forbid(unsafe_code)]

mod file_store;
mod memory_store;
mod store;

pub use file_store::FileSessionStore;
pub use memory_store::MemoryStore;
pub use store::{SessionStore, SessionSummary, StoreError};
