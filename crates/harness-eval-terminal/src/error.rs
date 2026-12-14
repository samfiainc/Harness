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
    #[error("failed to parse Terminal-Bench manifest {path}: {source}")]
    Manifest {
        path: PathBuf,
        #[source]
        source: serde_yaml::Error,
    },
    #[error("invalid Terminal-Bench manifest {path}: {message}")]
    InvalidManifest { path: PathBuf, message: String },
    #[error("task directory name is not valid UTF-8: {0}")]
    NonUtf8TaskId(PathBuf),
    #[error("invalid command plan: {0}")]
    InvalidCommand(String),
    #[error("JSON serialization failed: {0}")]
    Serialization(#[from] serde_json::Error),
    #[error("attempt not found: {task_id}/{attempt_id}")]
    AttemptNotFound { task_id: String, attempt_id: String },
    #[error("invalid attempt identifier: {0}")]
    InvalidAttemptId(String),
    #[error("attempt {attempt_id} cannot perform {operation} while in {phase:?}")]
    InvalidAttemptState { attempt_id: String, operation: &'static str, phase: String },
    #[error("verifier output task failed: {0}")]
    OutputTask(String),
}

impl EvalError {
    pub(crate) fn io(path: impl Into<PathBuf>, source: std::io::Error) -> Self {
        Self::Io { path: path.into(), source }
    }
}
