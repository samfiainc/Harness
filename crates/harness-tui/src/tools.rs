//! Human-readable one-line summaries and icons for tool calls.

use serde_json::Value;

/// Summaries are cut to this many characters before layout truncates them to the width.
const MAX_SUMMARY_CHARS: usize = 240;

/// A single-cell glyph hinting at what kind of tool this is.
#[must_use]
pub(crate) fn icon(name: &str) -> &'static str {
    match name {
        "read_file" | "read_files" => "◇",
        "write_file" | "edit_file" | "apply_patch" | "delete_file" | "move_file" => "✎",
        "run_command" => "$",
        "search_content" | "repository_map" => "⌕",
        "list_files" | "directory_tree" => "▤",
        "todo_write" | "todo_read" => "☑",
        "task" => "◈",
        name if name.starts_with("git_") => "±",
        _ => "⚙",
    }
}

/// Describes a call's arguments the way a person would type them:
/// `src/main.rs:10-80`, `cargo test --workspace`, `"needle" in src`.
#[must_use]
pub(crate) fn summarize(name: &str, arguments: &Value) -> String {
    let text = |key: &str| arguments.get(key).and_then(Value::as_str);
    let number = |key: &str| arguments.get(key).and_then(Value::as_u64);
    let summary = match name {
        "read_file" => text("path").map(|path| with_range(path, number("offset"), number("limit"))),
        "read_files" => arguments.get("files").and_then(Value::as_array).map(|files| {
            let paths: Vec<String> = files
                .iter()
                .filter_map(|file| match file {
                    Value::String(path) => Some(path.clone()),
                    other => other.get("path").and_then(Value::as_str).map(|path| {
                        let field = |key: &str| other.get(key).and_then(Value::as_u64);
                        with_range(path, field("offset"), field("limit"))
                    }),
                })
                .collect();
            list_with_overflow(&paths, 3)
        }),
        "write_file" => text("path").map(|path| {
            let lines = text("content").map_or(0, |content| content.lines().count());
            format!("{path} ({lines} line{})", if lines == 1 { "" } else { "s" })
        }),
        "edit_file" | "delete_file" | "list_files" | "directory_tree" | "git_diff"
        | "git_status" => text("path").map(str::to_owned),
        "move_file" => {
            match (text("from").or(text("source")), text("to").or(text("destination"))) {
                (Some(from), Some(to)) => Some(format!("{from} → {to}")),
                _ => None,
            }
        }
        "apply_patch" => text("patch").map(|patch| {
            let files: Vec<String> =
                crate::diff::parse_patch(patch).into_iter().map(|file| file.path).collect();
            list_with_overflow(&files, 3)
        }),
        "run_command" => text("command").map(|command| {
            let mut line = shell_quote(command);
            for argument in arguments.get("args").and_then(Value::as_array).into_iter().flatten() {
                if let Some(argument) = argument.as_str() {
                    line.push(' ');
                    line.push_str(&shell_quote(argument));
                }
            }
            if let Some(cwd) = text("cwd").filter(|cwd| !cwd.is_empty() && *cwd != ".") {
                line.push_str(&format!(" (in {cwd})"));
            }
            line
        }),
        "todo_write" => arguments.get("todos").and_then(Value::as_array).map(|todos| {
            let done = todos
                .iter()
                .filter(|todo| todo.get("status").and_then(Value::as_str) == Some("completed"))
                .count();
            let merge = arguments.get("merge").and_then(Value::as_bool) == Some(true);
            format!(
                "{}{} task{} · {done} done",
                if merge { "update " } else { "" },
                todos.len(),
                if todos.len() == 1 { "" } else { "s" }
            )
        }),
        "todo_read" => Some(String::new()),
        "task" => text("description").map(str::to_owned),
        "search_content" | "repository_map" => text("query").map(|query| match text("path") {
            Some(path) if !path.is_empty() && path != "." => format!("{query:?} in {path}"),
            _ => format!("{query:?}"),
        }),
        _ => None,
    };
    let summary = summary.unwrap_or_else(|| generic(arguments));
    single_line(&summary)
}

fn with_range(path: &str, offset: Option<u64>, limit: Option<u64>) -> String {
    match (offset, limit) {
        (Some(offset), Some(limit)) => {
            format!("{path}:{offset}-{}", offset.saturating_add(limit).saturating_sub(1))
        }
        (Some(offset), None) => format!("{path}:{offset}-"),
        (None, Some(limit)) => format!("{path}:1-{limit}"),
        (None, None) => path.to_owned(),
    }
}

fn list_with_overflow(items: &[String], shown: usize) -> String {
    let mut summary = items.iter().take(shown).cloned().collect::<Vec<_>>().join(", ");
    if items.len() > shown {
        summary.push_str(&format!(" (+{} more)", items.len() - shown));
    }
    summary
}

fn shell_quote(argument: &str) -> String {
    let safe = !argument.is_empty()
        && argument
            .chars()
            .all(|character| character.is_alphanumeric() || "-_./=:@%+,~^".contains(character));
    if safe { argument.to_owned() } else { format!("'{}'", argument.replace('\'', "'\\''")) }
}

/// Fallback for unknown (for example MCP) tools: the most identifying scalar arguments.
fn generic(arguments: &Value) -> String {
    let Some(object) = arguments.as_object() else {
        return match arguments {
            Value::Null => String::new(),
            other => other.to_string(),
        };
    };
    const PREFERRED: [&str; 8] =
        ["path", "file", "command", "query", "pattern", "url", "name", "id"];
    if let Some(value) = PREFERRED.iter().find_map(|key| object.get(*key).and_then(Value::as_str)) {
        return value.to_owned();
    }
    object
        .iter()
        .filter_map(|(key, value)| match value {
            Value::String(text) => Some(format!("{key}={text}")),
            Value::Number(_) | Value::Bool(_) => Some(format!("{key}={value}")),
            _ => None,
        })
        .take(4)
        .collect::<Vec<_>>()
        .join(" ")
}

fn single_line(text: &str) -> String {
    let mut line = String::new();
    // Escape sequences and other control characters in untrusted arguments are
    // removed; line breaks and tabs become single spaces.
    // Only the head can be shown; do not process megabytes of arguments for it.
    let mut head_end = text.len().min(MAX_SUMMARY_CHARS * 16);
    while !text.is_char_boundary(head_end) {
        head_end -= 1;
    }
    let cut = head_end < text.len();
    let text = text[..head_end].replace('\t', "\n");
    let clean = crate::text::sanitize(&text);
    let mut characters = clean.chars();
    for character in characters.by_ref().take(MAX_SUMMARY_CHARS) {
        line.push(if character == '\n' { ' ' } else { character });
    }
    if characters.next().is_some() || cut {
        line.push('…');
    }
    line
}

/// Formats a duration compactly: `17ms`, `1.2s`, `3m04s`, `2h05m`.
#[must_use]
pub(crate) fn format_duration(duration: std::time::Duration) -> String {
    let millis = duration.as_millis();
    let seconds = duration.as_secs();
    if millis < 1_000 {
        format!("{millis}ms")
    } else if seconds < 60 {
        format!("{}.{}s", seconds, duration.subsec_millis() / 100)
    } else if seconds < 3_600 {
        format!("{}m{:02}s", seconds / 60, seconds % 60)
    } else {
        format!("{}h{:02}m", seconds / 3_600, seconds % 3_600 / 60)
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use serde_json::json;

    use super::*;

    #[test]
    fn file_tools_summarize_paths_and_ranges() {
        assert_eq!(
            summarize("read_file", &json!({"path": "src/main.rs", "offset": 10, "limit": 71})),
            "src/main.rs:10-80"
        );
        assert_eq!(summarize("read_file", &json!({"path": "a.rs"})), "a.rs");
        assert_eq!(summarize("read_file", &json!({"path": "a.rs", "limit": 5})), "a.rs:1-5");
        assert_eq!(
            summarize(
                "read_files",
                &json!({"files": [{"path": "a"}, {"path": "b", "offset": 2}, "c", {"path": "d"}]})
            ),
            "a, b:2-, c (+1 more)"
        );
        assert_eq!(
            summarize("write_file", &json!({"path": "n.txt", "content": "a\nb\n"})),
            "n.txt (2 lines)"
        );
        assert_eq!(summarize("edit_file", &json!({"path": "x.rs", "old_string": "a"})), "x.rs");
    }

    #[test]
    fn commands_are_shell_quoted_on_one_line() {
        assert_eq!(
            summarize("run_command", &json!({"command": "cargo", "args": ["test", "--workspace"]})),
            "cargo test --workspace"
        );
        assert_eq!(
            summarize(
                "run_command",
                &json!({"command": "sh", "args": ["-c", "echo it's\n done"], "cwd": "sub"})
            ),
            "sh -c 'echo it'\\''s  done' (in sub)"
        );
    }

    #[test]
    fn searches_and_patches_have_purposeful_summaries() {
        assert_eq!(
            summarize("search_content", &json!({"query": "fn main", "path": "src"})),
            "\"fn main\" in src"
        );
        assert_eq!(summarize("search_content", &json!({"query": "x"})), "\"x\"");
        let patch = "*** Begin Patch\n*** Add File: a\n+x\n*** Delete File: b\n*** End Patch";
        assert_eq!(summarize("apply_patch", &json!({"patch": patch})), "a, b");
    }

    #[test]
    fn task_list_writes_summarize_their_progress() {
        let todos = json!([
            {"id": "a", "content": "one", "status": "completed"},
            {"id": "b", "content": "two", "status": "in_progress"},
        ]);
        assert_eq!(summarize("todo_write", &json!({"todos": todos})), "2 tasks · 1 done");
        assert_eq!(
            summarize("todo_write", &json!({"merge": true, "todos": [todos[1].clone()]})),
            "update 1 task · 0 done"
        );
        assert_eq!(summarize("todo_read", &json!({})), "");
        assert_eq!(icon("todo_write"), "☑");
    }

    #[test]
    fn unknown_tools_fall_back_to_identifying_arguments() {
        assert_eq!(
            summarize("mcp__x__fetch", &json!({"url": "https://x.test", "n": 2})),
            "https://x.test"
        );
        assert_eq!(
            summarize("custom", &json!({"count": 3, "deep": {"a": 1}, "flag": true})),
            "count=3 flag=true"
        );
        assert_eq!(summarize("custom", &Value::Null), "");
        assert_eq!(summarize("custom", &json!([1, 2])), "[1,2]");
        assert_eq!(summarize("read_file", &json!({"offset": 1})), "offset=1");
    }

    #[test]
    fn summaries_drop_control_characters() {
        let summary =
            summarize("run_command", &json!({"command": "echo", "args": ["\u{1b}[2Jx\r\ny"]}));
        assert_eq!(summary, "echo 'x y'");
        assert_eq!(
            summarize("read_file", &json!({"path": "a\tb\u{202e}c\u{1b}]0;t\u{7}.rs"})),
            "a bc.rs"
        );
    }

    #[test]
    fn summaries_are_bounded() {
        let long = "x".repeat(10_000);
        let summary = summarize("run_command", &json!({"command": long}));
        assert_eq!(summary.chars().count(), MAX_SUMMARY_CHARS + 1);
        assert!(summary.ends_with('…'));
    }

    #[test]
    fn icons_group_tools_by_kind() {
        assert_eq!(icon("read_file"), icon("read_files"));
        assert_eq!(icon("git_status"), "±");
        assert_eq!(icon("something_else"), "⚙");
    }

    #[test]
    fn durations_use_the_coarsest_readable_unit() {
        assert_eq!(format_duration(Duration::from_millis(17)), "17ms");
        assert_eq!(format_duration(Duration::from_millis(1_250)), "1.2s");
        assert_eq!(format_duration(Duration::from_secs(184)), "3m04s");
        assert_eq!(format_duration(Duration::from_secs(7_500)), "2h05m");
    }
}
