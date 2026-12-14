use std::time::Duration;

use serde_json::Value;
use thiserror::Error;

/// Errors produced by MCP configuration, transports, or the protocol.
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

    /// The server answered an HTTP request with a non-success status.
    #[error("MCP server returned HTTP {status}: {message}")]
    Http { status: u16, message: String },

    /// The HTTP request could not be delivered or its response could not be read.
    #[error("MCP transport error: {0}")]
    Transport(String),

    /// The server process or connection failed before initialization completed.
    #[error("MCP server failed to start: {reason}{}", stderr_section(.stderr))]
    Startup { reason: String, stderr: String },

    /// A tool or resource was requested from a server that is not currently connected.
    #[error("MCP server {server:?} is unavailable: {reason}")]
    ServerUnavailable { server: String, reason: String },
}

impl McpError {
    pub(crate) fn io(context: &'static str, error: std::io::Error) -> Self {
        Self::Io { context, message: error.to_string() }
    }
}

fn stderr_section(stderr: &str) -> String {
    let stderr = stderr.trim();
    if stderr.is_empty() { String::new() } else { format!("\nserver stderr:\n{stderr}") }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn startup_errors_append_stderr_only_when_present() {
        let quiet = McpError::Startup { reason: "exited".into(), stderr: "  \n".into() };
        assert_eq!(quiet.to_string(), "MCP server failed to start: exited");
        let noisy = McpError::Startup { reason: "exited".into(), stderr: "boom\n".into() };
        assert_eq!(noisy.to_string(), "MCP server failed to start: exited\nserver stderr:\nboom");
    }
}
