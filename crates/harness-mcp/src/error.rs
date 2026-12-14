use std::time::Duration;

use serde_json::Value;
use thiserror::Error;

/// Errors produced by the MCP transport or protocol.
#[derive(Clone, Debug, Error, PartialEq)]
pub enum McpError {
    #[error("invalid MCP configuration: {0}")]
    Configuration(String),

    #[error("MCP I/O error while {context}: {message}")]
    Io { context: &'static str, message: String },

    #[error("MCP protocol error: {0}")]
    Protocol(String),

    #[error("JSON-RPC error {code}: {message}")]
    Rpc { code: i64, message: String, data: Option<Value> },

    #[error("MCP request timed out after {0:?}")]
    Timeout(Duration),

    #[error("MCP request cancelled")]
    Cancelled,

    #[error("MCP connection closed: {0}")]
    Closed(String),

    #[error("MCP message is {size} bytes, exceeding the {max}-byte limit")]
    MessageTooLarge { size: usize, max: usize },

    #[error("invalid MCP tool name: {0}")]
    InvalidToolName(String),
}

impl McpError {
    pub(crate) fn io(context: &'static str, error: std::io::Error) -> Self {
        Self::Io { context, message: error.to_string() }
    }
}
