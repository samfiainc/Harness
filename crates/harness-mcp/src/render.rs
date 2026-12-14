//! Turning MCP results into bounded text for a model plus compact structured metadata.

use serde_json::{Value, json};

use crate::{CallToolResult, ReadResourceResult, ResourceContents};

/// At most this many content blocks are described in the structured summary.
const MAX_DESCRIBED_BLOCKS: usize = 64;
const EMPTY_RESULT: &str = "(the tool returned no content)";

/// A tool result reduced to what a model and the session log need.
#[derive(Clone, Debug, PartialEq)]
pub struct RenderedToolResult {
    /// Model-facing text, never longer than the requested bound.
    pub text: String,
    /// `{"isError", "content": [block metadata…], "structuredContent"?}`. Binary payloads and
    /// text are summarized by size rather than repeated, and `structuredContent` is included
    /// only when it fits the same bound as the text.
    pub structured: Value,
    /// Whether `text` was cut short or `structuredContent` was left out for size.
    pub truncated: bool,
    /// The server's `isError` flag: the tool ran and reported a failure.
    pub is_error: bool,
}

/// Render a `tools/call` result into at most `max_bytes` of text.
///
/// Text blocks are joined with newlines. Images, audio and binary resources are replaced by a
/// one-line placeholder naming their type and size, since base64 in a transcript helps nobody.
/// When there is no text at all, `structuredContent` is rendered as JSON instead.
#[must_use]
pub fn render_tool_result(result: &CallToolResult, max_bytes: usize) -> RenderedToolResult {
    let mut parts = Vec::with_capacity(result.content.len());
    let mut described = Vec::new();
    for block in &result.content {
        let (text, description) = render_block(block);
        parts.push(text);
        if described.len() < MAX_DESCRIBED_BLOCKS {
            described.push(description);
        }
    }
    let mut text = parts.join("\n");
    if text.trim().is_empty() {
        text = match &result.structured_content {
            Some(structured) => {
                serde_json::to_string_pretty(structured).unwrap_or_else(|_| structured.to_string())
            }
            None => EMPTY_RESULT.to_owned(),
        };
    }
    let (text, mut truncated) = truncate_text(text, max_bytes);

    let mut structured = json!({
        "isError": result.is_error,
        "content": described,
    });
    if result.content.len() > MAX_DESCRIBED_BLOCKS {
        structured["contentBlocks"] = json!(result.content.len());
    }
    if let Some(content) = &result.structured_content {
        if content.to_string().len() <= max_bytes {
            structured["structuredContent"] = content.clone();
        } else {
            structured["structuredContentOmitted"] = json!(true);
            truncated = true;
        }
    }
    RenderedToolResult { text, structured, truncated, is_error: result.is_error }
}

fn render_block(block: &Value) -> (String, Value) {
    let field = |name: &str| block.get(name).and_then(Value::as_str);
    let mime = field("mimeType").unwrap_or("unknown type");
    match field("type") {
        Some("text") => {
            let text = field("text").unwrap_or_default();
            (text.to_owned(), json!({ "type": "text", "bytes": text.len() }))
        }
        Some(kind @ ("image" | "audio")) => {
            let bytes = field("data").map_or(0, str::len);
            (
                format!("[{kind}: {mime}, {bytes} bytes of base64 data omitted]"),
                json!({ "type": kind, "mimeType": mime, "base64Bytes": bytes }),
            )
        }
        Some("resource") => match serde_json::from_value::<ResourceContents>(
            block.get("resource").cloned().unwrap_or(Value::Null),
        ) {
            Ok(contents) => {
                let (text, mut description) = render_contents(&contents);
                description["type"] = json!("resource");
                (text, description)
            }
            Err(_) => (
                "[resource: malformed embedded resource]".to_owned(),
                json!({ "type": "resource", "malformed": true }),
            ),
        },
        Some("resource_link") => {
            let uri = field("uri").unwrap_or("unknown URI");
            let mut line = format!("[resource link: {uri}");
            if let Some(name) = field("name").filter(|name| !name.is_empty()) {
                line.push_str(&format!(" ({name})"));
            }
            if let Some(description) = field("description").filter(|text| !text.is_empty()) {
                line.push_str(&format!(": {description}"));
            }
            line.push(']');
            (line, json!({ "type": "resource_link", "uri": uri }))
        }
        Some(other) => (
            format!("[unsupported content block of type {other:?}]"),
            json!({ "type": other, "unsupported": true }),
        ),
        None => (
            "[content block without a type]".to_owned(),
            json!({ "type": Value::Null, "unsupported": true }),
        ),
    }
}

fn render_contents(contents: &ResourceContents) -> (String, Value) {
    let mime = contents.mime_type.as_deref().unwrap_or("unknown type");
    match (&contents.text, &contents.blob) {
        (Some(text), _) => (
            format!("[resource: {}]\n{text}", contents.uri),
            json!({ "uri": contents.uri, "mimeType": contents.mime_type, "bytes": text.len() }),
        ),
        (None, Some(blob)) => (
            format!(
                "[resource: {} ({mime}), {} bytes of base64 data omitted]",
                contents.uri,
                blob.len()
            ),
            json!({ "uri": contents.uri, "mimeType": contents.mime_type, "base64Bytes": blob.len() }),
        ),
        (None, None) => (
            format!("[resource: {} is empty]", contents.uri),
            json!({ "uri": contents.uri, "mimeType": contents.mime_type, "bytes": 0 }),
        ),
    }
}

/// Render a `resources/read` result into at most `max_bytes` of text.
#[must_use]
pub fn render_resource(result: &ReadResourceResult, max_bytes: usize) -> RenderedToolResult {
    let mut parts = Vec::with_capacity(result.contents.len());
    let mut described = Vec::new();
    for contents in &result.contents {
        let (text, description) = match (&contents.text, result.contents.len()) {
            // A single text resource is returned verbatim, without a header line.
            (Some(text), 1) => (text.clone(), render_contents(contents).1),
            _ => render_contents(contents),
        };
        parts.push(text);
        if described.len() < MAX_DESCRIBED_BLOCKS {
            described.push(description);
        }
    }
    let text = if parts.is_empty() {
        "(the resource has no contents)".to_owned()
    } else {
        parts.join("\n")
    };
    let (text, truncated) = truncate_text(text, max_bytes);
    RenderedToolResult {
        text,
        structured: json!({ "contents": described }),
        truncated,
        is_error: false,
    }
}

/// Cut `text` to at most `max_bytes` on a character boundary, ending with a note that says how
/// much was kept whenever there is room for one.
#[must_use]
pub fn truncate_text(mut text: String, max_bytes: usize) -> (String, bool) {
    if text.len() <= max_bytes {
        return (text, false);
    }
    let total = text.len();
    let boundary = |text: &str, mut index: usize| {
        while !text.is_char_boundary(index) {
            index -= 1;
        }
        index
    };
    // The note's length depends on the digits of the kept size, so reserve for the worst case.
    let reserved = format!("\n[output truncated: showing {total} of {total} bytes]").len();
    if max_bytes <= reserved {
        text.truncate(boundary(&text, max_bytes));
        return (text, true);
    }
    let kept = boundary(&text, max_bytes - reserved);
    text.truncate(kept);
    text.push_str(&format!("\n[output truncated: showing {kept} of {total} bytes]"));
    (text, true)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn result(content: Value) -> CallToolResult {
        serde_json::from_value(json!({ "content": content })).unwrap()
    }

    #[test]
    fn text_blocks_are_joined_and_summarized() {
        let rendered = render_tool_result(
            &result(json!([
                { "type": "text", "text": "first" },
                { "type": "text", "text": "second" }
            ])),
            1024,
        );
        assert_eq!(rendered.text, "first\nsecond");
        assert!(!rendered.truncated);
        assert!(!rendered.is_error);
        assert_eq!(
            rendered.structured,
            json!({ "isError": false, "content": [
                { "type": "text", "bytes": 5 }, { "type": "text", "bytes": 6 }
            ] })
        );
    }

    #[test]
    fn binary_and_linked_content_becomes_placeholders() {
        let rendered = render_tool_result(
            &result(json!([
                { "type": "text", "text": "see attachments" },
                { "type": "image", "data": "QUJDRA==", "mimeType": "image/png" },
                { "type": "audio", "data": "QUJD", "mimeType": "audio/wav" },
                { "type": "resource", "resource": { "uri": "file:///notes.txt", "text": "remember" } },
                { "type": "resource", "resource": {
                    "uri": "file:///a.bin", "mimeType": "application/octet-stream", "blob": "AAAA"
                } },
                { "type": "resource", "resource": { "uri": "file:///empty" } },
                { "type": "resource", "resource": "oops" },
                { "type": "resource_link", "uri": "file:///big.log", "name": "log", "description": "full log" },
                { "type": "resource_link", "uri": "file:///bare" },
                { "type": "hologram", "data": "?" },
                { "text": "untyped" }
            ])),
            4096,
        );
        assert_eq!(
            rendered.text,
            [
                "see attachments",
                "[image: image/png, 8 bytes of base64 data omitted]",
                "[audio: audio/wav, 4 bytes of base64 data omitted]",
                "[resource: file:///notes.txt]\nremember",
                "[resource: file:///a.bin (application/octet-stream), 4 bytes of base64 data omitted]",
                "[resource: file:///empty is empty]",
                "[resource: malformed embedded resource]",
                "[resource link: file:///big.log (log): full log]",
                "[resource link: file:///bare]",
                "[unsupported content block of type \"hologram\"]",
                "[content block without a type]",
            ]
            .join("\n")
        );
        assert!(!rendered.text.contains("QUJD"), "base64 payloads never reach the model");
        let content = rendered.structured["content"].as_array().unwrap();
        assert_eq!(content.len(), 11);
        assert_eq!(
            content[1],
            json!({ "type": "image", "mimeType": "image/png", "base64Bytes": 8 })
        );
        assert_eq!(content[3]["type"], "resource");
        assert_eq!(content[3]["uri"], "file:///notes.txt");
        assert!(!rendered.structured.to_string().contains("QUJD"));
    }

    #[test]
    fn structured_content_is_the_fallback_text_and_is_passed_through() {
        let structured_only: CallToolResult = serde_json::from_value(json!({
            "content": [], "structuredContent": { "rows": [1, 2] }
        }))
        .unwrap();
        let rendered = render_tool_result(&structured_only, 1024);
        assert_eq!(
            serde_json::from_str::<Value>(&rendered.text).unwrap(),
            json!({ "rows": [1, 2] })
        );
        assert_eq!(rendered.structured["structuredContent"], json!({ "rows": [1, 2] }));

        let both: CallToolResult = serde_json::from_value(json!({
            "content": [{ "type": "text", "text": "2 rows" }],
            "structuredContent": { "rows": [1, 2] },
            "isError": true
        }))
        .unwrap();
        let rendered = render_tool_result(&both, 1024);
        assert_eq!(rendered.text, "2 rows");
        assert!(rendered.is_error);
        assert_eq!(rendered.structured["isError"], true);

        assert_eq!(render_tool_result(&CallToolResult::default(), 1024).text, EMPTY_RESULT);
        let blank = render_tool_result(&result(json!([{ "type": "text", "text": "  \n" }])), 1024);
        assert_eq!(blank.text, EMPTY_RESULT);
    }

    #[test]
    fn oversized_output_is_bounded_in_both_representations() {
        let huge: CallToolResult = serde_json::from_value(json!({
            "content": [{ "type": "text", "text": "é".repeat(50_000) }],
            "structuredContent": { "blob": "x".repeat(50_000) }
        }))
        .unwrap();
        let rendered = render_tool_result(&huge, 1000);
        assert!(rendered.truncated);
        assert!(rendered.text.len() <= 1000, "{}", rendered.text.len());
        assert!(rendered.text.starts_with("éééé"));
        assert!(rendered.text.contains("[output truncated: showing "));
        assert!(rendered.text.ends_with(" of 100000 bytes]"));
        assert_eq!(rendered.structured["structuredContentOmitted"], true);
        assert!(rendered.structured.get("structuredContent").is_none());
        assert!(rendered.structured.to_string().len() < 500);

        let many = result(Value::Array(
            (0..1000).map(|index| json!({ "type": "text", "text": index.to_string() })).collect(),
        ));
        let rendered = render_tool_result(&many, 1_000_000);
        assert_eq!(rendered.structured["content"].as_array().unwrap().len(), MAX_DESCRIBED_BLOCKS);
        assert_eq!(rendered.structured["contentBlocks"], 1000);
        assert!(!rendered.truncated);
    }

    #[test]
    fn truncation_respects_tiny_limits_and_character_boundaries() {
        assert_eq!(truncate_text("short".to_owned(), 5), ("short".to_owned(), false));
        assert_eq!(truncate_text("ééé".to_owned(), 3), ("é".to_owned(), true));
        assert_eq!(truncate_text("anything".to_owned(), 0), (String::new(), true));
        for limit in 0..200 {
            let (text, truncated) = truncate_text("✓".repeat(100), limit);
            assert!(truncated);
            assert!(text.len() <= limit, "limit {limit} produced {} bytes", text.len());
        }
        let (text, _) = truncate_text("a".repeat(1000), 100);
        assert!(text.len() <= 100);
        assert!(text.ends_with("of 1000 bytes]"));
        let kept = text.bytes().take_while(|byte| *byte == b'a').count();
        assert!(text.contains(&format!("showing {kept} of")));
    }

    #[test]
    fn resources_render_text_verbatim_and_binary_as_placeholders() {
        let single: ReadResourceResult = serde_json::from_value(json!({ "contents": [
            { "uri": "file:///a.txt", "mimeType": "text/plain", "text": "alpha\nbeta" }
        ] }))
        .unwrap();
        let rendered = render_resource(&single, 1024);
        assert_eq!(rendered.text, "alpha\nbeta");
        assert_eq!(rendered.structured["contents"][0]["bytes"], 10);

        let mixed: ReadResourceResult = serde_json::from_value(json!({ "contents": [
            { "uri": "file:///a.txt", "text": "alpha" },
            { "uri": "file:///b.png", "mimeType": "image/png", "blob": "AAAAAAAA" }
        ] }))
        .unwrap();
        let rendered = render_resource(&mixed, 1024);
        assert_eq!(
            rendered.text,
            "[resource: file:///a.txt]\nalpha\n[resource: file:///b.png (image/png), 8 bytes of base64 data omitted]"
        );
        assert_eq!(
            render_resource(&ReadResourceResult::default(), 64).text,
            "(the resource has no contents)"
        );
        assert!(render_resource(&single, 4).truncated);
    }
}
