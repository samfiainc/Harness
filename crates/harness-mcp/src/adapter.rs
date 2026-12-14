//! Exposing MCP server tools through the Harness [`Tool`] trait.

use std::{path::PathBuf, sync::Arc, time::Duration};

use async_trait::async_trait;
use harness_core::ToolSpec;
use harness_tools::{Tool, ToolContext, ToolError, ToolOutput};
use serde_json::{Map, Value};

use crate::{
    McpClient, McpError, McpTool, NamespacedTool, RequestOptions,
    render::{render_tool_result, truncate_text},
};

/// Where an adapter finds the connection to call through. A manager-owned server hands out
/// whichever client is current, so adapters keep working across reconnects.
pub(crate) trait ClientSource: Send + Sync + 'static {
    fn client(&self) -> Result<Arc<McpClient>, McpError>;
}

impl ClientSource for Arc<McpClient> {
    fn client(&self) -> Result<Arc<McpClient>, McpError> {
        Ok(self.clone())
    }
}

/// One MCP server tool presented as a Harness tool named `mcp__<server>__<tool>`.
///
/// * The input schema is passed through, normalized to an object schema.
/// * The call is cancelled on the server when the context's cancellation token fires, when its
///   timeout elapses, or when the returned future is dropped.
/// * Output is rendered to text bounded by [`ToolContext::max_output_bytes`], with images and
///   other binary content replaced by placeholders.
pub struct McpToolAdapter {
    spec: ToolSpec,
    server: String,
    remote_name: String,
    source: Arc<dyn ClientSource>,
    timeout: Option<Duration>,
}

impl McpToolAdapter {
    /// Adapt `tool` as served by `client`, naming it after `server`.
    #[must_use]
    pub fn new(server: &str, tool: &McpTool, client: Arc<McpClient>) -> Self {
        Self::from_namespaced(
            server,
            NamespacedTool { spec: tool.spec(server), remote_name: tool.name.clone() },
            client,
        )
    }

    /// Adapt a tool whose model-facing name was already assigned, for example by
    /// [`namespaced_tool_specs`](crate::namespaced_tool_specs), which also resolves collisions.
    #[must_use]
    pub fn from_namespaced(server: &str, tool: NamespacedTool, client: Arc<McpClient>) -> Self {
        Self::from_source(server, tool, Arc::new(client), None)
    }

    pub(crate) fn from_source(
        server: &str,
        tool: NamespacedTool,
        source: Arc<dyn ClientSource>,
        timeout: Option<Duration>,
    ) -> Self {
        Self {
            spec: tool.spec,
            server: server.to_owned(),
            remote_name: tool.remote_name,
            source,
            timeout,
        }
    }

    /// Limit each call to `timeout`, in addition to the limit in the [`ToolContext`].
    #[must_use]
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }

    /// The configured name of the server this tool belongs to.
    #[must_use]
    pub fn server(&self) -> &str {
        &self.server
    }

    /// The tool's name on the server, before namespacing.
    #[must_use]
    pub fn remote_name(&self) -> &str {
        &self.remote_name
    }
}

#[async_trait]
impl Tool for McpToolAdapter {
    fn spec(&self) -> ToolSpec {
        self.spec.clone()
    }

    async fn execute(
        &self,
        arguments: Value,
        context: &ToolContext,
    ) -> Result<ToolOutput, ToolError> {
        let name = &self.spec.name;
        let arguments = match arguments {
            Value::Null => Value::Object(Map::new()),
            object @ Value::Object(_) => object,
            _ => return Err(ToolError::invalid(name, "arguments must be a JSON object")),
        };
        let client = self
            .source
            .client()
            .map_err(|error| tool_error(name, &error, context.max_output_bytes))?;
        let timeout = self.timeout.map_or(context.timeout, |limit| limit.min(context.timeout));
        let options =
            RequestOptions::cancellable(context.cancellation.clone()).with_timeout(timeout);
        let result = client
            .call_tool_with(&self.remote_name, arguments, options)
            .await
            .map_err(|error| tool_error(name, &error, context.max_output_bytes))?;

        let rendered = render_tool_result(&result, context.max_output_bytes);
        if rendered.is_error {
            return Err(failure(name, &rendered.text));
        }
        let mut structured = rendered.structured;
        structured["server"] = Value::String(self.server.clone());
        structured["tool"] = Value::String(self.remote_name.clone());
        Ok(ToolOutput::text(rendered.text)
            .with_structured(structured)
            .truncated(rendered.truncated))
    }
}

/// Report a failure that has no dedicated [`ToolError`] variant.
///
/// `ToolError` has no general "the tool failed" case, so these surface as an I/O failure whose
/// path is the tool name: `I/O failed for mcp__server__tool: <message>`. This is the single
/// place to change if `harness-tools` gains a more specific variant.
pub(crate) fn failure(tool: &str, message: &str) -> ToolError {
    ToolError::Io { path: PathBuf::from(tool), source: std::io::Error::other(message.to_owned()) }
}

/// Map a protocol failure onto the closest [`ToolError`], keeping the message bounded.
pub(crate) fn tool_error(tool: &str, error: &McpError, max_bytes: usize) -> ToolError {
    match error {
        McpError::Cancelled => ToolError::Cancelled,
        // Whole seconds, rounded up so a sub-second limit does not read as "0 seconds".
        McpError::Timeout(limit) => {
            ToolError::Timeout(limit.as_secs() + u64::from(limit.subsec_nanos() > 0))
        }
        // -32602 is JSON-RPC "invalid params": the model can fix its arguments and retry.
        McpError::Rpc { code: -32602, message, .. } => {
            ToolError::invalid(tool, truncate_text(message.clone(), max_bytes).0)
        }
        other => failure(tool, &truncate_text(other.to_string(), max_bytes).0),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn protocol_errors_map_to_the_closest_tool_error() {
        assert!(matches!(tool_error("t", &McpError::Cancelled, 100), ToolError::Cancelled));
        assert!(matches!(
            tool_error("t", &McpError::Timeout(Duration::from_millis(1500)), 100),
            ToolError::Timeout(2)
        ));
        assert!(matches!(
            tool_error("t", &McpError::Timeout(Duration::from_secs(30)), 100),
            ToolError::Timeout(30)
        ));
        let invalid = McpError::Rpc { code: -32602, message: "missing `path`".into(), data: None };
        assert_eq!(
            tool_error("mcp__s__t", &invalid, 100).to_string(),
            "invalid arguments for mcp__s__t: missing `path`"
        );
        let closed = tool_error("mcp__s__t", &McpError::Closed("server exited".into()), 100);
        assert_eq!(
            closed.to_string(),
            "I/O failed for mcp__s__t: MCP connection closed: server exited"
        );
        let long = McpError::Protocol("x".repeat(10_000));
        assert!(tool_error("t", &long, 256).to_string().len() < 300);
    }
}
