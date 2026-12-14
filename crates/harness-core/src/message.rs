use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{MessageId, ToolCall, ToolCallId};

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    System,
    User,
    Assistant,
    Tool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ContentPart {
    Text { text: String },
    Image { media_type: String, data: String },
}

impl ContentPart {
    #[must_use]
    pub fn text(text: impl Into<String>) -> Self {
        Self::Text { text: text.into() }
    }

    #[must_use]
    pub fn as_text(&self) -> Option<&str> {
        match self {
            Self::Text { text } => Some(text),
            Self::Image { .. } => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Message {
    pub id: MessageId,
    pub role: Role,
    pub content: Vec<ContentPart>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<ToolCall>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<ToolCallId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub created_at: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub metadata: Value,
}

impl Message {
    #[must_use]
    pub fn new(role: Role, text: impl Into<String>) -> Self {
        Self {
            id: MessageId::new(),
            role,
            content: vec![ContentPart::text(text)],
            tool_calls: Vec::new(),
            tool_call_id: None,
            name: None,
            created_at: Utc::now(),
            metadata: Value::Null,
        }
    }

    #[must_use]
    pub fn system(text: impl Into<String>) -> Self {
        Self::new(Role::System, text)
    }

    #[must_use]
    pub fn user(text: impl Into<String>) -> Self {
        Self::new(Role::User, text)
    }

    #[must_use]
    pub fn assistant(text: impl Into<String>) -> Self {
        Self::new(Role::Assistant, text)
    }

    #[must_use]
    pub fn tool(call_id: ToolCallId, name: impl Into<String>, text: impl Into<String>) -> Self {
        Self {
            id: MessageId::new(),
            role: Role::Tool,
            content: vec![ContentPart::text(text)],
            tool_calls: Vec::new(),
            tool_call_id: Some(call_id),
            name: Some(name.into()),
            created_at: Utc::now(),
            metadata: Value::Null,
        }
    }

    #[must_use]
    pub fn text(&self) -> String {
        self.content.iter().filter_map(ContentPart::as_text).collect::<Vec<_>>().join("\n")
    }

    #[must_use]
    pub fn with_tool_calls(mut self, tool_calls: Vec<ToolCall>) -> Self {
        self.tool_calls = tool_calls;
        self
    }

    /// Key in [`Self::metadata`] that holds opaque provider continuation state.
    ///
    /// Some providers return data that must be sent back unmodified on later
    /// requests: signed or encrypted reasoning that accompanies a tool call,
    /// for example. A provider adapter produces the value for an assistant
    /// message and reads it again when that message is part of a request. The
    /// value is opaque to everything else: store it with the message, never
    /// edit it, and never show it to the user. It is safe to drop; the model
    /// then continues without the reasoning it carried.
    pub const PROVIDER_STATE_KEY: &'static str = "provider_state";

    /// The opaque provider continuation state stored with this message.
    #[must_use]
    pub fn provider_state(&self) -> Option<&Value> {
        self.metadata.get(Self::PROVIDER_STATE_KEY).filter(|state| !state.is_null())
    }

    /// Stores provider continuation state, keeping other metadata.
    ///
    /// Metadata that is not a JSON object is replaced, since it cannot hold a
    /// key.
    pub fn set_provider_state(&mut self, state: Value) {
        if state.is_null() {
            self.clear_provider_state();
            return;
        }
        match &mut self.metadata {
            Value::Object(metadata) => {
                metadata.insert(Self::PROVIDER_STATE_KEY.to_owned(), state);
            }
            metadata => {
                let mut object = serde_json::Map::new();
                object.insert(Self::PROVIDER_STATE_KEY.to_owned(), state);
                *metadata = Value::Object(object);
            }
        }
    }

    #[must_use]
    pub fn with_provider_state(mut self, state: Value) -> Self {
        self.set_provider_state(state);
        self
    }

    /// Removes provider continuation state and returns it.
    ///
    /// Metadata left empty becomes `null` again so the message serializes as
    /// it did before the state was attached.
    pub fn clear_provider_state(&mut self) -> Option<Value> {
        let Value::Object(metadata) = &mut self.metadata else { return None };
        let state = metadata.remove(Self::PROVIDER_STATE_KEY);
        if metadata.is_empty() {
            self.metadata = Value::Null;
        }
        state.filter(|state| !state.is_null())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_extraction_ignores_binary_content() {
        let mut message = Message::user("hello");
        message
            .content
            .push(ContentPart::Image { media_type: "image/png".into(), data: "AAAA".into() });
        message.content.push(ContentPart::text("world"));
        assert_eq!(message.text(), "hello\nworld");
    }

    #[test]
    fn provider_state_round_trips_without_disturbing_other_metadata() {
        let mut message = Message::assistant("done");
        assert_eq!(message.provider_state(), None);
        assert_eq!(message.clear_provider_state(), None);

        message.metadata = serde_json::json!({"is_error": false});
        message.set_provider_state(serde_json::json!({"anthropic": {"content": []}}));
        assert_eq!(message.metadata["is_error"], false);
        assert_eq!(
            message.provider_state(),
            Some(&serde_json::json!({"anthropic": {"content": []}}))
        );
        let decoded: Message =
            serde_json::from_str(&serde_json::to_string(&message).unwrap()).unwrap();
        assert_eq!(decoded.provider_state(), message.provider_state());

        assert!(message.clear_provider_state().is_some());
        assert_eq!(message.metadata, serde_json::json!({"is_error": false}));
    }

    #[test]
    fn provider_state_replaces_non_object_metadata_and_clears_back_to_null() {
        let mut message =
            Message::assistant("done").with_provider_state(serde_json::json!({"a": 1}));
        assert_eq!(message.metadata, serde_json::json!({"provider_state": {"a": 1}}));
        message.clear_provider_state();
        assert_eq!(message.metadata, Value::Null);

        message.metadata = serde_json::json!("note");
        message.set_provider_state(serde_json::json!(7));
        assert_eq!(message.provider_state(), Some(&serde_json::json!(7)));
        // Storing null is the same as clearing.
        message.set_provider_state(Value::Null);
        assert_eq!(message.provider_state(), None);
        assert_eq!(message.metadata, Value::Null);
    }

    #[test]
    fn tool_message_preserves_correlation() {
        let call_id = ToolCallId::from("call-1");
        let message = Message::tool(call_id.clone(), "read_file", "contents");
        let json = serde_json::to_string(&message).unwrap();
        let decoded: Message = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded.tool_call_id, Some(call_id));
        assert_eq!(decoded.name.as_deref(), Some("read_file"));
    }
}
