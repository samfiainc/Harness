use harness_core::ToolSpec;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::McpError;

const NAME_PREFIX: &str = "mcp__";
const NAME_SEPARATOR: &str = "__";
const MAX_NAMESPACE_BYTES: usize = 64;
const MAX_NAMESPACED_NAME_BYTES: usize = 128;

/// A tool advertised by an MCP server.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpTool {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub input_schema: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_schema: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub annotations: Option<Value>,
}

/// A Harness tool specification paired with its original server-side name.
#[derive(Clone, Debug, PartialEq)]
pub struct NamespacedTool {
    pub spec: ToolSpec,
    pub remote_name: String,
}

/// Convert MCP tools into collision-resistant, provider-compatible Harness names.
pub fn namespaced_tool_specs(
    namespace: &str,
    tools: &[McpTool],
) -> Result<Vec<NamespacedTool>, McpError> {
    validate_namespace(namespace)?;
    tools
        .iter()
        .map(|tool| {
            let name = namespaced_name(namespace, &tool.name)?;
            Ok(NamespacedTool {
                spec: ToolSpec {
                    name,
                    description: tool.description.clone().unwrap_or_default(),
                    input_schema: tool.input_schema.clone(),
                },
                remote_name: tool.name.clone(),
            })
        })
        .collect()
}

pub(crate) fn namespaced_name(namespace: &str, remote_name: &str) -> Result<String, McpError> {
    validate_namespace(namespace)?;
    if remote_name.is_empty() {
        return Err(McpError::InvalidToolName("remote tool name cannot be empty".into()));
    }
    if !remote_name.bytes().all(|byte| byte.is_ascii_alphanumeric() || b"_-".contains(&byte)) {
        return Err(McpError::InvalidToolName(format!(
            "remote tool {remote_name:?} contains characters unsupported by model providers"
        )));
    }
    let name = format!("{NAME_PREFIX}{namespace}{NAME_SEPARATOR}{remote_name}");
    if name.len() > MAX_NAMESPACED_NAME_BYTES {
        return Err(McpError::InvalidToolName(format!(
            "namespaced tool name is {} bytes; the limit is {MAX_NAMESPACED_NAME_BYTES}",
            name.len()
        )));
    }
    Ok(name)
}

pub(crate) fn remote_name<'a>(
    namespace: &str,
    qualified_name: &'a str,
) -> Result<&'a str, McpError> {
    let prefix = format!("{NAME_PREFIX}{namespace}{NAME_SEPARATOR}");
    let remote_name = qualified_name.strip_prefix(&prefix).ok_or_else(|| {
        McpError::InvalidToolName(format!(
            "{qualified_name:?} does not belong to MCP namespace {namespace:?}"
        ))
    })?;
    namespaced_name(namespace, remote_name)?;
    Ok(remote_name)
}

fn validate_namespace(namespace: &str) -> Result<(), McpError> {
    if namespace.is_empty() || namespace.len() > MAX_NAMESPACE_BYTES {
        return Err(McpError::InvalidToolName(format!(
            "namespace must contain 1 to {MAX_NAMESPACE_BYTES} bytes"
        )));
    }
    if !namespace.bytes().all(|byte| byte.is_ascii_alphanumeric() || b"_-".contains(&byte)) {
        return Err(McpError::InvalidToolName(format!(
            "namespace {namespace:?} must contain only ASCII letters, digits, '_' or '-'"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn tool(name: &str) -> McpTool {
        McpTool {
            name: name.into(),
            title: None,
            description: Some("Read a file".into()),
            input_schema: json!({ "type": "object" }),
            output_schema: None,
            annotations: None,
        }
    }

    #[test]
    fn namespaced_specs_retain_the_remote_name() {
        let specs = namespaced_tool_specs("filesystem", &[tool("read_file")]).unwrap();
        assert_eq!(specs[0].spec.name, "mcp__filesystem__read_file");
        assert_eq!(specs[0].remote_name, "read_file");
        assert_eq!(remote_name("filesystem", &specs[0].spec.name).unwrap(), "read_file");
    }

    #[test]
    fn foreign_or_ambiguous_names_are_rejected() {
        assert!(remote_name("other", "mcp__filesystem__read_file").is_err());
        assert!(namespaced_tool_specs("bad namespace", &[tool("read_file")]).is_err());
        assert!(namespaced_tool_specs("filesystem", &[tool("read/file")]).is_err());
    }
}
