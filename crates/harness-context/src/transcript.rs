//! The structural invariant every transformation in this crate preserves.

use std::collections::HashSet;

use harness_core::{Message, Role, ToolCallId};
use thiserror::Error;

/// A violation of the tool-call ↔ tool-result pairing invariant.
///
/// Indices refer to positions in the validated slice.
#[derive(Clone, Debug, Eq, PartialEq, Error)]
pub enum TranscriptError {
    /// A tool message carries no `tool_call_id`.
    #[error("tool message at index {index} has no tool_call_id")]
    MissingToolCallId { index: usize },
    /// A tool message does not answer a call of the preceding assistant message.
    #[error("tool result at index {index} for call `{call_id}` has no matching tool call")]
    OrphanToolResult { index: usize, call_id: ToolCallId },
    /// An assistant tool call is not followed by its result.
    #[error(
        "tool call `{call_id}` of the assistant message at index {index} has no result message"
    )]
    MissingToolResult { index: usize, call_id: ToolCallId },
    /// Results follow their assistant message in a different order than its calls.
    #[error(
        "tool result at index {index} answers call `{found}` but call `{expected}` was expected"
    )]
    OutOfOrderToolResult { index: usize, expected: ToolCallId, found: ToolCallId },
    /// The same call identifier is used by more than one tool call.
    #[error("tool call id `{call_id}` at index {index} is already used by an earlier call")]
    DuplicateToolCallId { index: usize, call_id: ToolCallId },
    /// A message other than an assistant message carries tool calls.
    #[error("{role:?} message at index {index} carries tool calls")]
    ToolCallsOnNonAssistant { index: usize, role: Role },
}

/// Checks that every assistant tool call is answered by exactly one tool
/// message, that the results directly follow the assistant message in call
/// order, and that no tool message is orphaned.
///
/// Providers reject requests that break this pairing, so pruning and
/// compaction run this check on their output in debug builds and the test
/// suite runs it after every transformation.
///
/// # Errors
///
/// Returns the first violation found, scanning front to back.
pub fn validate_transcript(messages: &[Message]) -> Result<(), TranscriptError> {
    let mut seen: HashSet<&ToolCallId> = HashSet::new();
    let mut index = 0;
    while index < messages.len() {
        let message = &messages[index];
        match message.role {
            Role::Tool => {
                // Results are consumed together with their assistant message
                // below; reaching one here means nothing asked for it.
                return Err(match &message.tool_call_id {
                    Some(call_id) => {
                        TranscriptError::OrphanToolResult { index, call_id: call_id.clone() }
                    }
                    None => TranscriptError::MissingToolCallId { index },
                });
            }
            Role::Assistant => {
                for call in &message.tool_calls {
                    if !seen.insert(&call.id) {
                        return Err(TranscriptError::DuplicateToolCallId {
                            index,
                            call_id: call.id.clone(),
                        });
                    }
                }
                for (offset, call) in message.tool_calls.iter().enumerate() {
                    let result_index = index + 1 + offset;
                    let missing =
                        || TranscriptError::MissingToolResult { index, call_id: call.id.clone() };
                    let result = messages.get(result_index).ok_or_else(missing)?;
                    if result.role != Role::Tool {
                        return Err(missing());
                    }
                    let found = result
                        .tool_call_id
                        .as_ref()
                        .ok_or(TranscriptError::MissingToolCallId { index: result_index })?;
                    if *found != call.id {
                        let belongs_here =
                            message.tool_calls.iter().any(|other| other.id == *found);
                        return Err(if belongs_here {
                            TranscriptError::OutOfOrderToolResult {
                                index: result_index,
                                expected: call.id.clone(),
                                found: found.clone(),
                            }
                        } else {
                            TranscriptError::OrphanToolResult {
                                index: result_index,
                                call_id: found.clone(),
                            }
                        });
                    }
                }
                index += message.tool_calls.len();
            }
            Role::System | Role::User => {
                if !message.tool_calls.is_empty() {
                    return Err(TranscriptError::ToolCallsOnNonAssistant {
                        index,
                        role: message.role,
                    });
                }
            }
        }
        index += 1;
    }
    Ok(())
}

/// Whether a tool-result message is flagged as a failed tool execution.
///
/// The agent loop records the flag as `metadata.is_error`.
#[must_use]
pub fn tool_result_is_error(message: &Message) -> bool {
    message.metadata.get("is_error").and_then(serde_json::Value::as_bool).unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use harness_core::ToolCall;
    use serde_json::json;

    use super::*;
    use crate::testkit::{self, call, result};

    fn valid() -> Vec<Message> {
        vec![
            Message::system("be helpful"),
            Message::user("fix it"),
            Message::assistant("reading").with_tool_calls(vec![
                call("a", "read_file", json!({"path": "a.rs"})),
                call("b", "read_file", json!({"path": "b.rs"})),
            ]),
            result("a", "read_file", "alpha", false),
            result("b", "read_file", "beta", false),
            Message::assistant("done"),
        ]
    }

    #[test]
    fn accepts_well_formed_and_empty_transcripts() {
        assert_eq!(validate_transcript(&[]), Ok(()));
        assert_eq!(validate_transcript(&valid()), Ok(()));
    }

    #[test]
    fn rejects_missing_result() {
        let mut messages = valid();
        messages.remove(4);
        assert_eq!(
            validate_transcript(&messages),
            Err(TranscriptError::MissingToolResult { index: 2, call_id: "b".into() })
        );
        messages.truncate(3);
        assert_eq!(
            validate_transcript(&messages),
            Err(TranscriptError::MissingToolResult { index: 2, call_id: "a".into() })
        );
    }

    #[test]
    fn rejects_out_of_order_results() {
        let mut messages = valid();
        messages.swap(3, 4);
        assert_eq!(
            validate_transcript(&messages),
            Err(TranscriptError::OutOfOrderToolResult {
                index: 3,
                expected: "a".into(),
                found: "b".into()
            })
        );
    }

    #[test]
    fn rejects_orphan_and_duplicate_results() {
        let mut orphan = valid();
        orphan.insert(1, result("zzz", "read_file", "?", false));
        assert_eq!(
            validate_transcript(&orphan),
            Err(TranscriptError::OrphanToolResult { index: 1, call_id: "zzz".into() })
        );

        let mut duplicate = valid();
        duplicate.insert(5, result("b", "read_file", "again", false));
        assert_eq!(
            validate_transcript(&duplicate),
            Err(TranscriptError::OrphanToolResult { index: 5, call_id: "b".into() })
        );

        let mut foreign = valid();
        foreign[3] = result("other", "read_file", "?", false);
        assert_eq!(
            validate_transcript(&foreign),
            Err(TranscriptError::OrphanToolResult { index: 3, call_id: "other".into() })
        );
    }

    #[test]
    fn rejects_tool_message_without_correlation() {
        let mut messages = valid();
        messages[3].tool_call_id = None;
        assert_eq!(
            validate_transcript(&messages),
            Err(TranscriptError::MissingToolCallId { index: 3 })
        );
        let mut stray = Message::assistant("x");
        stray.role = Role::Tool;
        assert_eq!(
            validate_transcript(&[stray]),
            Err(TranscriptError::MissingToolCallId { index: 0 })
        );
    }

    #[test]
    fn rejects_reused_call_ids_and_misplaced_calls() {
        let mut messages = valid();
        messages.push(Message::assistant("").with_tool_calls(vec![call(
            "a",
            "read_file",
            json!({"path": "a.rs"}),
        )]));
        messages.push(result("a", "read_file", "alpha", false));
        assert_eq!(
            validate_transcript(&messages),
            Err(TranscriptError::DuplicateToolCallId { index: 6, call_id: "a".into() })
        );

        let user = Message::user("hi").with_tool_calls(vec![ToolCall::new("x", json!({}))]);
        assert_eq!(
            validate_transcript(&[user]),
            Err(TranscriptError::ToolCallsOnNonAssistant { index: 0, role: Role::User })
        );
    }

    #[test]
    fn error_flag_is_read_from_metadata() {
        assert!(tool_result_is_error(&result("a", "read_file", "boom", true)));
        assert!(!tool_result_is_error(&result("a", "read_file", "fine", false)));
        assert!(!tool_result_is_error(&Message::tool("a".into(), "read_file", "no metadata")));
    }

    #[test]
    fn generated_transcripts_are_valid() {
        for seed in 0..200 {
            let messages = testkit::random_transcript(seed, 40);
            assert_eq!(validate_transcript(&messages), Ok(()), "seed {seed}");
        }
    }
}
