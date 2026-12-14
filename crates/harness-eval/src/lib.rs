//! Deterministic evaluation manifests, runs, verdicts, and paired comparisons.
//!
//! This crate is independent of the agent runtime. Scripts invoke executables
//! directly, run serially in manifest order, and persist their output as
//! artifacts. Reports contain no timestamps or random identifiers so identical
//! scripted inputs produce identical JSON.

#![forbid(unsafe_code)]

mod agent;
mod comparison;
mod error;
mod glob;
mod json;
mod manifest;
mod process;
mod run;
mod script;
pub mod stats;
mod suite;
mod verdict;
mod verifier;
mod workspace;

pub use agent::{
    AgentError, AgentFactory, AgentOutcome, AgentRequest, AgentStatus, EvalAgent, SharedAgent,
    TokenUsage,
};
pub use comparison::{
    ComparisonInput, ComparisonSide, ComparisonSummary, PAIRED_COMPARISON_SCHEMA_VERSION,
    PairedCase, PairedCaseSide, PairedComparisonRecord, Preference,
};
pub use error::EvalError;
pub use manifest::{
    CommandSpec, EvaluationCase, EvaluationManifest, MANIFEST_SCHEMA_VERSION, ManifestDescriptor,
    Script, ScriptStep, VerifierSpec,
};
pub use process::{CapturedText, DEFAULT_OUTPUT_LIMIT_BYTES};
pub use run::{
    ArtifactPaths, CaseReport, EvaluationRunner, RUN_REPORT_SCHEMA_VERSION, RunArtifacts,
    RunReport, RunSummary, ScriptReport, ScriptStatus, StepReport, StepStatus, VerifierOutcome,
    VerifierReport,
};
pub use script::{ReferenceScript, ScriptedToolCall, ScriptedTurn};
pub use suite::{
    SUITE_MANIFEST_FILE, SUITE_SCHEMA_VERSION, Suite, SuiteManifest, TASK_MANIFEST_FILE,
    TASK_SCHEMA_VERSION, TASKS_DIRECTORY, TaskSpec, find_program,
};
pub use verdict::{
    IndependentVerdict, IndependentVerdictReport, VERDICT_REPORT_SCHEMA_VERSION, VerdictOutcome,
};
pub use verifier::{MAX_VERIFIED_FILE_BYTES, Matcher, Verification, Verifier, VerifyContext};
pub use workspace::{
    ChangeKind, ChangedFile, DEFAULT_MAX_DIFF_BYTES, DiffSummary, PreparedWorkspace,
    WorkspaceSource,
};
