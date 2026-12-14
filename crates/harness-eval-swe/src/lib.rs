//! SWE-bench dataset and execution adapters.
//!
//! This crate describes evaluation work and its durable evidence. It does not
//! execute containers or agents itself; runners consume the validated
//! descriptors and attempt decisions exposed here.

#![forbid(unsafe_code)]

mod artifact;
mod attempt;
mod dataset;
mod error;
mod execution;
mod patch;

pub use artifact::{
    ARTIFACT_MANIFEST_FILE, ARTIFACT_SCHEMA_VERSION, ArtifactDescriptor, ArtifactManifest,
    ArtifactRole,
};
pub use attempt::{
    ATTEMPT_MANIFEST_FILE, ATTEMPT_SCHEMA_VERSION, AttemptAction, AttemptManifest, AttemptStatus,
    AttemptStore,
};
pub use dataset::{DATASET_SCHEMA_VERSION, DatasetManifest, SweBenchInstance};
pub use error::EvalError;
pub use execution::{CommandDescriptor, ContainerDescriptor, MountDescriptor, NetworkMode};
pub use patch::extract_patch;
