use std::{io, path::PathBuf, time::Duration};

use serde_json::Value;
use thiserror::Error;

use crate::FramingError;

#[derive(Debug, Error)]
pub enum LspError {
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error(transparent)]
    Framing(#[from] FramingError),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error("LSP server returned error {code}: {message}")]
    Server { code: i64, message: String, data: Option<Value> },
    #[error("LSP request {method} timed out after {timeout:?}")]
    Timeout { method: String, timeout: Duration },
    #[error("LSP request {method} was cancelled")]
    Cancelled { method: String },
    #[error("LSP transport stopped: {0}")]
    Transport(String),
    #[error("LSP protocol error: {0}")]
    Protocol(String),
    #[error("LSP client is not initialized")]
    NotInitialized,
    #[error("invalid LSP client state: {0}")]
    InvalidState(&'static str),
    #[error("invalid LSP client options: {0}")]
    InvalidOptions(&'static str),
    #[error("{0}")]
    Config(String),
    #[error("the language server does not support {method}")]
    Unsupported { method: String },
    #[error("language server unavailable: {0}")]
    Unavailable(String),
    #[error("path is outside the workspace: {0}")]
    OutsideWorkspace(PathBuf),
    #[error("cannot use {path}: {reason}")]
    File { path: PathBuf, reason: String },
    #[error("invalid position: {0}")]
    InvalidPosition(String),
    #[error("document is not open: {0}")]
    DocumentNotOpen(String),
    #[error("workspace root is not an absolute file path: {0}")]
    InvalidWorkspaceRoot(PathBuf),
}
