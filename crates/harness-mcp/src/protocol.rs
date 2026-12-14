use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Capabilities advertised by the client. Unknown fields are retained for forwards compatibility.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ClientCapabilities {
    #[serde(flatten)]
    pub other: BTreeMap<String, Value>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ToolCapabilities {
    #[serde(default, rename = "listChanged")]
    pub list_changed: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ResourceCapabilities {
    #[serde(default)]
    pub subscribe: bool,
    #[serde(default, rename = "listChanged")]
    pub list_changed: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct PromptCapabilities {
    #[serde(default, rename = "listChanged")]
    pub list_changed: bool,
}

/// Capabilities returned by the server during initialization.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ServerCapabilities {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools: Option<ToolCapabilities>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resources: Option<ResourceCapabilities>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompts: Option<PromptCapabilities>,
    /// Present when the server accepts `logging/setLevel` and emits log notifications.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub logging: Option<Value>,
    #[serde(flatten)]
    pub other: BTreeMap<String, Value>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Implementation {
    pub name: String,
    #[serde(default)]
    pub version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InitializeResult {
    pub protocol_version: String,
    #[serde(default)]
    pub capabilities: ServerCapabilities,
    pub server_info: Implementation,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instructions: Option<String>,
}

/// A server notification, retained as a method and raw params for forward compatibility.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ServerNotification {
    pub method: String,
    #[serde(default)]
    pub params: Value,
}

impl ServerNotification {
    pub const TOOLS_LIST_CHANGED: &'static str = "notifications/tools/list_changed";
    pub const RESOURCES_LIST_CHANGED: &'static str = "notifications/resources/list_changed";
    pub const PROMPTS_LIST_CHANGED: &'static str = "notifications/prompts/list_changed";
    pub const LOG_MESSAGE: &'static str = "notifications/message";
    pub const PROGRESS: &'static str = "notifications/progress";

    /// Decode a `notifications/message` log entry, if this is one.
    #[must_use]
    pub fn as_log_message(&self) -> Option<LogMessage> {
        (self.method == Self::LOG_MESSAGE)
            .then(|| serde_json::from_value(self.params.clone()).ok())
            .flatten()
    }
}

/// Syslog-style severities used by `logging/setLevel` and log notifications.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LoggingLevel {
    Debug,
    Info,
    Notice,
    Warning,
    Error,
    Critical,
    Alert,
    Emergency,
}

/// The payload of a `notifications/message` notification.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LogMessage {
    pub level: LoggingLevel,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub logger: Option<String>,
    #[serde(default)]
    pub data: Value,
}

/// One `notifications/progress` update for a request that asked for progress.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ProgressUpdate {
    pub progress: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CallToolResult {
    #[serde(default)]
    pub content: Vec<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub structured_content: Option<Value>,
    #[serde(default)]
    pub is_error: bool,
}

impl CallToolResult {
    /// Concatenate text content blocks without discarding the raw content values.
    #[must_use]
    pub fn text(&self) -> String {
        self.content
            .iter()
            .filter(|part| part.get("type").and_then(Value::as_str) == Some("text"))
            .filter_map(|part| part.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n")
    }
}

/// A resource a server can provide, from `resources/list`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Resource {
    pub uri: String,
    #[serde(default)]
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mime_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
}

/// A parameterized resource, from `resources/templates/list`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResourceTemplate {
    pub uri_template: String,
    #[serde(default)]
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mime_type: Option<String>,
}

/// One item of a `resources/read` result: either `text` or base64 `blob` is set.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResourceContents {
    pub uri: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mime_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blob: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ReadResourceResult {
    #[serde(default)]
    pub contents: Vec<ResourceContents>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PromptArgument {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default)]
    pub required: bool,
}

/// A prompt template a server offers, from `prompts/list`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Prompt {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default)]
    pub arguments: Vec<PromptArgument>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PromptMessage {
    pub role: String,
    /// A content block (`text`, `image`, `audio`, `resource`, …) kept raw for forward
    /// compatibility.
    pub content: Value,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct GetPromptResult {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default)]
    pub messages: Vec<PromptMessage>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct RpcErrorObject {
    pub code: i64,
    pub message: String,
    #[serde(default)]
    pub data: Option<Value>,
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn capabilities_are_typed_and_preserve_unknown_fields() {
        let capabilities: ServerCapabilities = serde_json::from_value(json!({
            "tools": { "listChanged": true },
            "resources": { "subscribe": true },
            "prompts": {},
            "logging": {},
            "completions": {},
            "experimental": { "x": 1 }
        }))
        .unwrap();
        assert!(capabilities.tools.unwrap().list_changed);
        let resources = capabilities.resources.unwrap();
        assert!(resources.subscribe);
        assert!(!resources.list_changed);
        assert!(!capabilities.prompts.unwrap().list_changed);
        assert!(capabilities.logging.is_some());
        assert_eq!(capabilities.other["experimental"], json!({ "x": 1 }));
        assert!(capabilities.other.contains_key("completions"));
    }

    #[test]
    fn initialize_result_tolerates_minimal_servers() {
        let result: InitializeResult = serde_json::from_value(json!({
            "protocolVersion": "2024-11-05",
            "serverInfo": { "name": "tiny" }
        }))
        .unwrap();
        assert_eq!(result.server_info.version, "");
        assert_eq!(result.capabilities, ServerCapabilities::default());
    }

    #[test]
    fn text_content_is_concatenated_in_order() {
        let result = CallToolResult {
            content: vec![
                json!({ "type": "text", "text": "first" }),
                json!({ "type": "image", "data": "...", "mimeType": "image/png" }),
                json!({ "type": "text", "text": "second" }),
            ],
            ..CallToolResult::default()
        };
        assert_eq!(result.text(), "first\nsecond");
    }

    #[test]
    fn log_notifications_decode_levels() {
        let notification = ServerNotification {
            method: ServerNotification::LOG_MESSAGE.into(),
            params: json!({ "level": "warning", "logger": "db", "data": { "slow": true } }),
        };
        let message = notification.as_log_message().unwrap();
        assert_eq!(message.level, LoggingLevel::Warning);
        assert_eq!(message.logger.as_deref(), Some("db"));
        assert!(LoggingLevel::Emergency > LoggingLevel::Debug);
        assert_eq!(serde_json::to_value(LoggingLevel::Critical).unwrap(), json!("critical"));
        let other = ServerNotification { method: "notifications/other".into(), params: json!({}) };
        assert!(other.as_log_message().is_none());
        let invalid = ServerNotification {
            method: ServerNotification::LOG_MESSAGE.into(),
            params: json!({ "level": "shouting" }),
        };
        assert!(invalid.as_log_message().is_none());
    }

    #[test]
    fn resources_and_prompts_use_wire_names() {
        let resource: Resource = serde_json::from_value(json!({
            "uri": "file:///a.txt", "name": "a", "mimeType": "text/plain", "size": 3
        }))
        .unwrap();
        assert_eq!(resource.mime_type.as_deref(), Some("text/plain"));
        assert_eq!(resource.size, Some(3));
        let template: ResourceTemplate =
            serde_json::from_value(json!({ "uriTemplate": "db://{table}", "name": "table" }))
                .unwrap();
        assert_eq!(template.uri_template, "db://{table}");
        let prompt: Prompt = serde_json::from_value(json!({
            "name": "review", "arguments": [{ "name": "diff", "required": true }, { "name": "tone" }]
        }))
        .unwrap();
        assert!(prompt.arguments[0].required);
        assert!(!prompt.arguments[1].required);
        let result: GetPromptResult = serde_json::from_value(json!({
            "messages": [{ "role": "user", "content": { "type": "text", "text": "hi" } }]
        }))
        .unwrap();
        assert_eq!(result.messages[0].content["text"], "hi");
    }
}
