use std::path::PathBuf;

use thiserror::Error;

#[derive(Debug, Error)]
pub enum ToolError {
    #[error("invalid arguments for {tool}: {message}")]
    InvalidArguments { tool: String, message: String },
    #[error("unknown tool: {0}")]
    UnknownTool(String),
    #[error("tool already registered: {0}")]
    DuplicateTool(String),
    #[error("path escapes workspace: {0}")]
    OutsideWorkspace(PathBuf),
    #[error("path is not valid UTF-8")]
    NonUtf8Path,
    #[error("I/O failed for {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("tool execution timed out after {0} seconds")]
    Timeout(u64),
    #[error("tool execution cancelled")]
    Cancelled,
    #[error("operation denied: {0}")]
    Denied(String),
    #[error("edit failed: {0}")]
    Edit(String),
    #[error("{0}")]
    Failed(String),
    #[error("checkpoint failed: {0}")]
    Checkpoint(String),
}

impl ToolError {
    #[must_use]
    pub fn invalid(tool: &str, error: impl std::fmt::Display) -> Self {
        Self::InvalidArguments { tool: tool.to_owned(), message: error.to_string() }
    }

    #[must_use]
    pub fn io(path: impl Into<PathBuf>, source: std::io::Error) -> Self {
        Self::Io { path: path.into(), source }
    }
}
