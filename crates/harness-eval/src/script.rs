//! Scripted reference solutions.
//!
//! A reference script is a JSON array of model turns in the format the
//! `harness` binary's offline `mock` provider reads
//! (`HARNESS_MOCK_SCRIPT`): each turn has optional `text`, optional
//! `tool_calls` (`name` plus `arguments`), and optional `usage`. Replaying a
//! task's script through the real agent loop solves the task with real tool
//! calls, which turns a suite into a deterministic end-to-end regression test
//! of the harness.
//!
//! This module only parses and checks the structure; it does not execute
//! anything.

use std::{collections::BTreeSet, path::Path};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{EvalError, TokenUsage};

const KIND: &str = "reference script";
/// Scripts are small; refuse anything that is clearly not one.
const MAX_SCRIPT_BYTES: u64 = 4 * 1024 * 1024;

/// One scripted model turn.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScriptedTurn {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub text: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<ScriptedToolCall>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<TokenUsage>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScriptedToolCall {
    pub name: String,
    /// A JSON object, or absent for a tool that takes no arguments.
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub arguments: Value,
}

/// A validated sequence of scripted turns.
#[derive(Clone, Debug, PartialEq)]
pub struct ReferenceScript {
    pub turns: Vec<ScriptedTurn>,
}

impl ReferenceScript {
    pub fn load(path: impl AsRef<Path>) -> Result<Self, EvalError> {
        let path = path.as_ref();
        let size = std::fs::metadata(path).map_err(|error| EvalError::io(path, error))?.len();
        if size > MAX_SCRIPT_BYTES {
            return Err(EvalError::invalid(
                KIND,
                format!(
                    "{} is {size} bytes; scripts are limited to {MAX_SCRIPT_BYTES}",
                    path.display()
                ),
            ));
        }
        let bytes = std::fs::read(path).map_err(|error| EvalError::io(path, error))?;
        let turns: Vec<ScriptedTurn> =
            serde_json::from_slice(&bytes).map_err(|error| EvalError::json(path, error))?;
        let script = Self { turns };
        script.validate().map_err(|error| match error {
            EvalError::Invalid { kind, message } => {
                EvalError::Invalid { kind, message: format!("{}: {message}", path.display()) }
            }
            other => other,
        })?;
        Ok(script)
    }

    pub fn from_json(text: &str) -> Result<Self, EvalError> {
        let turns: Vec<ScriptedTurn> =
            serde_json::from_str(text).map_err(|error| EvalError::json("<memory>", error))?;
        let script = Self { turns };
        script.validate()?;
        Ok(script)
    }

    /// Check what the mock provider and the agent loop need from a script:
    /// at least one turn, well-formed tool calls, no turn that says and does
    /// nothing, and a final turn without tool calls (the loop asks the model
    /// again after every tool result, so a script that ends on a tool call
    /// would run out of turns).
    pub fn validate(&self) -> Result<(), EvalError> {
        let Some(last) = self.turns.last() else {
            return Err(EvalError::invalid(KIND, "the script has no turns"));
        };
        for (index, turn) in self.turns.iter().enumerate() {
            let turn_number = index + 1;
            if turn.text.is_empty() && turn.tool_calls.is_empty() {
                return Err(EvalError::invalid(
                    KIND,
                    format!("turn {turn_number} has neither text nor tool calls"),
                ));
            }
            for call in &turn.tool_calls {
                let plain = !call.name.is_empty()
                    && call.name.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'_');
                if !plain {
                    return Err(EvalError::invalid(
                        KIND,
                        format!("turn {turn_number} calls a tool named {:?}", call.name),
                    ));
                }
                if !(call.arguments.is_null() || call.arguments.is_object()) {
                    return Err(EvalError::invalid(
                        KIND,
                        format!(
                            "turn {turn_number}: arguments of {:?} must be a JSON object",
                            call.name
                        ),
                    ));
                }
            }
        }
        if !last.tool_calls.is_empty() {
            return Err(EvalError::invalid(
                KIND,
                "the final turn must not call tools; end with a text-only turn",
            ));
        }
        Ok(())
    }

    /// Every tool call in order.
    pub fn tool_calls(&self) -> impl Iterator<Item = &ScriptedToolCall> {
        self.turns.iter().flat_map(|turn| &turn.tool_calls)
    }

    /// The distinct tool names the script uses.
    #[must_use]
    pub fn tool_names(&self) -> BTreeSet<&str> {
        self.tool_calls().map(|call| call.name.as_str()).collect()
    }

    /// The text of the final turn: what a replay reports as its response.
    #[must_use]
    pub fn final_text(&self) -> &str {
        self.turns.last().map_or("", |turn| turn.text.as_str())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_the_mock_provider_format() {
        let script = ReferenceScript::from_json(
            r#"[
                {"text": "Reading.", "tool_calls": [
                    {"name": "read_file", "arguments": {"path": "a"}},
                    {"name": "git_status"}
                ]},
                {"tool_calls": [{"name": "edit_file", "arguments": {
                    "path": "a", "old_string": "x", "new_string": "y"}}]},
                {"text": "Done.", "usage": {"input_tokens": 7, "output_tokens": 2}}
            ]"#,
        )
        .unwrap();
        assert_eq!(script.turns.len(), 3);
        assert_eq!(
            script.tool_names().into_iter().collect::<Vec<_>>(),
            ["edit_file", "git_status", "read_file"]
        );
        assert_eq!(script.tool_calls().count(), 3);
        assert_eq!(script.final_text(), "Done.");
        assert_eq!(script.turns[2].usage.unwrap().input_tokens, 7);
    }

    #[test]
    fn rejects_scripts_the_agent_loop_could_not_replay() {
        let cases = [
            ("[]", "no turns"),
            (r#"[{}]"#, "neither text nor tool calls"),
            (r#"[{"tool_calls": [{"name": "read_file"}]}]"#, "final turn"),
            (r#"[{"tool_calls": [{"name": ""}]}, {"text": "x"}]"#, "tool named"),
            (r#"[{"tool_calls": [{"name": "a b"}]}, {"text": "x"}]"#, "tool named"),
            (
                r#"[{"tool_calls": [{"name": "bash", "arguments": "ls"}]}, {"text": "x"}]"#,
                "must be a JSON object",
            ),
        ];
        for (script, expected) in cases {
            let error = ReferenceScript::from_json(script).unwrap_err().to_string();
            assert!(error.contains(expected), "{script}: {error}");
        }
        assert!(ReferenceScript::from_json("{").is_err());
        assert!(ReferenceScript::from_json(r#"[{"txt": "typo"}]"#).is_err());
    }

    #[test]
    fn load_reports_the_path() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("reference.json");
        std::fs::write(&path, "[]").unwrap();
        let error = ReferenceScript::load(&path).unwrap_err().to_string();
        assert!(error.contains("reference.json"), "{error}");
        assert!(ReferenceScript::load(directory.path().join("missing.json")).is_err());
    }
}
