//! Meta-tools that let a model discover and read MCP resources across all servers.

use std::sync::{Arc, Weak};

use async_trait::async_trait;
use harness_core::ToolSpec;
use harness_tools::{Tool, ToolContext, ToolError, ToolOutput};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use crate::{
    McpClient, McpError,
    adapter::{failure, tool_error},
    manager::Inner,
    render::{render_resource, truncate_text},
};

pub const LIST_RESOURCES_TOOL: &str = "mcp_list_resources";
pub const READ_RESOURCE_TOOL: &str = "mcp_read_resource";

/// At most this many resources and templates are returned as structured data per call.
const MAX_STRUCTURED_ENTRIES: usize = 500;

fn manager(inner: &Weak<Inner>, tool: &str) -> Result<Arc<Inner>, ToolError> {
    inner.upgrade().ok_or_else(|| failure(tool, "the MCP manager has been shut down"))
}

/// JSON-RPC "method not found": the server does not implement this optional listing.
fn is_unsupported(error: &McpError) -> bool {
    matches!(error, McpError::Rpc { code: -32601, .. })
}

/// `mcp_list_resources`: list the resources and resource templates of connected MCP servers.
pub struct McpListResources {
    inner: Weak<Inner>,
}

impl McpListResources {
    pub(crate) fn new(inner: Weak<Inner>) -> Self {
        Self { inner }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListArguments {
    #[serde(default)]
    server: Option<String>,
}

#[async_trait]
impl Tool for McpListResources {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: LIST_RESOURCES_TOOL.into(),
            description: "List resources (files, records, documents) and resource templates \
                          offered by connected MCP servers. Read one with mcp_read_resource."
                .into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "server": {
                        "type": "string",
                        "description": "Only list this server's resources. Omit to list all servers."
                    }
                },
                "additionalProperties": false
            }),
        }
    }

    async fn execute(
        &self,
        arguments: Value,
        context: &ToolContext,
    ) -> Result<ToolOutput, ToolError> {
        let arguments = if arguments.is_null() { json!({}) } else { arguments };
        let arguments: ListArguments = serde_json::from_value(arguments)
            .map_err(|error| ToolError::invalid(LIST_RESOURCES_TOOL, error))?;
        let inner = manager(&self.inner, LIST_RESOURCES_TOOL)?;
        let mut targets: Vec<(String, Arc<McpClient>)> = Vec::new();
        match &arguments.server {
            Some(name) => {
                let client = named_client(&inner, name, LIST_RESOURCES_TOOL, context)?;
                if !client.supports_resources() {
                    return Err(failure(
                        LIST_RESOURCES_TOOL,
                        &format!("MCP server {name:?} does not offer resources"),
                    ));
                }
                targets.push((name.clone(), client));
            }
            None => {
                for slot in inner.slots() {
                    if let Some(client) = slot.ready_client().filter(|c| c.supports_resources()) {
                        targets.push((slot.name().to_owned(), client));
                    }
                }
            }
        }
        // Do not keep servers alive while waiting on them.
        drop(inner);

        let mut lines = Vec::new();
        let mut resources = Vec::new();
        let mut templates = Vec::new();
        let mut errors = Vec::new();
        let mut total = 0_usize;
        for (server, client) in targets {
            let listed = listing(&client, &context.cancellation).await;
            let (server_resources, server_templates) = match listed {
                Ok(listed) => listed,
                Err(McpError::Cancelled) => return Err(ToolError::Cancelled),
                Err(error) => {
                    lines.push(format!("{server}: could not list resources: {error}"));
                    errors.push(json!({ "server": server, "error": error.to_string() }));
                    continue;
                }
            };
            total += server_resources.len() + server_templates.len();
            for resource in server_resources {
                lines.push(describe(
                    &server,
                    &resource.uri,
                    &resource.name,
                    resource.mime_type.as_deref(),
                    resource.description.as_deref(),
                ));
                if resources.len() + templates.len() < MAX_STRUCTURED_ENTRIES {
                    resources.push(json!({
                        "server": server,
                        "uri": resource.uri,
                        "name": resource.name,
                        "mimeType": resource.mime_type,
                    }));
                }
            }
            for template in server_templates {
                lines.push(describe(
                    &server,
                    &format!("{} (template)", template.uri_template),
                    &template.name,
                    template.mime_type.as_deref(),
                    template.description.as_deref(),
                ));
                if resources.len() + templates.len() < MAX_STRUCTURED_ENTRIES {
                    templates.push(json!({
                        "server": server,
                        "uriTemplate": template.uri_template,
                        "name": template.name,
                        "mimeType": template.mime_type,
                    }));
                }
            }
        }
        if total == 0 && errors.is_empty() {
            lines.push("No MCP resources are available.".to_owned());
        }
        let (text, truncated) = truncate_text(lines.join("\n"), context.max_output_bytes);
        let listed_all = resources.len() + templates.len() == total;
        Ok(ToolOutput::text(text)
            .with_structured(json!({
                "resources": resources,
                "resourceTemplates": templates,
                "errors": errors,
                "total": total,
            }))
            .truncated(truncated || !listed_all))
    }
}

async fn listing(
    client: &McpClient,
    cancellation: &CancellationToken,
) -> Result<(Vec<crate::Resource>, Vec<crate::ResourceTemplate>), McpError> {
    let resources = client.list_resources(cancellation.clone()).await?;
    // Templates are optional; many servers with resources do not implement them.
    let templates = match client.list_resource_templates(cancellation.clone()).await {
        Ok(templates) => templates,
        Err(error) if is_unsupported(&error) => Vec::new(),
        Err(error) => return Err(error),
    };
    Ok((resources, templates))
}

fn describe(
    server: &str,
    uri: &str,
    name: &str,
    mime_type: Option<&str>,
    description: Option<&str>,
) -> String {
    let mut line = format!("{server}: {uri}");
    if !name.is_empty() {
        line.push_str(&format!(" — {name}"));
    }
    if let Some(mime_type) = mime_type {
        line.push_str(&format!(" [{mime_type}]"));
    }
    if let Some(description) = description.filter(|description| !description.is_empty()) {
        // Keep the listing one entry per line.
        let description = description.split_whitespace().collect::<Vec<_>>().join(" ");
        line.push_str(&format!(": {description}"));
    }
    line
}

fn named_client(
    inner: &Inner,
    name: &str,
    tool: &str,
    context: &ToolContext,
) -> Result<Arc<McpClient>, ToolError> {
    use crate::adapter::ClientSource;

    let Some(slot) = inner.slot(name) else {
        let known: Vec<&str> = inner.slots().map(|slot| slot.name()).collect();
        return Err(ToolError::invalid(
            tool,
            format!("unknown MCP server {name:?}; configured servers: {}", known.join(", ")),
        ));
    };
    slot.client().map_err(|error| tool_error(tool, &error, context.max_output_bytes))
}

/// `mcp_read_resource`: read one resource from a connected MCP server.
pub struct McpReadResource {
    inner: Weak<Inner>,
}

impl McpReadResource {
    pub(crate) fn new(inner: Weak<Inner>) -> Self {
        Self { inner }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadArguments {
    server: String,
    uri: String,
}

#[async_trait]
impl Tool for McpReadResource {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: READ_RESOURCE_TOOL.into(),
            description: "Read a resource from a connected MCP server by URI. Use \
                          mcp_list_resources to discover servers and URIs."
                .into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "server": { "type": "string", "description": "Name of the MCP server." },
                    "uri": { "type": "string", "description": "URI of the resource to read." }
                },
                "required": ["server", "uri"],
                "additionalProperties": false
            }),
        }
    }

    async fn execute(
        &self,
        arguments: Value,
        context: &ToolContext,
    ) -> Result<ToolOutput, ToolError> {
        let arguments: ReadArguments = serde_json::from_value(arguments)
            .map_err(|error| ToolError::invalid(READ_RESOURCE_TOOL, error))?;
        let client = {
            let inner = manager(&self.inner, READ_RESOURCE_TOOL)?;
            named_client(&inner, &arguments.server, READ_RESOURCE_TOOL, context)?
        };
        let result = client
            .read_resource(&arguments.uri, context.cancellation.clone())
            .await
            .map_err(|error| tool_error(READ_RESOURCE_TOOL, &error, context.max_output_bytes))?;
        let rendered = render_resource(&result, context.max_output_bytes);
        let mut structured = rendered.structured;
        structured["server"] = Value::String(arguments.server);
        structured["uri"] = Value::String(arguments.uri);
        Ok(ToolOutput::text(rendered.text)
            .with_structured(structured)
            .truncated(rendered.truncated))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn listing_lines_stay_on_one_line() {
        assert_eq!(
            describe(
                "docs",
                "file:///a.md",
                "a",
                Some("text/markdown"),
                Some("First\n  line\tsecond")
            ),
            "docs: file:///a.md — a [text/markdown]: First line second"
        );
        assert_eq!(describe("docs", "file:///b", "", None, Some("")), "docs: file:///b");
    }
}
