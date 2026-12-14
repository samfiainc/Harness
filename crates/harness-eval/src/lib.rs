//! Deterministic evaluation manifests, runs, verdicts, and paired comparisons.
//!
//! This crate is independent of the agent runtime. Scripts invoke executables
//! directly, run serially in manifest order, and persist their output as
//! artifacts. Reports contain no timestamps or random identifiers so identical
//! scripted inputs produce identical JSON.

#![forbid(unsafe_code)]

mod agent;
mod comparison;
mod entry;
mod error;
mod glob;
mod json;
mod manifest;
mod process;
mod process_agent;
mod report;
mod results;
mod run;
mod runner;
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
    ComparisonInput, ComparisonSide, ComparisonSummary, DEFAULT_ALPHA,
    PAIRED_COMPARISON_SCHEMA_VERSION, PairedCase, PairedCaseSide, PairedComparisonRecord,
    Preference, RESULTS_COMPARISON_SCHEMA_VERSION, ResultsComparison, Significance, TaskComparison,
    compare_results, compare_results_at,
};
pub use entry::{
    COMPARISON_FILE, COMPARISON_REPORT_FILE, ComparisonOutput, compare_runs, rewrite_report,
};
pub use error::EvalError;
pub use manifest::{
    CommandSpec, EvaluationCase, EvaluationManifest, MANIFEST_SCHEMA_VERSION, ManifestDescriptor,
    Script, ScriptStep, VerifierSpec,
};
pub use process::{CapturedText, DEFAULT_OUTPUT_LIMIT_BYTES};
pub use process_agent::ProcessAgent;
pub use report::{render_comparison, render_report};
pub use results::{
    ATTEMPT_RESULT_FILE, ATTEMPT_RESULT_SCHEMA_VERSION, AgentRecord, AttemptResult,
    FINAL_DIFF_FILE, Outcome, REPORT_FILE, RESPONSE_FILE, RESULTS_FILE, ResultsSummary,
    SUITE_RESULTS_SCHEMA_VERSION, SuiteResults, TaskResults, Timings, attempt_directory,
};
pub use run::{
    ArtifactPaths, CaseReport, EvaluationRunner, RUN_REPORT_SCHEMA_VERSION, RunArtifacts,
    RunReport, RunSummary, ScriptReport, ScriptStatus, StepReport, StepStatus, VerifierOutcome,
    VerifierReport,
};
pub use runner::{
    AttemptProgress, KeepWorkspaces, MAX_STORED_RESPONSE_BYTES, ProgressCallback, RunConfig,
    RunOutput, run_suite,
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
