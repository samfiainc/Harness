//! Deterministic evaluation manifests, runs, verdicts, and paired comparisons.
//!
//! This crate is independent of the agent runtime. Scripts invoke executables
//! directly, run serially in manifest order, and persist their output as
//! artifacts. Reports contain no timestamps or random identifiers so identical
//! scripted inputs produce identical JSON.

#![forbid(unsafe_code)]

mod error;
mod json;
mod manifest;
mod run;

pub use error::EvalError;
pub use manifest::{
    CommandSpec, EvaluationCase, EvaluationManifest, ManifestDescriptor, Script, ScriptStep,
    VerifierSpec,
};
pub use run::{
    ArtifactPaths, CaseReport, EvaluationRunner, RunArtifacts, RunReport, RunSummary, ScriptReport,
    ScriptStatus, StepReport, StepStatus, VerifierOutcome, VerifierReport,
};
