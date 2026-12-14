use std::time::Duration;

use crate::{ClientCapabilities, McpError};

/// The MCP revision used by this client during initialization.
pub const PROTOCOL_VERSION: &str = "2025-06-18";

/// Limits and identity information for an MCP connection.
#[derive(Clone, Debug)]
pub struct McpConfig {
    pub protocol_version: String,
    pub client_name: String,
    pub client_version: String,
    pub capabilities: ClientCapabilities,
    pub request_timeout: Duration,
    /// Maximum JSON payload size in either direction, excluding the line ending.
    pub max_message_bytes: usize,
    /// Maximum number of complete outbound messages waiting for the transport.
    pub outbound_queue_capacity: usize,
    /// Number of server notifications retained for each subscriber.
    pub notification_capacity: usize,
    /// Maximum aggregate number of tools accepted across all list pages.
    pub max_tools: usize,
    /// Maximum number of pages accepted for one tools/list operation.
    pub max_list_pages: usize,
}

impl Default for McpConfig {
    fn default() -> Self {
        Self {
            protocol_version: PROTOCOL_VERSION.into(),
            client_name: "harness".into(),
            client_version: env!("CARGO_PKG_VERSION").into(),
            capabilities: ClientCapabilities::default(),
            request_timeout: Duration::from_secs(30),
            max_message_bytes: 4 * 1024 * 1024,
            outbound_queue_capacity: 32,
            notification_capacity: 64,
            max_tools: 1_024,
            max_list_pages: 100,
        }
    }
}

impl McpConfig {
    pub(crate) fn validate(&self) -> Result<(), McpError> {
        if self.protocol_version.is_empty() {
            return Err(McpError::Configuration("protocol_version cannot be empty".into()));
        }
        if self.client_name.is_empty() {
            return Err(McpError::Configuration("client_name cannot be empty".into()));
        }
        if self.request_timeout.is_zero() {
            return Err(McpError::Configuration("request_timeout must be positive".into()));
        }
        if self.max_message_bytes == 0 {
            return Err(McpError::Configuration("max_message_bytes must be positive".into()));
        }
        if self.outbound_queue_capacity == 0 {
            return Err(McpError::Configuration("outbound_queue_capacity must be positive".into()));
        }
        if self.notification_capacity == 0 {
            return Err(McpError::Configuration("notification_capacity must be positive".into()));
        }
        if self.max_list_pages == 0 {
            return Err(McpError::Configuration("max_list_pages must be positive".into()));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zero_limits_are_rejected() {
        let config = McpConfig { max_message_bytes: 0, ..McpConfig::default() };
        assert!(matches!(config.validate(), Err(McpError::Configuration(_))));
    }
}
