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
    fn duration_is_portable_json_milliseconds() {
        let mut result = ToolResult::success("call-1".into(), "ok");
        result.duration = Duration::from_millis(42);
        let json = serde_json::to_value(&result).unwrap();
        assert_eq!(json["duration"], 42);
        let decoded: ToolResult = serde_json::from_value(json).unwrap();
        assert_eq!(decoded.duration, Duration::from_millis(42));
    }
}
