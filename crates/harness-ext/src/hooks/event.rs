//! Hook events and the JSON payload a hook receives on standard input.

use std::path::{Path, PathBuf};

use serde_json::{Map, Value, json};

use super::HookEventName;

/// Largest payload written to a hook's standard input, in bytes.
pub const MAX_HOOK_PAYLOAD_BYTES: usize = 1024 * 1024;

/// Something that happened in the agent lifecycle, with its details.
#[derive(Clone, Debug, PartialEq)]
pub enum HookEvent {
    PreToolUse {
        tool_name: String,
        tool_input: Value,
    },
    PostToolUse {
        tool_name: String,
        tool_input: Value,
        tool_response: Value,
    },
    UserPromptSubmit {
        prompt: String,
    },
    /// `source` says why the session started, conventionally `startup`,
    /// `resume`, `clear`, or `compact`.
    SessionStart {
        source: String,
    },
    /// `stop_hook_active` is true when the agent is already continuing
    /// because an earlier `Stop` hook blocked; hooks use it to avoid loops.
    Stop {
        stop_hook_active: bool,
    },
    SubagentStop {
        agent: String,
        stop_hook_active: bool,
    },
    /// `trigger` is conventionally `manual` or `auto`.
    PreCompact {
        trigger: String,
    },
    Notification {
        message: String,
    },
}

impl HookEvent {
    #[must_use]
    pub fn name(&self) -> HookEventName {
        match self {
            Self::PreToolUse { .. } => HookEventName::PreToolUse,
            Self::PostToolUse { .. } => HookEventName::PostToolUse,
            Self::UserPromptSubmit { .. } => HookEventName::UserPromptSubmit,
            Self::SessionStart { .. } => HookEventName::SessionStart,
            Self::Stop { .. } => HookEventName::Stop,
            Self::SubagentStop { .. } => HookEventName::SubagentStop,
            Self::PreCompact { .. } => HookEventName::PreCompact,
            Self::Notification { .. } => HookEventName::Notification,
        }
    }

    /// The text a group's matcher is tested against, for events that have one.
    #[must_use]
    pub fn subject(&self) -> Option<&str> {
        match self {
            Self::PreToolUse { tool_name, .. } | Self::PostToolUse { tool_name, .. } => {
                Some(tool_name)
            }
            Self::SessionStart { source } => Some(source),
            Self::PreCompact { trigger } => Some(trigger),
            Self::SubagentStop { agent, .. } => Some(agent),
            Self::UserPromptSubmit { .. } | Self::Stop { .. } | Self::Notification { .. } => None,
        }
    }

    fn fields(&self) -> Value {
        match self {
            Self::PreToolUse { tool_name, tool_input } => {
                json!({"tool_name": tool_name, "tool_input": tool_input})
            }
            Self::PostToolUse { tool_name, tool_input, tool_response } => json!({
                "tool_name": tool_name,
                "tool_input": tool_input,
                "tool_response": tool_response,
            }),
            Self::UserPromptSubmit { prompt } => json!({"prompt": prompt}),
            Self::SessionStart { source } => json!({"source": source}),
            Self::Stop { stop_hook_active } => json!({"stop_hook_active": stop_hook_active}),
            Self::SubagentStop { agent, stop_hook_active } => {
                json!({"agent": agent, "stop_hook_active": stop_hook_active})
            }
            Self::PreCompact { trigger } => json!({"trigger": trigger}),
            Self::Notification { message } => json!({"message": message}),
        }
    }
}

/// An event together with the session it happened in.
#[derive(Clone, Debug, PartialEq)]
pub struct HookInput {
    pub event: HookEvent,
    pub session_id: Option<String>,
    /// The agent's current directory. Defaults to the project directory.
    pub cwd: Option<PathBuf>,
}

impl HookInput {
    #[must_use]
    pub fn new(event: HookEvent) -> Self {
        Self { event, session_id: None, cwd: None }
    }

    #[must_use]
    pub fn with_session_id(mut self, session_id: impl Into<String>) -> Self {
        self.session_id = Some(session_id.into());
        self
    }

    #[must_use]
    pub fn with_cwd(mut self, cwd: impl Into<PathBuf>) -> Self {
        self.cwd = Some(cwd.into());
        self
    }

    /// Serialise the payload a hook reads from standard input.
    ///
    /// The payload is one JSON object with `hook_event_name`, `session_id`,
    /// `cwd`, `project_dir`, and the event's own fields. If it would exceed
    /// `max_bytes`, the bulky tool fields are replaced by a truncation marker
    /// (the boolean is then true) so a hook never receives broken JSON.
    #[must_use]
    pub fn payload(&self, project_dir: &Path, max_bytes: usize) -> (Vec<u8>, bool) {
        let mut object = Map::new();
        object.insert("hook_event_name".into(), self.event.name().as_str().into());
        object
            .insert("session_id".into(), self.session_id.clone().map_or(Value::Null, Value::from));
        let cwd = self.cwd.as_deref().unwrap_or(project_dir);
        object.insert("cwd".into(), cwd.to_string_lossy().into_owned().into());
        object.insert("project_dir".into(), project_dir.to_string_lossy().into_owned().into());
        if let Value::Object(fields) = self.event.fields() {
            object.extend(fields);
        }
        let mut truncated = false;
        // Drop the largest optional fields first; the last entry is a hard
        // floor that always fits any sane limit.
        for bulky in
            [None, Some("tool_response"), Some("tool_input"), Some("prompt"), Some("message")]
        {
            if let Some(field) = bulky {
                if !object.contains_key(field) {
                    continue;
                }
                object.insert(field.into(), json!({"truncated": true}));
                truncated = true;
            }
            let bytes = Value::Object(object.clone()).to_string().into_bytes();
            if bytes.len() <= max_bytes {
                return (bytes, truncated);
            }
        }
        (
            json!({"hook_event_name": self.event.name().as_str(), "truncated": true})
                .to_string()
                .into_bytes(),
            true,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn value(input: &HookInput, max: usize) -> (Value, bool) {
        let (bytes, truncated) = input.payload(Path::new("/proj"), max);
        assert!(bytes.len() <= max.max(64));
        (serde_json::from_slice(&bytes).unwrap(), truncated)
    }

    #[test]
    fn payload_carries_session_and_event_fields() {
        let input = HookInput::new(HookEvent::PreToolUse {
            tool_name: "write_file".into(),
            tool_input: json!({"path": "a.rs"}),
        })
        .with_session_id("s-1")
        .with_cwd("/proj/sub");
        let (payload, truncated) = value(&input, MAX_HOOK_PAYLOAD_BYTES);
        assert!(!truncated);
        assert_eq!(
            payload,
            json!({
                "hook_event_name": "PreToolUse",
                "session_id": "s-1",
                "cwd": "/proj/sub",
                "project_dir": "/proj",
                "tool_name": "write_file",
                "tool_input": {"path": "a.rs"},
            })
        );
    }

    #[test]
    fn defaults_cwd_to_the_project_and_session_to_null() {
        let (payload, _) = value(&HookInput::new(HookEvent::Stop { stop_hook_active: true }), 4096);
        assert_eq!(payload["cwd"], "/proj");
        assert_eq!(payload["session_id"], Value::Null);
        assert_eq!(payload["stop_hook_active"], true);
    }

    #[test]
    fn every_event_has_a_name_and_fields() {
        let events = [
            (HookEvent::PreToolUse { tool_name: "t".into(), tool_input: Value::Null }, Some("t")),
            (
                HookEvent::PostToolUse {
                    tool_name: "t".into(),
                    tool_input: Value::Null,
                    tool_response: json!("ok"),
                },
                Some("t"),
            ),
            (HookEvent::UserPromptSubmit { prompt: "p".into() }, None),
            (HookEvent::SessionStart { source: "resume".into() }, Some("resume")),
            (HookEvent::Stop { stop_hook_active: false }, None),
            (
                HookEvent::SubagentStop { agent: "explore".into(), stop_hook_active: false },
                Some("explore"),
            ),
            (HookEvent::PreCompact { trigger: "auto".into() }, Some("auto")),
            (HookEvent::Notification { message: "m".into() }, None),
        ];
        let names: Vec<_> = events.iter().map(|(event, _)| event.name()).collect();
        assert_eq!(names, HookEventName::ALL);
        for (event, subject) in events {
            assert_eq!(event.subject(), subject);
            let (payload, _) = value(&HookInput::new(event.clone()), 4096);
            assert_eq!(payload["hook_event_name"], event.name().as_str());
            assert!(payload.as_object().unwrap().len() > 4);
        }
    }

    #[test]
    fn oversized_payloads_degrade_to_valid_json() {
        let big = "x".repeat(10_000);
        let input = HookInput::new(HookEvent::PostToolUse {
            tool_name: "read_file".into(),
            tool_input: json!({"path": "a"}),
            tool_response: json!(big),
        });
        let (payload, truncated) = value(&input, 1024);
        assert!(truncated);
        assert_eq!(payload["tool_response"], json!({"truncated": true}));
        assert_eq!(payload["tool_input"], json!({"path": "a"}));

        let input = HookInput::new(HookEvent::PreToolUse {
            tool_name: "write_file".into(),
            tool_input: json!({"content": big}),
        });
        let (payload, truncated) = value(&input, 1024);
        assert!(truncated);
        assert_eq!(payload["tool_input"], json!({"truncated": true}));

        let input = HookInput::new(HookEvent::UserPromptSubmit { prompt: big });
        assert_eq!(value(&input, 1024).0["prompt"], json!({"truncated": true}));
        let (floor, truncated) = value(&input, 8);
        assert!(truncated);
        assert_eq!(floor, json!({"hook_event_name": "UserPromptSubmit", "truncated": true}));
    }
}
