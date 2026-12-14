use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::ToolCallId;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
}

/// The broad class of side effect a tool can have.
///
/// Runtimes use the kind to decide whether calls may run concurrently and
/// whether they need user approval. Unclassified tools are [`ToolKind::Other`],
/// which is always treated conservatively.
#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolKind {
    /// Observes the workspace without changing anything.
    Read,
    /// Creates, modifies, moves, or deletes workspace files.
    Edit,
    /// Runs a process with arbitrary side effects.
    Execute,
    /// Talks to the network.
    Network,
    /// Unknown or mixed effects.
    #[default]
    Other,
}

impl ToolKind {
    /// Whether calls of this kind can never observe each other's effects and
    /// may therefore run concurrently.
    #[must_use]
    pub const fn is_read_only(self) -> bool {
        matches!(self, Self::Read)
    }

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Edit => "edit",
            Self::Execute => "execute",
            Self::Network => "network",
            Self::Other => "other",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: ToolCallId,
    pub name: String,
    pub arguments: Value,
}

impl ToolCall {
    #[must_use]
    pub fn new(name: impl Into<String>, arguments: Value) -> Self {
        Self { id: ToolCallId::new(), name: name.into(), arguments }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ToolResult {
    pub call_id: ToolCallId,
    pub output: String,
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub structured: Value,
    pub is_error: bool,
    #[serde(with = "duration_millis")]
    pub duration: Duration,
    pub truncated: bool,
}

impl ToolResult {
    #[must_use]
    pub fn success(call_id: ToolCallId, output: impl Into<String>) -> Self {
        Self {
            call_id,
            output: output.into(),
            structured: Value::Null,
            is_error: false,
            duration: Duration::ZERO,
            truncated: false,
        }
    }

    #[must_use]
    pub fn failure(call_id: ToolCallId, output: impl Into<String>) -> Self {
        Self { is_error: true, ..Self::success(call_id, output) }
    }
}

mod duration_millis {
    use std::time::Duration;

    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S>(duration: &Duration, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_u64(duration.as_millis().try_into().unwrap_or(u64::MAX))
    }

    pub fn deserialize<'de, D>(deserializer: D) -> Result<Duration, D::Error>
    where
        D: Deserializer<'de>,
    {
        u64::deserialize(deserializer).map(Duration::from_millis)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_read_tools_are_concurrency_safe() {
        assert!(ToolKind::Read.is_read_only());
        for kind in [ToolKind::Edit, ToolKind::Execute, ToolKind::Network, ToolKind::Other] {
            assert!(!kind.is_read_only(), "{kind:?}");
        }
        assert_eq!(ToolKind::default(), ToolKind::Other);
        assert_eq!(serde_json::to_value(ToolKind::Execute).unwrap(), "execute");
    }

    #[test]
    fn duration_is_portable_json_milliseconds() {
        let mut result = ToolResult::success("call-1".into(), "ok");
        result.duration = Duration::from_millis(42);
        let json = serde_json::to_value(&result).unwrap();
        assert_eq!(json["duration"], 42);
        let decoded: ToolResult = serde_json::from_value(json).unwrap();
        assert_eq!(decoded.duration, Duration::from_millis(42));
    }
}
