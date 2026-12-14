//! Event-sourced, cancellable agent execution.

#![forbid(unsafe_code)]

mod agent;
mod error;
mod file_store;
mod memory_store;
mod recovery;
mod store;

pub use agent::{Agent, RunReport};
pub use error::RuntimeError;
pub use file_store::FileSessionStore;
pub use memory_store::MemoryStore;
pub use recovery::{
    PendingApproval, RECOVERY_MARKER_VERSION, RecoveryAction, RecoveryError, RecoveryMarker,
    RecoveryMarkerStore, RecoveryPlan,
};
pub use store::{SessionStore, SessionSummary, StoreError};
