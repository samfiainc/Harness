use std::{
    fs,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

use async_trait::async_trait;
use harness_core::ToolSpec;
use ignore::{WalkBuilder, WalkState};
use regex::RegexBuilder;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{Tool, ToolContext, ToolError, ToolOutput, fs::truncate_utf8, tool::arguments};

const MAX_SEARCH_FILE_BYTES: u64 = 2 * 1024 * 1024;

pub struct SearchContent;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Args {
    query: String,
    path: Option<String>,
    #[serde(default)]
    regex: bool,
    case_sensitive: Option<bool>,
    max_results: Option<usize>,
}

#[derive(Debug)]
struct Match {
    path: String,
    line: usize,
    text: String,
}

#[async_trait]
impl Tool for SearchContent {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "search_content".into(),
            description: "Search repository text in parallel while respecting ignore files. Literal smart-case search is the default.".into(),
            input_schema: json!({
                "type": "object",
                "additionalProperties": false,
                "required": ["query"],
                "properties": {
                    "query": { "type": "string", "minLength": 1 },
                    "path": { "type": "string", "description": "Optional workspace-relative subtree" },
                    "regex": { "type": "boolean", "default": false },
                    "case_sensitive": { "type": "boolean", "description": "Defaults to smart case" },
                    "max_results": { "type": "integer", "minimum": 1, "maximum": 1000, "default": 200 }
                }
            }),
        }
    }

    async fn execute(&self, value: Value, context: &ToolContext) -> Result<ToolOutput, ToolError> {
        let args: Args = arguments(value, "search_content")?;
        if args.query.is_empty() {
            return Err(ToolError::invalid("search_content", "query must not be empty"));
        }
        let start = context.workspace.resolve(args.path.as_deref().unwrap_or(""))?;
        let root = context.workspace.root().to_path_buf();
        let limit = args.max_results.unwrap_or(200).clamp(1, 1000);
        let case_sensitive =
            args.case_sensitive.unwrap_or_else(|| args.query.chars().any(char::is_uppercase));
        let pattern = if args.regex { args.query.clone() } else { regex::escape(&args.query) };
        let regex = RegexBuilder::new(&pattern)
            .case_insensitive(!case_sensitive)
            .build()
            .map_err(|error| ToolError::invalid("search_content", error))?;
        let (sender, receiver) = std::sync::mpsc::channel();
        let remaining = Arc::new(AtomicUsize::new(limit));
        tokio::task::spawn_blocking(move || {
            WalkBuilder::new(start)
                .git_ignore(true)
                .git_global(true)
                .git_exclude(true)
                .follow_links(false)
                .build_parallel()
                .run(|| {
                    let sender = sender.clone();
                    let regex = regex.clone();
                    let root = root.clone();
                    let remaining = Arc::clone(&remaining);
                    Box::new(move |entry| {
                        if remaining.load(Ordering::Relaxed) == 0 {
                            return WalkState::Quit;
                        }
                        let Ok(entry) = entry else {
                            return WalkState::Continue;
                        };
                        if !entry.file_type().is_some_and(|kind| kind.is_file()) {
                            return WalkState::Continue;
                        }
                        if entry
                            .metadata()
                            .map(|metadata| metadata.len() > MAX_SEARCH_FILE_BYTES)
                            .unwrap_or(true)
                        {
                            return WalkState::Continue;
                        }
                        let Ok(bytes) = fs::read(entry.path()) else {
                            return WalkState::Continue;
                        };
                        if bytes.contains(&0) {
                            return WalkState::Continue;
                        }
                        let text = String::from_utf8_lossy(&bytes);
                        let path = entry
                            .path()
                            .strip_prefix(&root)
                            .unwrap_or(entry.path())
                            .display()
                            .to_string();
                        for (line_index, line) in text.lines().enumerate() {
                            if !regex.is_match(line) {
                                continue;
                            }
                            let mut left = remaining.load(Ordering::Relaxed);
                            loop {
                                if left == 0 {
                                    return WalkState::Quit;
                                }
                                match remaining.compare_exchange_weak(
                                    left,
                                    left - 1,
                                    Ordering::Relaxed,
                                    Ordering::Relaxed,
                                ) {
                                    Ok(_) => break,
                                    Err(actual) => left = actual,
                                }
                            }
                            let excerpt = line.trim().chars().take(500).collect::<String>();
                            if sender
                                .send(Match {
                                    path: path.clone(),
                                    line: line_index + 1,
                                    text: excerpt,
                                })
                                .is_err()
                            {
                                return WalkState::Quit;
                            }
                            if remaining.load(Ordering::Relaxed) == 0 {
                                return WalkState::Quit;
                            }
                        }
                        WalkState::Continue
                    })
                });
        })
        .await
        .map_err(|error| ToolError::Denied(format!("search task failed: {error}")))?;
        let matches = receiver.into_iter().collect();
        Ok(format_results(matches, limit, context.max_output_bytes))
    }
}

fn format_results(mut matches: Vec<Match>, limit: usize, max_bytes: usize) -> ToolOutput {
    matches.sort_unstable_by(|left, right| {
        (&left.path, left.line, &left.text).cmp(&(&right.path, right.line, &right.text))
    });
    let count = matches.len();
    let text = matches
        .drain(..)
        .map(|found| format!("{}:{}:{}", found.path, found.line, found.text))
        .collect::<Vec<_>>()
        .join("\n");
    let (output, output_truncated) = truncate_utf8(&text, max_bytes);
    ToolOutput::text(output)
        .with_structured(json!({"count":count,"result_limit":limit,"truncated":count >= limit || output_truncated}))
        .truncated(count >= limit || output_truncated)
}

#[cfg(test)]
mod tests {
    use tempfile::tempdir;
    use tokio::fs;

    use super::*;
    use crate::Workspace;

    #[tokio::test]
    async fn literal_search_is_smart_case_and_deterministic() {
        let temp = tempdir().unwrap();
        fs::write(temp.path().join("b.rs"), "needle here\n").await.unwrap();
        fs::write(temp.path().join("a.rs"), "NEEDLE here\n").await.unwrap();
        fs::write(temp.path().join("binary"), b"needle\0hidden").await.unwrap();
        let context = ToolContext::new(Workspace::new(temp.path()).unwrap());
        let output = SearchContent.execute(json!({"query":"needle"}), &context).await.unwrap();
        assert!(output.output.starts_with("a.rs:1:NEEDLE here"));
        assert!(output.output.contains("b.rs:1:needle here"));
        assert!(!output.output.contains("hidden"));
    }

    #[tokio::test]
    async fn regex_validation_is_an_actionable_tool_error() {
        let temp = tempdir().unwrap();
        let context = ToolContext::new(Workspace::new(temp.path()).unwrap());
        let error =
            SearchContent.execute(json!({"query":"[","regex":true}), &context).await.unwrap_err();
        assert!(error.to_string().contains("invalid arguments"));
    }

    #[test]
    fn output_bound_marks_truncation() {
        let matches =
            (0..10).map(|line| Match { path: "a.rs".into(), line, text: "match".into() }).collect();
        let output = format_results(matches, 10, 64);
        assert!(output.truncated);
    }
}
