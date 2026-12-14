//! Evaluation infrastructure for Harness.
//!
//! Two layers live here, both independent of the agent runtime:
//!
//! * **Agent task suites** (the main one). A [`Suite`] of [`TaskSpec`]s is
//!   run by [`run_suite`] against an [`EvalAgent`]: N attempts per task with
//!   bounded parallelism, an isolated workspace and a deadline per attempt,
//!   resumable runs, and durable per-attempt artifacts. [`Verifier`]s decide
//!   success after the agent has finished. Results aggregate into
//!   [`SuiteResults`] (`results.json`) and [`render_report`] (`REPORT.md`),
//!   and [`compare_results`] compares two runs pairwise.
//! * **Scripted command evaluations** (the original one):
//!   [`EvaluationManifest`] and [`EvaluationRunner`] run fixed command
//!   scripts serially, and [`PairedComparisonRecord`] pairs independently
//!   written verdicts. Those reports contain no timestamps or random
//!   identifiers, so identical inputs produce identical JSON.
//!
//! The crate measures; it does not ship measurements. See the README for how
//! to connect an agent and what the numbers do and do not mean.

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
