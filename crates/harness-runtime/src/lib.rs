//! Event-sourced, cancellable agent execution.

#![forbid(unsafe_code)]

mod agent;
mod approval;
mod context;
mod error;
mod export;
mod file_store;
mod fork;
mod hooks;
mod isolation;
mod journal;
mod memory_store;
mod migration;
mod permission;
mod policy;
mod prompt;
mod recovery;
mod replay;
mod scheduler;
mod session_index;
mod session_lock;
mod steering;
mod store;
mod subagent;
mod verify;

pub use agent::{Agent, RunOptions, RunReport};
pub use approval::{
    ApprovalAuditEvent, ApprovalAuditId, ApprovalAuditKind, ApprovalDecision, ApprovalError,
    ApprovalId, ApprovalRecord, ApprovalRejection, ApprovalScope, ApprovalStore, EffectFingerprint,
};
pub use context::{COMPACTION_METADATA_KEY, ContextSettings, context_view, is_compaction_marker};
pub use error::RuntimeError;
pub use export::{
    ArtifactReference, DEFAULT_MAX_INLINE_BYTES, ExportArtifact, ExportError, ExportOptions,
    NoRedaction, SecretRedactor, TRANSCRIPT_SCHEMA_VERSION, TranscriptExport, export_json,
    export_markdown,
};
pub use file_store::{FileSessionStore, FileStoreOptions};
pub use fork::{ForkedSession, fork_session};
pub use hooks::{PromptGate, RunHooks, ToolGate};
pub use isolation::{
    BaseRevision, IntegrationPlan, IsolationError, OwnedPath, WorktreePlan, WriterSpec,
    create_writer_worktree, plan_git_integration,
};
pub use journal::{JournalIssue, JournalRead, read_journal, read_journal_records};
pub use memory_store::MemoryStore;
pub use migration::{
    CURRENT_SCHEMA_VERSION, LEGACY_SCHEMA_VERSION, MigrationError, MigrationReport, VersionError,
    detect_schema_version, migrate_events_file, migrate_session_file,
};
pub use permission::{
    ApprovalHandler, ApprovalRequest, ApprovalResponse, CommandClassifier, CommandSafety,
    PermissionError, PermissionMode, PermissionOutcome, PermissionRule, Permissions, RuleAction,
    call_subject, standard_command_classifier, touched_paths,
};
pub use policy::{
    ArgvMatcher, CommandEffect, EffectMatcher, EffectRequest, NetworkEffect, NetworkMatcher,
    PathAccess, PathEffect, PathMatcher, Policy, PolicyDecision, PolicyError, PolicyRule,
};
pub use prompt::{MAX_SECTION_BYTES, PromptContext, build_system_prompt};
pub use recovery::{
    PendingApproval, RECOVERY_MARKER_VERSION, RecoveryAction, RecoveryError, RecoveryMarker,
    RecoveryMarkerStore, RecoveryPlan,
};
pub use replay::{
    InterruptionKind, RecoveredStream, Recovery, Replay, ReplayError, ReplayWarning, replay,
    replay_json,
};
pub use scheduler::{
    AttemptId, FailurePolicy, GraphError, SchedulerLimits, SchedulerReport, TaskContext,
    TaskFailure, TaskId, TaskOutcome, TaskScheduler, TaskSpec,
};
pub use session_lock::{LockHolder, LockTiming, SessionGuard};
pub use steering::Steering;
pub use store::{SessionStore, SessionSummary, StoreError};
pub use subagent::{SubagentType, TASK_TOOL, TaskTool, ToolAccess, builtin_subagents};
pub use verify::{
    EventHash, IssueCode, SnapshotDivergence, SnapshotField, VerificationError, VerificationIssue,
    VerificationReport, event_hash, transcript_hash, verify_session, verify_session_with_hash,
    verify_transcript, verify_transcript_with_hash,
};
