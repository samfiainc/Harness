use std::path::PathBuf;

use thiserror::Error;

#[derive(Debug, Error)]
pub enum EvalError {
    #[error("I/O failed for {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("invalid JSON in {path}: {source}")]
    Json {
        path: PathBuf,
        #[source]
        source: serde_json::Error,
    },
    #[error("invalid dataset manifest: {0}")]
    InvalidDataset(String),
    #[error("invalid execution descriptor: {0}")]
    InvalidExecution(String),
    #[error("invalid attempt manifest: {0}")]
    InvalidAttempt(String),
    #[error("invalid prediction: {0}")]
    InvalidPrediction(String),
    /// A dataset record could not be turned into a runner task.
    #[error("invalid task: {0}")]
    InvalidTask(String),
    #[error("invalid artifact manifest: {0}")]
    InvalidArtifact(String),
    #[error("no valid unified diff found in model output")]
    PatchNotFound,
}

impl EvalError {
    pub(crate) fn io(path: impl Into<PathBuf>, source: std::io::Error) -> Self {
        Self::Io { path: path.into(), source }
    }

    pub(crate) fn json(path: impl Into<PathBuf>, source: serde_json::Error) -> Self {
        Self::Json { path: path.into(), source }
    }
}
