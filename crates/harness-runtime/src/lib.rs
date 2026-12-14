//! Event-sourced, cancellable agent execution.

#![forbid(unsafe_code)]

mod agent;
mod error;
mod file_store;
mod journal;
mod isolation;
mod memory_store;
mod scheduler;
mod recovery;
mod store;

pub use agent::{Agent, RunReport};
pub use error::RuntimeError;
pub use file_store::FileSessionStore;
pub use journal::{JournalIssue, JournalRead, read_journal};
pub use isolation::{
    BaseRevision, IntegrationPlan, IsolationError, OwnedPath, WorktreePlan, WriterSpec,
    create_writer_worktree, plan_git_integration,
};
pub use memory_store::MemoryStore;
pub use scheduler::{
    AttemptId, FailurePolicy, GraphError, SchedulerLimits, SchedulerReport, TaskContext,
    TaskFailure, TaskId, TaskOutcome, TaskScheduler, TaskSpec,
pub use recovery::{
    PendingApproval, RECOVERY_MARKER_VERSION, RecoveryAction, RecoveryError, RecoveryMarker,
    RecoveryMarkerStore, RecoveryPlan,
};
pub use store::{SessionStore, SessionSummary, StoreError};
