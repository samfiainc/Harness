//! Event-sourced, cancellable agent execution.

#![forbid(unsafe_code)]

mod agent;
mod approval;
mod error;
mod export;
mod file_store;
mod journal;
mod isolation;
mod fork;
mod memory_store;
mod scheduler;
mod recovery;
mod replay;
mod policy;
mod migration;
mod store;
mod verify;

pub use agent::{Agent, RunReport};
pub use approval::{
    ApprovalAuditEvent, ApprovalAuditId, ApprovalAuditKind, ApprovalDecision, ApprovalError,
    ApprovalId, ApprovalRecord, ApprovalRejection, ApprovalScope, ApprovalStore, EffectFingerprint,
};
pub use error::RuntimeError;
pub use export::{
    ArtifactReference, DEFAULT_MAX_INLINE_BYTES, ExportArtifact, ExportError, ExportOptions,
    NoRedaction, SecretRedactor, TRANSCRIPT_SCHEMA_VERSION, TranscriptExport, export_json,
    export_markdown,
};
pub use file_store::FileSessionStore;
pub use journal::{JournalIssue, JournalRead, read_journal};
pub use isolation::{
    BaseRevision, IntegrationPlan, IsolationError, OwnedPath, WorktreePlan, WriterSpec,
    create_writer_worktree, plan_git_integration,
};
pub use fork::{ForkedSession, fork_session};
pub use memory_store::MemoryStore;
pub use scheduler::{
    AttemptId, FailurePolicy, GraphError, SchedulerLimits, SchedulerReport, TaskContext,
    TaskFailure, TaskId, TaskOutcome, TaskScheduler, TaskSpec,
pub use recovery::{
    PendingApproval, RECOVERY_MARKER_VERSION, RecoveryAction, RecoveryError, RecoveryMarker,
    RecoveryMarkerStore, RecoveryPlan,
pub use replay::{
    InterruptionKind, RecoveredStream, Recovery, Replay, ReplayError, ReplayWarning, replay,
    replay_json,
pub use policy::{
    ArgvMatcher, CommandEffect, EffectMatcher, EffectRequest, NetworkEffect, NetworkMatcher,
    PathAccess, PathEffect, PathMatcher, Policy, PolicyDecision, PolicyError, PolicyRule,
pub use migration::{
    CURRENT_SCHEMA_VERSION, LEGACY_SCHEMA_VERSION, MigrationError, MigrationReport, VersionError,
    detect_schema_version, migrate_events_file, migrate_session_file,
};
pub use store::{SessionStore, SessionSummary, StoreError};
pub use verify::{
    EventHash, IssueCode, SnapshotDivergence, SnapshotField, VerificationError, VerificationIssue,
    VerificationReport, event_hash, transcript_hash, verify_session, verify_session_with_hash,
    verify_transcript, verify_transcript_with_hash,
};
