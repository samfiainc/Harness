//! Interactive approval prompts on a plain terminal.

use std::sync::Arc;

use async_trait::async_trait;
use harness_runtime::{ApprovalHandler, ApprovalRequest, ApprovalResponse};
use serde_json::Value;

use crate::{input::Input, render::Style};

const MAX_PREVIEW_LINES: usize = 24;
const MAX_PREVIEW_LINE_CHARS: usize = 160;

/// Asks on stderr and reads the answer from the shared stdin reader.
pub struct TerminalApprovals {
    style: Style,
    input: Arc<Input>,
}

impl TerminalApprovals {
    /// `Some` only when a person can actually answer.
    #[must_use]
    pub fn if_interactive(style: Style, input: Arc<Input>) -> Option<Self> {
        input.is_interactive().then_some(Self { style, input })
    }
}

#[async_trait]
impl ApprovalHandler for TerminalApprovals {
    async fn request(&self, request: ApprovalRequest) -> ApprovalResponse {
        match self.input.read_line(render_request(&request, self.style)).await {
            Some(line) => parse_answer(&line),
            // End of input means nobody is there to approve.
            None => ApprovalResponse::Deny { feedback: None },
        }
    }
}

/// Interpret one typed line. Anything that is not a recognised yes/always/no
/// is treated as a denial carrying the text as feedback for the model.
#[must_use]
pub fn parse_answer(line: &str) -> ApprovalResponse {
    let answer = line.trim();
    match answer.to_ascii_lowercase().as_str() {
        "y" | "yes" | "ok" | "1" => ApprovalResponse::AllowOnce,
        "a" | "always" | "2" => ApprovalResponse::AllowAlways,
        "" | "n" | "no" | "3" => ApprovalResponse::Deny { feedback: None },
        _ => ApprovalResponse::Deny { feedback: Some(answer.to_owned()) },
    }
}

/// The full prompt text, ending without a newline so the answer is typed inline.
#[must_use]
pub fn render_request(request: &ApprovalRequest, style: Style) -> String {
    let mut text = format!(
        "\n{} {} wants to run ({})\n",
        style.yellow("?"),
        style.bold(&request.call.name),
        request.reason
    );
    // A patch names its files deep inside its text, where a long patch would
    // push them out of the bounded preview: list them first.
    if harness_runtime::touched_paths(&request.call).is_some() {
        let files = request.subject.as_deref().unwrap_or("(patch could not be read)");
        text.push_str(&format!("  {}\n", style.bold(&format!("files: {files}"))));
    }
    for line in preview_lines(&request.call.arguments) {
        text.push_str(&format!("  {}\n", style.dim(&line)));
    }
    text.push_str(&format!(
        "  {}es · {}lways this session · {}o · or type what to do instead: ",
        style.bold("[y]"),
        style.bold("[a]"),
        style.bold("[n]"),
    ));
    text
}

fn preview_lines(arguments: &Value) -> Vec<String> {
    let mut lines = Vec::new();
    match arguments {
        Value::Object(map) => {
            // Short fields (the path, the command) first, so a large payload
            // can never push them out of the bounded preview.
            let (blocks, scalars): (Vec<_>, Vec<_>) = map.iter().partition(
                |(_, value)| matches!(value, Value::String(text) if text.contains('\n')),
            );
            for (key, value) in scalars {
                match value {
                    Value::String(text) => lines.push(format!("{key}: {text}")),
                    other => lines.push(format!("{key}: {other}")),
                }
            }
            for (key, value) in blocks {
                lines.push(format!("{key}:"));
                lines.extend(
                    value.as_str().unwrap_or_default().lines().map(|line| format!("  {line}")),
                );
            }
        }
        other => lines.push(other.to_string()),
    }
    let total = lines.len();
    let mut lines: Vec<String> = lines
        .into_iter()
        .take(MAX_PREVIEW_LINES)
        .map(|line| {
            if line.chars().count() > MAX_PREVIEW_LINE_CHARS {
                let mut clipped: String = line.chars().take(MAX_PREVIEW_LINE_CHARS - 1).collect();
                clipped.push('…');
                clipped
            } else {
                line
            }
        })
        .collect();
    if total > MAX_PREVIEW_LINES {
        lines.push(format!("… {} more lines", total - MAX_PREVIEW_LINES));
    }
    lines
}

#[cfg(test)]
mod tests {
    use harness_core::{ToolCall, ToolKind};
    use serde_json::json;

    use super::*;

    #[test]
    fn answers_map_to_decisions_and_free_text_becomes_feedback() {
        assert_eq!(parse_answer("y\n"), ApprovalResponse::AllowOnce);
        assert_eq!(parse_answer(" YES "), ApprovalResponse::AllowOnce);
        assert_eq!(parse_answer("a"), ApprovalResponse::AllowAlways);
        assert_eq!(parse_answer("\n"), ApprovalResponse::Deny { feedback: None });
        assert_eq!(parse_answer("No"), ApprovalResponse::Deny { feedback: None });
        assert_eq!(
            parse_answer("use the staging db\n"),
            ApprovalResponse::Deny { feedback: Some("use the staging db".into()) }
        );
    }

    #[test]
    fn prompt_previews_arguments_and_bounds_large_payloads() {
        let content = (0..100).map(|n| format!("line {n}")).collect::<Vec<_>>().join("\n");
        let request = ApprovalRequest {
            session_id: harness_core::SessionId::new(),
            call: ToolCall::new(
                "write_file",
                json!({"path": "notes.md", "content": content, "wide": "x".repeat(500)}),
            ),
            kind: ToolKind::Edit,
            reason: "edit tool requires approval".into(),
            subject: Some("notes.md".into()),
        };
        let prompt = render_request(&request, Style::plain());
        assert!(prompt.contains("write_file wants to run (edit tool requires approval)"));
        assert!(prompt.contains("path: notes.md"));
        assert!(prompt.contains("more lines"));
        assert!(prompt.lines().count() <= MAX_PREVIEW_LINES + 4);
        assert!(prompt.lines().all(|line| line.chars().count() <= MAX_PREVIEW_LINE_CHARS + 4));
        assert!(prompt.ends_with("instead: "));
    }

    #[test]
    fn prompt_lists_every_file_a_patch_touches_before_the_patch() {
        let body = (0..100).map(|n| format!("+line {n}")).collect::<Vec<_>>().join("\n");
        let patch = format!(
            "*** Begin Patch\n*** Add File: a.txt\n{body}\n*** Delete File: secrets/b.txt\n*** End Patch"
        );
        let call = ToolCall::new("apply_patch", json!({ "patch": patch }));
        let request = ApprovalRequest {
            session_id: harness_core::SessionId::new(),
            subject: harness_runtime::call_subject(&call),
            call,
            kind: ToolKind::Edit,
            reason: "edit tool requires approval".into(),
        };
        let prompt = render_request(&request, Style::plain());
        let files = prompt.lines().nth(2).unwrap();
        assert_eq!(files.trim(), "files: a.txt, secrets/b.txt");
    }
}
