//! Parsing of model-produced tool arguments.
//!
//! A model can emit tool input that is not valid JSON: it may be cut off by the
//! output-token limit, or simply malformed. Failing the whole stream for that
//! throws away the rest of the turn and gives the model no chance to correct
//! itself. Adapters instead emit the tool call with a reserved marker object as
//! its arguments. The runtime must not execute such a call; it should answer it
//! with an error tool result built from [`invalid_tool_arguments`].

use serde_json::{Value, json};

/// Reserved key that marks tool arguments the model produced incorrectly.
pub const INVALID_TOOL_ARGUMENTS_KEY: &str = "__harness_invalid_tool_arguments__";

/// Longest prefix of the raw model output retained in the marker.
const MAX_RAW_EXCERPT_CHARS: usize = 2_048;

/// Upper bound on the accumulated argument text of one streamed tool call.
pub(crate) const MAX_TOOL_ARGUMENT_BYTES: usize = 16 * 1024 * 1024;

/// Returns the error description when `arguments` is the invalid-arguments marker.
///
/// Callers should check this before executing a [`harness_core::ToolCall`] and
/// report the returned text to the model as a failed tool result instead.
#[must_use]
pub fn invalid_tool_arguments(arguments: &Value) -> Option<&str> {
    arguments.get(INVALID_TOOL_ARGUMENTS_KEY)?.get("error")?.as_str()
}

/// Parses accumulated tool-argument text into a JSON object.
///
/// Empty input means "no arguments". A JSON string that itself contains an
/// object is unwrapped, because some models double-encode their arguments.
/// Anything else that is not a JSON object yields the marker value.
pub(crate) fn parse_tool_arguments(raw: &str) -> Value {
    if raw.trim().is_empty() {
        return json!({});
    }
    match serde_json::from_str::<Value>(raw) {
        Ok(Value::Object(map)) => Value::Object(map),
        Ok(Value::String(inner)) => match serde_json::from_str::<Value>(&inner) {
            Ok(Value::Object(map)) => Value::Object(map),
            _ => invalid(raw, "tool arguments must be a JSON object, but the model sent a string"),
        },
        Ok(other) => invalid(
            raw,
            &format!("tool arguments must be a JSON object, but the model sent {}", kind(&other)),
        ),
        Err(error) if error.is_eof() => invalid(
            raw,
            &format!(
                "tool arguments are incomplete JSON ({error}); the output was probably cut off \
                 by the output-token limit"
            ),
        ),
        Err(error) => invalid(raw, &format!("tool arguments are not valid JSON: {error}")),
    }
}

fn invalid(raw: &str, error: &str) -> Value {
    let excerpt = raw.chars().take(MAX_RAW_EXCERPT_CHARS).collect::<String>();
    json!({
        INVALID_TOOL_ARGUMENTS_KEY: {
            "error": error,
            "raw": excerpt,
            "raw_bytes": raw.len(),
        }
    })
}

fn kind(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "a boolean",
        Value::Number(_) => "a number",
        Value::String(_) => "a string",
        Value::Array(_) => "an array",
        Value::Object(_) => "an object",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_and_whitespace_input_mean_no_arguments() {
        assert_eq!(parse_tool_arguments(""), json!({}));
        assert_eq!(parse_tool_arguments(" \n"), json!({}));
    }

    #[test]
    fn objects_parse_and_double_encoded_objects_are_unwrapped() {
        assert_eq!(parse_tool_arguments(r#"{"path":"a.rs"}"#), json!({"path": "a.rs"}));
        assert_eq!(parse_tool_arguments(r#""{\"path\":\"a.rs\"}""#), json!({"path": "a.rs"}));
        assert!(invalid_tool_arguments(&json!({"path": "a.rs"})).is_none());
    }

    #[test]
    fn truncated_json_is_marked_as_cut_off() {
        let value = parse_tool_arguments(r#"{"path":"a"#);
        let error = invalid_tool_arguments(&value).unwrap();
        assert!(error.contains("incomplete JSON"), "{error}");
        assert!(error.contains("output-token limit"), "{error}");
        assert_eq!(value[INVALID_TOOL_ARGUMENTS_KEY]["raw"], r#"{"path":"a"#);
        assert_eq!(value[INVALID_TOOL_ARGUMENTS_KEY]["raw_bytes"], 10);
    }

    #[test]
    fn malformed_and_non_object_json_are_marked() {
        let error_of = |raw: &str| {
            invalid_tool_arguments(&parse_tool_arguments(raw)).map(str::to_owned).unwrap()
        };
        assert!(error_of(r#"{"path":]"#).contains("not valid JSON"));
        assert!(error_of("[1,2]").contains("an array"));
        assert!(error_of("42").contains("a number"));
        assert!(error_of(r#""plain""#).contains("a string"));
    }

    #[test]
    fn raw_excerpt_is_bounded_on_character_boundaries() {
        let raw = format!("{{\"text\":\"{}", "雪".repeat(10_000));
        let value = parse_tool_arguments(&raw);
        let excerpt = value[INVALID_TOOL_ARGUMENTS_KEY]["raw"].as_str().unwrap();
        assert_eq!(excerpt.chars().count(), MAX_RAW_EXCERPT_CHARS);
        assert_eq!(value[INVALID_TOOL_ARGUMENTS_KEY]["raw_bytes"], raw.len());
    }
}
