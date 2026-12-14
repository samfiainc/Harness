use std::collections::BTreeSet;

use harness_core::ToolSpec;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::{McpError, config_file::hex, validate_server_name};

const NAME_PREFIX: &str = "mcp__";
const NAME_SEPARATOR: &str = "__";
const HASH_SUFFIX_HEX_DIGITS: usize = 8;

/// Longest tool name exposed to a model; the strictest limit among supported providers.
pub const MAX_TOOL_NAME_BYTES: usize = 64;
/// Longest tool description passed through to a model. Longer ones are truncated.
pub const MAX_TOOL_DESCRIPTION_BYTES: usize = 8 * 1024;

/// A tool advertised by an MCP server.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpTool {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// The schema exactly as the server sent it; see [`normalize_input_schema`].
    #[serde(default)]
    pub input_schema: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_schema: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub annotations: Option<Value>,
}

impl McpTool {
    /// The Harness specification for this tool when it is served by `server`.
    #[must_use]
    pub fn spec(&self, server: &str) -> ToolSpec {
        let description = self.description.as_deref().or(self.title.as_deref()).unwrap_or_default();
        ToolSpec {
            name: namespaced_tool_name(server, &self.name),
            description: truncate_description(description),
            input_schema: normalize_input_schema(&self.input_schema),
        }
    }
}

/// A Harness tool specification paired with its original server-side name.
#[derive(Clone, Debug, PartialEq)]
pub struct NamespacedTool {
    pub spec: ToolSpec,
    pub remote_name: String,
}

/// Make a tool's input schema acceptable to model providers, which require an object schema.
///
/// A schema that already declares `"type": "object"` passes through untouched. An object schema
/// that merely omits `type` gets it added. Anything else (missing, `null`, a boolean, a
/// non-object type) becomes `{"type": "object"}`, which accepts any arguments.
#[must_use]
pub fn normalize_input_schema(schema: &Value) -> Value {
    match schema {
        Value::Object(object) => match object.get("type") {
            Some(Value::String(kind)) if kind == "object" => schema.clone(),
            None => {
                let mut object = object.clone();
                object.insert("type".to_owned(), json!("object"));
                Value::Object(object)
            }
            Some(_) => json!({ "type": "object" }),
        },
        _ => json!({ "type": "object" }),
    }
}

/// The model-facing name of `tool` on `server`: `mcp__<server>__<tool>`.
///
/// Characters outside `[a-zA-Z0-9_-]` become `_`. When that substitution changed the name, or
/// the result would exceed [`MAX_TOOL_NAME_BYTES`], the name is cut short and ends in `_` plus
/// eight hex digits of a hash of the original server and tool names. The result depends only on
/// its inputs, so it is stable across runs and independent of the order tools are listed in.
#[must_use]
pub fn namespaced_tool_name(server: &str, tool: &str) -> String {
    let clean = |name: &str| !name.is_empty() && sanitize(name) == name;
    let plain = format!("{NAME_PREFIX}{server}{NAME_SEPARATOR}{tool}");
    if clean(server) && clean(tool) && plain.len() <= MAX_TOOL_NAME_BYTES {
        plain
    } else {
        hashed_tool_name(server, tool, 0)
    }
}

/// `salt` selects an alternative hash for the rare case where the hashed form is itself taken.
fn hashed_tool_name(server: &str, tool: &str, salt: u32) -> String {
    let mut hasher = Sha256::new();
    hasher.update(server.as_bytes());
    hasher.update(b"\0");
    hasher.update(tool.as_bytes());
    if salt > 0 {
        hasher.update(b"\0");
        hasher.update(salt.to_be_bytes());
    }
    let digest = hex(&hasher.finalize());
    let suffix = &digest[..HASH_SUFFIX_HEX_DIGITS];
    let mut name = format!("{NAME_PREFIX}{}{NAME_SEPARATOR}{}", sanitize(server), sanitize(tool));
    // The sanitized name is pure ASCII, so any byte index is a character boundary.
    name.truncate(MAX_TOOL_NAME_BYTES - HASH_SUFFIX_HEX_DIGITS - 1);
    name.push('_');
    name.push_str(suffix);
    name
}

fn sanitize(name: &str) -> String {
    name.chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || matches!(character, '_' | '-') {
                character
            } else {
                '_'
            }
        })
        .collect()
}

fn truncate_description(description: &str) -> String {
    if description.len() <= MAX_TOOL_DESCRIPTION_BYTES {
        return description.to_owned();
    }
    let mut end = MAX_TOOL_DESCRIPTION_BYTES - '…'.len_utf8();
    while !description.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &description[..end])
}

/// Convert a server's tools into collision-free, provider-compatible Harness specifications.
///
/// If two tools would still share a name after sanitization, the later one receives the hashed
/// form. A tool that cannot be given a unique name (the server listed the same name twice) is an
/// error.
pub fn namespaced_tool_specs(
    server: &str,
    tools: &[McpTool],
) -> Result<Vec<NamespacedTool>, McpError> {
    validate_server_name(server).map_err(|error| match error {
        McpError::Configuration(message) => McpError::InvalidToolName(message),
        other => other,
    })?;
    let mut remote_names = BTreeSet::new();
    let mut taken = BTreeSet::new();
    tools
        .iter()
        .map(|tool| {
            if !remote_names.insert(tool.name.as_str()) {
                return Err(McpError::InvalidToolName(format!(
                    "server {server:?} lists tool {:?} more than once",
                    tool.name
                )));
            }
            let mut spec = tool.spec(server);
            let mut salt = 0;
            while taken.contains(&spec.name) {
                spec.name = hashed_tool_name(server, &tool.name, salt);
                salt += 1;
            }
            taken.insert(spec.name.clone());
            Ok(NamespacedTool { spec, remote_name: tool.name.clone() })
        })
        .collect()
}

#[cfg(test)]
mod tests {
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

    fn valid(name: &str) -> bool {
        name.len() <= MAX_TOOL_NAME_BYTES
            && name.bytes().all(|byte| byte.is_ascii_alphanumeric() || b"_-".contains(&byte))
    }

    #[test]
    fn plain_names_are_namespaced_without_decoration() {
        assert_eq!(namespaced_tool_name("filesystem", "read_file"), "mcp__filesystem__read_file");
        assert_eq!(namespaced_tool_name("git-hub", "list-PRs_2"), "mcp__git-hub__list-PRs_2");
        let specs = namespaced_tool_specs("filesystem", &[tool("read_file")]).unwrap();
        assert_eq!(specs[0].spec.name, "mcp__filesystem__read_file");
        assert_eq!(specs[0].remote_name, "read_file");
        assert_eq!(specs[0].spec.description, "Read a file");
    }

    #[test]
    fn unsupported_characters_are_replaced_and_disambiguated_by_a_stable_hash() {
        let dotted = namespaced_tool_name("srv", "files.read");
        let slashed = namespaced_tool_name("srv", "files/read");
        assert!(dotted.starts_with("mcp__srv__files_read_"), "{dotted}");
        assert!(slashed.starts_with("mcp__srv__files_read_"), "{slashed}");
        assert_ne!(dotted, slashed);
        assert_ne!(dotted, namespaced_tool_name("srv", "files_read"));
        assert_eq!(dotted, namespaced_tool_name("srv", "files.read"));
        assert_ne!(dotted, namespaced_tool_name("other", "files.read"));
        for name in [
            &dotted,
            &slashed,
            &namespaced_tool_name("srv", "héllo ✓"),
            &namespaced_tool_name("srv", ""),
        ] {
            assert!(valid(name), "{name}");
        }
    }

    #[test]
    fn long_names_are_bounded_with_a_hash_suffix() {
        let exact = "t".repeat(MAX_TOOL_NAME_BYTES - "mcp__srv__".len());
        assert_eq!(namespaced_tool_name("srv", &exact).len(), MAX_TOOL_NAME_BYTES);
        assert!(namespaced_tool_name("srv", &exact).ends_with("tttt"));

        let long_a = format!("{}a", "t".repeat(100));
        let long_b = format!("{}b", "t".repeat(100));
        let (name_a, name_b) =
            (namespaced_tool_name("srv", &long_a), namespaced_tool_name("srv", &long_b));
        assert_eq!(name_a.len(), MAX_TOOL_NAME_BYTES);
        assert!(valid(&name_a) && valid(&name_b));
        assert_ne!(name_a, name_b);
        assert_eq!(name_a, namespaced_tool_name("srv", &long_a));
    }

    #[test]
    fn listings_never_contain_duplicate_names() {
        let hashed = namespaced_tool_name("srv", "a.b");
        // A server that advertises a tool literally named like another tool's hashed form.
        let remote = hashed.strip_prefix("mcp__srv__").unwrap();
        let specs =
            namespaced_tool_specs("srv", &[tool(remote), tool("a.b"), tool("a_b")]).unwrap();
        let names: BTreeSet<&str> = specs.iter().map(|tool| tool.spec.name.as_str()).collect();
        assert_eq!(names.len(), 3);
        assert!(specs.iter().all(|tool| valid(&tool.spec.name)));

        let error = namespaced_tool_specs("srv", &[tool("same"), tool("same")]).unwrap_err();
        assert!(matches!(error, McpError::InvalidToolName(message) if message.contains("same")));
        assert!(namespaced_tool_specs("bad namespace", &[tool("read_file")]).is_err());
        assert!(namespaced_tool_specs("a__b", &[tool("read_file")]).is_err());
    }

    #[test]
    fn schemas_are_normalized_to_object_schemas() {
        let passthrough = json!({
            "type": "object",
            "properties": { "path": { "type": "string" } },
            "required": ["path"],
            "additionalProperties": false
        });
        assert_eq!(normalize_input_schema(&passthrough), passthrough);
        assert_eq!(
            normalize_input_schema(&json!({ "properties": { "q": {} } })),
            json!({ "type": "object", "properties": { "q": {} } })
        );
        for invalid in [
            Value::Null,
            json!(true),
            json!("object"),
            json!([]),
            json!({ "type": "string" }),
            json!({ "type": ["object", "null"] }),
        ] {
            assert_eq!(normalize_input_schema(&invalid), json!({ "type": "object" }), "{invalid}");
        }
        let missing: McpTool = serde_json::from_value(json!({ "name": "bare" })).unwrap();
        assert_eq!(missing.spec("srv").input_schema, json!({ "type": "object" }));
    }

    #[test]
    fn descriptions_fall_back_to_the_title_and_are_bounded() {
        let titled = McpTool { description: None, title: Some("Title".into()), ..tool("t") };
        assert_eq!(titled.spec("srv").description, "Title");
        let untitled = McpTool { description: None, ..tool("t") };
        assert_eq!(untitled.spec("srv").description, "");
        let huge =
            McpTool { description: Some("é".repeat(MAX_TOOL_DESCRIPTION_BYTES)), ..tool("t") };
        let description = huge.spec("srv").description;
        assert!(description.len() <= MAX_TOOL_DESCRIPTION_BYTES);
        assert!(description.ends_with('…'));
    }
}
