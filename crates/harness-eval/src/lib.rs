//! Deterministic evaluation manifests, runs, verdicts, and paired comparisons.
//!
//! This crate is independent of the agent runtime. Scripts invoke executables
//! directly, run serially in manifest order, and persist their output as
//! artifacts. Reports contain no timestamps or random identifiers so identical
//! scripted inputs produce identical JSON.

#![forbid(unsafe_code)]

mod comparison;
mod error;
mod json;
mod manifest;
mod run;
pub mod stats;
mod verdict;

pub use comparison::{
    ComparisonInput, ComparisonSide, ComparisonSummary, PAIRED_COMPARISON_SCHEMA_VERSION,
    PairedCase, PairedCaseSide, PairedComparisonRecord, Preference,
};
pub use error::EvalError;
pub use manifest::{
    CommandSpec, EvaluationCase, EvaluationManifest, MANIFEST_SCHEMA_VERSION, ManifestDescriptor,
    Script, ScriptStep, VerifierSpec,
};
pub use run::{
    ArtifactPaths, CaseReport, EvaluationRunner, RUN_REPORT_SCHEMA_VERSION, RunArtifacts,
    RunReport, RunSummary, ScriptReport, ScriptStatus, StepReport, StepStatus, VerifierOutcome,
    VerifierReport,
};
pub use verdict::{
    IndependentVerdict, IndependentVerdictReport, VERDICT_REPORT_SCHEMA_VERSION, VerdictOutcome,
};
