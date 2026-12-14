//! Event-sourced, cancellable agent execution.

#![forbid(unsafe_code)]

mod agent;
mod approval;
mod error;
mod file_store;
mod memory_store;
mod store;

pub use agent::{Agent, RunReport};
pub use approval::{
    ApprovalAuditEvent, ApprovalAuditId, ApprovalAuditKind, ApprovalDecision, ApprovalError,
    ApprovalId, ApprovalRecord, ApprovalRejection, ApprovalScope, ApprovalStore, EffectFingerprint,
};
pub use error::RuntimeError;
pub use file_store::FileSessionStore;
pub use memory_store::MemoryStore;
pub use store::{SessionStore, SessionSummary, StoreError};
