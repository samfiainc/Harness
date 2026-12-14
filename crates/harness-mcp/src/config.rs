use std::time::Duration;

use crate::{ClientCapabilities, McpError};

/// The MCP revision this client asks for during initialization.
pub const PROTOCOL_VERSION: &str = "2025-06-18";

/// Revisions this client can talk to. A server may answer `initialize` with any of them.
pub const SUPPORTED_PROTOCOL_VERSIONS: &[&str] = &["2025-06-18", "2025-03-26", "2024-11-05"];

/// Limits and identity information for one MCP connection.
#[derive(Clone, Debug)]
pub struct McpConfig {
    pub protocol_version: String,
    pub client_name: String,
    pub client_version: String,
    pub capabilities: ClientCapabilities,
    /// Default budget for each request; individual requests may override it.
    pub request_timeout: Duration,
    /// Maximum JSON payload size in either direction, excluding the line ending.
    pub max_message_bytes: usize,
    /// Maximum number of complete outbound messages waiting for the transport.
    pub outbound_queue_capacity: usize,
    /// Maximum number of received messages waiting to be routed. When it is full the transport
    /// stops reading, which pushes back on a server that floods the connection.
    pub inbound_queue_capacity: usize,
    /// Number of server notifications retained for each subscriber.
    pub notification_capacity: usize,
    /// Maximum aggregate number of tools accepted across all list pages.
    pub max_tools: usize,
    /// Maximum aggregate number of resources, templates or prompts accepted from one listing.
    pub max_list_items: usize,
    /// Maximum number of pages accepted for one list operation.
    pub max_list_pages: usize,
    /// How many of the most recent stderr bytes of a spawned server are kept for diagnostics.
    pub max_stderr_bytes: usize,
    /// How long a spawned server gets to exit after its stdin is closed before it is killed.
    pub shutdown_grace: Duration,
    /// Whether the Streamable HTTP transport opens the optional GET stream that carries
    /// server-initiated notifications such as `notifications/tools/list_changed`.
    pub http_event_stream: bool,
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
            inbound_queue_capacity: 64,
            notification_capacity: 64,
            max_tools: 1_024,
            max_list_items: 10_000,
            max_list_pages: 100,
            max_stderr_bytes: 64 * 1024,
            shutdown_grace: Duration::from_secs(2),
            http_event_stream: true,
        }
    }
}

impl McpConfig {
    pub(crate) fn validate(&self) -> Result<(), McpError> {
        let positive = [
            ("request_timeout", !self.request_timeout.is_zero()),
            ("max_message_bytes", self.max_message_bytes > 0),
            ("outbound_queue_capacity", self.outbound_queue_capacity > 0),
            ("inbound_queue_capacity", self.inbound_queue_capacity > 0),
            ("notification_capacity", self.notification_capacity > 0),
            ("max_list_pages", self.max_list_pages > 0),
        ];
        if self.protocol_version.is_empty() {
            return Err(McpError::Configuration("protocol_version cannot be empty".into()));
        }
        if self.client_name.is_empty() {
            return Err(McpError::Configuration("client_name cannot be empty".into()));
        }
        match positive.iter().find(|(_, valid)| !valid) {
            Some((field, _)) => Err(McpError::Configuration(format!("{field} must be positive"))),
            None => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_valid_and_request_a_supported_revision() {
        let config = McpConfig::default();
        config.validate().unwrap();
        assert!(SUPPORTED_PROTOCOL_VERSIONS.contains(&config.protocol_version.as_str()));
    }

    #[test]
    fn zero_limits_are_rejected_by_name() {
        for (field, config) in [
            ("max_message_bytes", McpConfig { max_message_bytes: 0, ..McpConfig::default() }),
            (
                "request_timeout",
                McpConfig { request_timeout: Duration::ZERO, ..McpConfig::default() },
            ),
            (
                "inbound_queue_capacity",
                McpConfig { inbound_queue_capacity: 0, ..McpConfig::default() },
            ),
            ("max_list_pages", McpConfig { max_list_pages: 0, ..McpConfig::default() }),
        ] {
            assert!(
                matches!(config.validate(), Err(McpError::Configuration(m)) if m.contains(field))
            );
        }
        let unnamed = McpConfig { client_name: String::new(), ..McpConfig::default() };
        assert!(unnamed.validate().is_err());
    }
}
