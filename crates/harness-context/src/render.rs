//! Deterministic serialisation of transcript messages for the summariser.

use std::fmt::Write as _;

use harness_core::{ContentPart, Message, Role};

use crate::{transcript::tool_result_is_error, truncate::truncate_middle};

/// Per-message size caps applied while rendering.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct RenderLimits {
    /// Cap on the text of a user, assistant or system message.
    pub message_tokens: u64,
    /// Cap on the text of a tool result.
    pub tool_result_tokens: u64,
    /// Cap on the serialised arguments of one tool call.
    pub arguments_tokens: u64,
}

fn push_capped(out: &mut String, text: &str, max_tokens: u64) {
    match truncate_middle(text, max_tokens) {
        Some(shortened) => out.push_str(&shortened),
        None => out.push_str(text),
    }
    if !out.ends_with('\n') {
        out.push('\n');
    }
}

fn push_content(out: &mut String, message: &Message, max_tokens: u64) {
    let text = message.text();
    if !text.trim().is_empty() {
        push_capped(out, &text, max_tokens);
    }
    for part in &message.content {
        if let ContentPart::Image { media_type, .. } = part {
            let _ = writeln!(out, "[image: {media_type}]");
        }
    }
}

/// Appends one message to `out` in the tagged plain-text form the summary
/// prompt uses. Identical input always produces identical output.
pub(crate) fn render_message(out: &mut String, message: &Message, limits: &RenderLimits) {
    if message.role == Role::Tool {
        let name = message.name.as_deref().unwrap_or("tool");
        let status = if tool_result_is_error(message) { "error" } else { "ok" };
        let _ = writeln!(out, "<tool_result name=\"{name}\" status=\"{status}\">");
        push_content(out, message, limits.tool_result_tokens);
        out.push_str("</tool_result>\n");
        return;
    }
    let role = match message.role {
        Role::System => "system",
        Role::User => "user",
        Role::Assistant | Role::Tool => "assistant",
    };
    let _ = writeln!(out, "<message role=\"{role}\">");
    push_content(out, message, limits.message_tokens);
    for call in &message.tool_calls {
        let _ = write!(out, "<tool_call name=\"{}\">", call.name);
        let arguments = call.arguments.to_string();
        match truncate_middle(&arguments, limits.arguments_tokens) {
            Some(shortened) => out.push_str(shortened.trim_end()),
            None => out.push_str(&arguments),
        }
        out.push_str("</tool_call>\n");
    }
    out.push_str("</message>\n");
}

/// Renders a run of messages.
#[cfg(test)]
pub(crate) fn render_messages(messages: &[Message], limits: &RenderLimits) -> String {
    let mut out = String::new();
    for message in messages {
        render_message(&mut out, message, limits);
    }
    out
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::{
        testkit::{call, result},
        tokens::estimate_text,
    };

    const LIMITS: RenderLimits =
        RenderLimits { message_tokens: 200, tool_result_tokens: 100, arguments_tokens: 40 };

    #[test]
    fn renders_every_role_with_calls_and_status() {
        let mut image = Message::user("see screenshot");
        image.content.push(ContentPart::Image { media_type: "image/png".into(), data: "A".into() });
        let messages = vec![
            image,
            Message::assistant("reading").with_tool_calls(vec![
                call("a", "read_file", json!({"path": "a.rs"})),
                call("b", "run_command", json!({"command": "make"})),
            ]),
            result("a", "read_file", "fn a() {}", false),
            result("b", "run_command", "exit 2", true),
            Message::assistant(""),
        ];
        assert_eq!(
            render_messages(&messages, &LIMITS),
            "<message role=\"user\">\nsee screenshot\n[image: image/png]\n</message>\n\
             <message role=\"assistant\">\nreading\n\
             <tool_call name=\"read_file\">{\"path\":\"a.rs\"}</tool_call>\n\
             <tool_call name=\"run_command\">{\"command\":\"make\"}</tool_call>\n</message>\n\
             <tool_result name=\"read_file\" status=\"ok\">\nfn a() {}\n</tool_result>\n\
             <tool_result name=\"run_command\" status=\"error\">\nexit 2\n</tool_result>\n\
             <message role=\"assistant\">\n</message>\n"
        );
    }

    #[test]
    fn oversized_parts_are_capped_independently() {
        let long = "word ".repeat(5_000);
        let messages = vec![
            Message::user(long.clone()),
            Message::assistant("").with_tool_calls(vec![call(
                "a",
                "write_file",
                json!({"path": "a", "content": long}),
            )]),
            result("a", "write_file", long.clone(), false),
        ];
        let rendered = render_messages(&messages, &LIMITS);
        assert!(estimate_text(&rendered) < 200 + 100 + 40 + 80, "{}", estimate_text(&rendered));
        assert_eq!(rendered.matches("omitted …]").count(), 3);
        assert!(rendered.contains("</tool_call>\n</message>\n<tool_result"));
        assert_eq!(rendered, render_messages(&messages, &LIMITS));
    }

    #[test]
    fn unnamed_tool_results_get_a_generic_name() {
        let mut message = result("a", "x", "out", false);
        message.name = None;
        assert!(render_messages(&[message], &LIMITS).starts_with("<tool_result name=\"tool\""));
    }
}
