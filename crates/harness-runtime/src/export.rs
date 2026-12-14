use std::path::PathBuf;

use harness_core::{Event, EventKind, Message, Session, ToolCall, ToolResult};
use serde::Serialize;
use serde_json::Value;
use thiserror::Error;

/// The JSON transcript schema version. Consumers should reject versions they do not understand.
pub const TRANSCRIPT_SCHEMA_VERSION: u32 = 1;

/// The default maximum number of original content bytes retained inline per string.
pub const DEFAULT_MAX_INLINE_BYTES: usize = 64 * 1024;

/// Controls which parts of a session are included in an export.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ExportOptions {
    /// Include the event log in addition to the session snapshot and its messages.
    pub include_events: bool,
    /// Maximum number of original content bytes retained inline per string, after redaction.
    /// Larger strings are replaced by a UTF-8-safe preview and an artifact reference. The reference
    /// marker itself is not included in this budget. Zero externalizes every non-empty string.
    pub max_inline_bytes: usize,
}

impl Default for ExportOptions {
    fn default() -> Self {
        Self { include_events: false, max_inline_bytes: DEFAULT_MAX_INLINE_BYTES }
    }
}

/// A caller-supplied hook for removing secrets from exported text.
///
/// The hook is applied to message content, free-form JSON values, event payloads, paths, and other
/// descriptive strings. Opaque UUIDs and enum tags are left intact so the transcript schema remains
/// valid. It is called before either format is rendered.
pub trait SecretRedactor {
    fn redact(&self, text: &str) -> String;
}

impl<F> SecretRedactor for F
where
    F: Fn(&str) -> String,
{
    fn redact(&self, text: &str) -> String {
        self(text)
    }
}

/// A redaction hook that leaves the transcript unchanged.
#[derive(Clone, Copy, Debug, Default)]
pub struct NoRedaction;

impl SecretRedactor for NoRedaction {
    fn redact(&self, text: &str) -> String {
        text.to_owned()
    }
}

/// A rendered transcript. JSON and Markdown both end in a newline.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TranscriptExport {
    pub content: String,
    /// Full, redacted contents for oversized strings. Callers choose where to write these files;
    /// each file name is relative and unique within this export.
    pub artifacts: Vec<ExportArtifact>,
}

/// A stable reference embedded in JSON and Markdown in place of an oversized string.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct ArtifactReference {
    pub file_name: String,
    /// The UTF-8 byte length of the complete artifact after redaction.
    pub byte_len: usize,
}

/// An externalized string and the reference that points to it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ExportArtifact {
    pub reference: ArtifactReference,
    pub contents: String,
}

#[derive(Debug, Error)]
#[error("failed to serialize session transcript: {0}")]
pub struct ExportError(#[from] serde_json::Error);

/// Export a session as stable, pretty-printed JSON.
///
/// Events are sorted by sequence, timestamp, and ID before rendering, making output independent of
/// the store's iteration order. Message order is preserved.
pub fn export_json(
    session: &Session,
    events: &[Event],
    options: ExportOptions,
    redactor: &dyn SecretRedactor,
) -> Result<TranscriptExport, ExportError> {
    let prepared = PreparedTranscript::new(session, events, options, redactor);
    let references = prepared.references();
    let transcript = JsonTranscript {
        schema_version: TRANSCRIPT_SCHEMA_VERSION,
        session: &prepared.session,
        events: prepared.events.as_deref(),
        artifacts: &references,
    };
    let mut content = serde_json::to_string_pretty(&transcript)?;
    content.push('\n');
    Ok(TranscriptExport { content, artifacts: prepared.artifacts })
}

/// Export a session as a human-readable Markdown transcript.
///
/// Events are sorted by sequence, timestamp, and ID before rendering, making output independent of
/// the store's iteration order. Message order is preserved.
pub fn export_markdown(
    session: &Session,
    events: &[Event],
    options: ExportOptions,
    redactor: &dyn SecretRedactor,
) -> Result<TranscriptExport, ExportError> {
    let prepared = PreparedTranscript::new(session, events, options, redactor);
    let mut markdown = MarkdownWriter::default();
    markdown.session(&prepared.session);
    if let Some(events) = &prepared.events {
        markdown.events(events)?;
    }
    markdown.artifacts(&prepared.artifacts);
    Ok(TranscriptExport { content: markdown.output, artifacts: prepared.artifacts })
}

#[derive(Serialize)]
struct JsonTranscript<'a> {
    schema_version: u32,
    session: &'a Session,
    #[serde(skip_serializing_if = "Option::is_none")]
    events: Option<&'a [Event]>,
    artifacts: &'a [ArtifactReference],
}

struct PreparedTranscript {
    session: Session,
    events: Option<Vec<Event>>,
    artifacts: Vec<ExportArtifact>,
}

impl PreparedTranscript {
    fn references(&self) -> Vec<ArtifactReference> {
        self.artifacts.iter().map(|artifact| artifact.reference.clone()).collect()
    }

    fn new(
        session: &Session,
        events: &[Event],
        options: ExportOptions,
        redactor: &dyn SecretRedactor,
    ) -> Self {
        let mut session = session.clone();
        let mut events = options.include_events.then(|| events.to_vec());
        if let Some(events) = &mut events {
            events.sort_by_key(|event| (event.sequence, event.timestamp, event.id));
        }
        let mut preparer = Preparer {
            redactor,
            max_inline_bytes: options.max_inline_bytes,
            artifacts: Vec::new(),
        };
        preparer.session(&mut session);
        if let Some(events) = &mut events {
            for event in events {
                preparer.event(event);
            }
        }
        Self { session, events, artifacts: preparer.artifacts }
    }
}

struct Preparer<'a> {
    redactor: &'a dyn SecretRedactor,
    max_inline_bytes: usize,
    artifacts: Vec<ExportArtifact>,
}

impl Preparer<'_> {
    fn session(&mut self, session: &mut Session) {
        self.text(&mut session.title);
        self.path(&mut session.workspace);
        self.text(&mut session.model);
        for message in &mut session.messages {
            self.message(message);
        }
    }

    fn event(&mut self, event: &mut Event) {
        match &mut event.kind {
            EventKind::SessionCreated { title, workspace, model } => {
                self.text(title);
                self.path(workspace);
                self.text(model);
            }
            EventKind::RunStarted { model } => self.text(model),
            EventKind::RunFinished { .. } | EventKind::RunCancelled => {}
            EventKind::Message(message) => self.message(message),
            EventKind::TextDelta { delta, .. } | EventKind::ReasoningDelta { delta, .. } => {
                self.text(delta);
            }
            EventKind::ToolCallStarted(call) => self.tool_call(call),
            EventKind::ToolCallFinished(result) => self.tool_result(result),
            EventKind::ApprovalRequested { call_id, reason } => {
                self.text(&mut call_id.0);
                self.text(reason);
            }
            EventKind::ApprovalResolved { call_id, .. } => self.text(&mut call_id.0),
            EventKind::Warning { message } | EventKind::Error { message, .. } => self.text(message),
            EventKind::Checkpoint { label } => self.text(label),
        }
    }

    fn message(&mut self, message: &mut Message) {
        for part in &mut message.content {
            match part {
                harness_core::ContentPart::Text { text } => self.text(text),
                harness_core::ContentPart::Image { media_type, data } => {
                    self.text(media_type);
                    self.text(data);
                }
            }
        }
        for call in &mut message.tool_calls {
            self.tool_call(call);
        }
        if let Some(call_id) = &mut message.tool_call_id {
            self.text(&mut call_id.0);
        }
        if let Some(name) = &mut message.name {
            self.text(name);
        }
        self.value(&mut message.metadata);
    }

    fn tool_call(&mut self, call: &mut ToolCall) {
        self.text(&mut call.id.0);
        self.text(&mut call.name);
        self.value(&mut call.arguments);
    }

    fn tool_result(&mut self, result: &mut ToolResult) {
        self.text(&mut result.call_id.0);
        self.text(&mut result.output);
        self.value(&mut result.structured);
    }

    fn value(&mut self, value: &mut Value) {
        match value {
            Value::String(text) => self.text(text),
            Value::Array(values) => {
                for value in values {
                    self.value(value);
                }
            }
            Value::Object(values) => {
                for value in values.values_mut() {
                    self.value(value);
                }
            }
            Value::Null | Value::Bool(_) | Value::Number(_) => {}
        }
    }

    fn path(&mut self, path: &mut PathBuf) {
        let mut text = path.to_string_lossy().into_owned();
        self.text(&mut text);
        *path = PathBuf::from(text);
    }

    fn text(&mut self, text: &mut String) {
        let redacted = self.redactor.redact(text);
        if redacted.len() <= self.max_inline_bytes {
            *text = redacted;
            return;
        }

        let reference = ArtifactReference {
            file_name: format!("artifact-{:04}.txt", self.artifacts.len() + 1),
            byte_len: redacted.len(),
        };
        let mut preview_end = self.max_inline_bytes;
        while !redacted.is_char_boundary(preview_end) {
            preview_end -= 1;
        }
        let preview = &redacted[..preview_end];
        *text = format!(
            "{preview}\n\n[Full content exported as {} ({} bytes)]",
            reference.file_name, reference.byte_len
        );
        self.artifacts.push(ExportArtifact { reference, contents: redacted });
    }
}

#[derive(Default)]
struct MarkdownWriter {
    output: String,
}

impl MarkdownWriter {
    fn session(&mut self, session: &Session) {
        self.line("# Session transcript");
        self.blank();
        self.line(&format!("- **Title:** {}", inline(&session.title)));
        self.line(&format!("- **Session ID:** `{}`", session.id));
        self.line(&format!("- **Status:** {:?}", session.status));
        self.line(&format!("- **Model:** {}", inline(&session.model)));
        self.line(&format!("- **Workspace:** {}", inline(&session.workspace.to_string_lossy())));
        self.line(&format!("- **Created:** {}", session.created_at.to_rfc3339()));
        self.line(&format!("- **Updated:** {}", session.updated_at.to_rfc3339()));
        self.line(&format!(
            "- **Usage:** {} input tokens, {} output tokens",
            session.usage.input_tokens, session.usage.output_tokens
        ));
        self.blank();
        self.line("## Messages");
        self.blank();
        if session.messages.is_empty() {
            self.line("_No messages._");
            self.blank();
        }
        for (index, message) in session.messages.iter().enumerate() {
            self.message(index, message);
        }
    }

    fn message(&mut self, index: usize, message: &Message) {
        self.line(&format!("### {}. {:?}", index + 1, message.role));
        self.blank();
        self.line(&format!("`{}` · {}", message.id, message.created_at.to_rfc3339()));
        self.blank();
        if let Some(name) = &message.name {
            self.line(&format!("**Tool:** {}", inline(name)));
            self.blank();
        }
        if let Some(call_id) = &message.tool_call_id {
            self.line(&format!("**Tool call ID:** {}", inline(&call_id.0)));
            self.blank();
        }
        for part in &message.content {
            match part {
                harness_core::ContentPart::Text { text } => self.fenced("text", text),
                harness_core::ContentPart::Image { media_type, data } => {
                    self.line(&format!("**Image ({}) — base64 data**", inline(media_type)));
                    self.blank();
                    self.fenced("text", data);
                }
            }
        }
        for call in &message.tool_calls {
            self.line(&format!("#### Tool call: {}", inline(&call.name)));
            self.blank();
            self.line(&format!("**Call ID:** {}", inline(&call.id.0)));
            self.blank();
            let arguments = serde_json::to_string_pretty(&call.arguments)
                .expect("serializing a JSON value cannot fail");
            self.fenced("json", &arguments);
        }
        if !message.metadata.is_null() {
            self.line("**Metadata**");
            self.blank();
            let metadata = serde_json::to_string_pretty(&message.metadata)
                .expect("serializing a JSON value cannot fail");
            self.fenced("json", &metadata);
        }
    }

    fn events(&mut self, events: &[Event]) -> Result<(), ExportError> {
        self.line("## Events");
        self.blank();
        if events.is_empty() {
            self.line("_No events._");
            self.blank();
            return Ok(());
        }
        for event in events {
            self.line(&format!("### Event {} — sequence {}", event.id, event.sequence));
            self.blank();
            self.line(&format!("**Timestamp:** {}", event.timestamp.to_rfc3339()));
            if let Some(run_id) = event.run_id {
                self.line(&format!("**Run ID:** `{run_id}`"));
            }
            self.blank();
            let json = serde_json::to_string_pretty(event)?;
            self.fenced("json", &json);
        }
        Ok(())
    }

    fn artifacts(&mut self, artifacts: &[ExportArtifact]) {
        if artifacts.is_empty() {
            return;
        }
        self.line("## Artifacts");
        self.blank();
        for artifact in artifacts {
            let reference = &artifact.reference;
            self.line(&format!(
                "- [`{0}`]({0}) — {1} bytes",
                reference.file_name, reference.byte_len
            ));
        }
        self.blank();
    }

    fn fenced(&mut self, language: &str, content: &str) {
        let mut longest_run = 0;
        let mut current_run = 0;
        for character in content.chars() {
            if character == '`' {
                current_run += 1;
                longest_run = longest_run.max(current_run);
            } else {
                current_run = 0;
            }
        }
        let fence = "`".repeat(3.max(longest_run + 1));
        self.line(&format!("{fence}{language}"));
        self.line(content);
        self.line(&fence);
        self.blank();
    }

    fn line(&mut self, line: &str) {
        self.output.push_str(line);
        self.output.push('\n');
    }

    fn blank(&mut self) {
        self.output.push('\n');
    }
}

fn inline(text: &str) -> String {
    text.replace('\\', "\\\\").replace('`', "\\`").replace(['\r', '\n'], " ")
}

#[cfg(test)]
mod tests {
    use chrono::{TimeZone, Utc};
    use harness_core::{EventKind, Message};
    use serde_json::json;

    use super::*;

    fn session() -> Session {
        let mut session = Session::new("/workspace".into(), "test-model");
        session.title = "A session".into();
        session.created_at = Utc.timestamp_opt(1_700_000_000, 0).unwrap();
        session.updated_at = session.created_at;
        session.messages.push(Message::user("Hello"));
        session
    }

    #[test]
    fn json_is_versioned_and_events_are_opt_in_and_sorted() {
        let session = session();
        let first = Event::new(session.id, 1, EventKind::RunStarted { model: "test-model".into() });
        let second = Event::new(session.id, 2, EventKind::RunCancelled);
        let options = ExportOptions { include_events: true, ..ExportOptions::default() };

        let forward =
            export_json(&session, &[first.clone(), second.clone()], options, &NoRedaction).unwrap();
        let reversed = export_json(&session, &[second, first], options, &NoRedaction).unwrap();
        assert_eq!(forward, reversed);
        assert!(forward.content.ends_with('\n'));
        let value: Value = serde_json::from_str(&forward.content).unwrap();
        assert_eq!(value["schema_version"], TRANSCRIPT_SCHEMA_VERSION);
        assert_eq!(value["events"][0]["sequence"], 1);
        assert_eq!(value["events"][1]["sequence"], 2);
        assert_eq!(value["artifacts"], json!([]));

        let without_events =
            export_json(&session, &[], ExportOptions::default(), &NoRedaction).unwrap();
        let value: Value = serde_json::from_str(&without_events.content).unwrap();
        assert!(value.get("events").is_none());
    }

    #[test]
    fn redaction_recurses_through_messages_events_and_json_values() {
        let mut session = session();
        session.title = "token=hunter2".into();
        let mut message = Message::assistant("hunter2");
        message.metadata = json!({"nested": ["hunter2"]});
        message.tool_calls.push(ToolCall::new("read_hunter2", json!({"path": "hunter2"})));
        session.messages.push(message);
        let event = Event::new(
            session.id,
            1,
            EventKind::ToolCallFinished(ToolResult::success(
                "call-hunter2".into(),
                "output hunter2",
            )),
        );
        let redactor = |text: &str| text.replace("hunter2", "[redacted]");

        for export in [
            export_json(
                &session,
                std::slice::from_ref(&event),
                ExportOptions { include_events: true, ..ExportOptions::default() },
                &redactor,
            )
            .unwrap(),
            export_markdown(
                &session,
                &[event],
                ExportOptions { include_events: true, ..ExportOptions::default() },
                &redactor,
            )
            .unwrap(),
        ] {
            assert!(!export.content.contains("hunter2"));
            assert!(export.content.contains("[redacted]"));
        }
    }

    #[test]
    fn markdown_has_a_readable_transcript_and_optional_event_log() {
        let session = session();
        let without_events =
            export_markdown(&session, &[], ExportOptions::default(), &NoRedaction).unwrap();
        assert!(without_events.content.starts_with("# Session transcript\n"));
        assert!(without_events.content.contains("### 1. User\n"));
        assert!(without_events.content.contains("Hello\n"));
        assert!(!without_events.content.contains("## Events"));

        let event = Event::new(session.id, 1, EventKind::Checkpoint { label: "saved".into() });
        let with_events = export_markdown(
            &session,
            &[event],
            ExportOptions { include_events: true, ..ExportOptions::default() },
            &NoRedaction,
        )
        .unwrap();
        assert!(with_events.content.contains("## Events\n"));
        assert!(with_events.content.contains("\"type\": \"checkpoint\""));
    }

    #[test]
    fn oversized_unicode_text_uses_a_bounded_preview_and_artifact() {
        let mut session = session();
        session.title.clear();
        session.model.clear();
        session.workspace.clear();
        session.messages.clear();
        session.messages.push(Message::user("éééé"));
        let options = ExportOptions { max_inline_bytes: 5, ..ExportOptions::default() };

        let json = export_json(&session, &[], options, &NoRedaction).unwrap();
        assert_eq!(json.artifacts.len(), 1);
        let artifact = &json.artifacts[0];
        assert_eq!(artifact.reference.file_name, "artifact-0001.txt");
        assert_eq!(artifact.reference.byte_len, 8);
        assert_eq!(artifact.contents, "éééé");
        let value: Value = serde_json::from_str(&json.content).unwrap();
        let text = value["session"]["messages"][0]["content"][0]["text"].as_str().unwrap();
        let preview = text.split("\n\n").next().unwrap();
        assert_eq!(preview, "éé");
        assert!(preview.len() <= options.max_inline_bytes);
        assert!(text.contains("artifact-0001.txt"));
        assert_eq!(value["artifacts"][0]["file_name"], "artifact-0001.txt");
        assert_eq!(value["artifacts"][0]["byte_len"], 8);

        let markdown = export_markdown(&session, &[], options, &NoRedaction).unwrap();
        assert_eq!(markdown.artifacts, json.artifacts);
        assert!(markdown.content.contains("[`artifact-0001.txt`](artifact-0001.txt)"));
        assert!(!markdown.content.contains("éééé"));
    }

    #[test]
    fn artifacts_contain_only_redacted_content() {
        let mut session = session();
        session.messages.clear();
        session.messages.push(Message::user("token=hunter2"));
        let options = ExportOptions { max_inline_bytes: 8, ..ExportOptions::default() };
        let redactor = |text: &str| text.replace("hunter2", "[redacted]");

        let export = export_json(&session, &[], options, &redactor).unwrap();
        assert!(!export.content.contains("hunter2"));
        assert!(!export.artifacts.is_empty());
        assert!(export.artifacts.iter().all(|artifact| !artifact.contents.contains("hunter2")));
        assert!(export.artifacts.iter().any(|artifact| artifact.contents.contains("[redacted]")));
    }

    #[test]
    fn artifact_numbering_is_independent_of_event_input_order() {
        let session = session();
        let first = Event::new(
            session.id,
            1,
            EventKind::TextDelta { message_id: session.messages[0].id, delta: "a".repeat(32) },
        );
        let second = Event::new(session.id, 2, EventKind::Warning { message: "b".repeat(32) });
        let options = ExportOptions { include_events: true, max_inline_bytes: 8 };

        let forward =
            export_json(&session, &[first.clone(), second.clone()], options, &NoRedaction).unwrap();
        let reversed = export_json(&session, &[second, first], options, &NoRedaction).unwrap();
        assert_eq!(forward, reversed);
        assert!(forward.artifacts.len() >= 2);
    }

    #[test]
    fn markdown_fences_cannot_be_closed_by_message_content() {
        let mut session = session();
        session.messages.push(Message::assistant("before\n```json\nafter"));
        let export =
            export_markdown(&session, &[], ExportOptions::default(), &NoRedaction).unwrap();
        assert!(export.content.contains("````text\nbefore\n```json\nafter\n````\n"));
    }
}
