//! Asynchronous Model Context Protocol client over newline-delimited JSON-RPC.
//!
//! The client owns its transport tasks, routes concurrent responses by request ID,
//! and applies a timeout and cancellation policy to every request. Tool names are
//! namespaced before they are exposed as Harness tool specifications.

#![forbid(unsafe_code)]

mod client;
mod config;
mod error;
mod expand;
mod protocol;
mod tool;

pub use client::McpClient;
pub use config::McpConfig;
pub use error::McpError;
pub use expand::{EnvLookup, ExpandError, ProcessEnv, expand_env};
pub use protocol::{
    CallToolResult, ClientCapabilities, Implementation, InitializeResult, ServerCapabilities,
    ServerNotification, ToolCapabilities,
};
pub use tool::{McpTool, NamespacedTool, namespaced_tool_specs};
