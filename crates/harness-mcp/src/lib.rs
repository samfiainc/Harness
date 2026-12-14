//! Asynchronous Model Context Protocol client over newline-delimited JSON-RPC.
//!
//! The client owns its transport tasks, routes concurrent responses by request ID,
//! and applies a timeout and cancellation policy to every request. Tool names are
//! namespaced before they are exposed as Harness tool specifications.

#![forbid(unsafe_code)]

mod adapter;
mod client;
mod config;
mod config_file;
mod error;
mod expand;
mod manager;
mod protocol;
mod render;
mod resources;
mod tool;
mod transport;
mod trust;

pub use adapter::McpToolAdapter;
pub use client::{INHERITED_ENV_VARS, McpClient, RequestOptions, inherited_environment};
pub use config::{McpConfig, PROTOCOL_VERSION, SUPPORTED_PROTOCOL_VERSIONS};
pub use config_file::{
    ConfigIssue, ConfigScope, ConfigSource, DEFAULT_REQUEST_TIMEOUT, DEFAULT_STARTUP_TIMEOUT,
    MAX_CONFIG_FILE_BYTES, MAX_SERVER_NAME_BYTES, MAX_SERVERS_PER_FILE, McpConfigLocations,
    McpServerConfig, McpServers, McpTransportConfig, ToolFilter, load_mcp_config, parse_mcp_config,
    validate_server_name,
};
pub use error::McpError;
pub use expand::{EnvLookup, ExpandError, ProcessEnv, expand_env};
pub use manager::{
    McpManager, McpManagerOptions, McpServerState, McpServerStatus, ReconnectPolicy,
};
pub use protocol::{
    CallToolResult, ClientCapabilities, GetPromptResult, Implementation, InitializeResult,
    LogMessage, LoggingLevel, ProgressUpdate, Prompt, PromptArgument, PromptCapabilities,
    PromptMessage, ReadResourceResult, Resource, ResourceCapabilities, ResourceContents,
    ResourceTemplate, ServerCapabilities, ServerNotification, ToolCapabilities,
};
pub use render::{RenderedToolResult, render_resource, render_tool_result, truncate_text};
pub use resources::{LIST_RESOURCES_TOOL, McpListResources, McpReadResource, READ_RESOURCE_TOOL};
pub use tool::{
    MAX_TOOL_DESCRIPTION_BYTES, MAX_TOOL_NAME_BYTES, McpTool, NamespacedTool, namespaced_tool_name,
    namespaced_tool_specs, normalize_input_schema,
};
pub use trust::TrustStore;
