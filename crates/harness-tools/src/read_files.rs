//! `read_files`: batched, line-numbered reads sharing one output budget.

use async_trait::async_trait;
use harness_core::ToolSpec;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{
    Tool, ToolContext, ToolError, ToolOutput,
    read_file::{
        DEFAULT_LINE_LIMIT, FileRead, MAX_LINE_LIMIT, ReadOptions, binary_message, check_readable,
        read_window_async,
    },
    tool::arguments,
    truncate::truncate_head,
};

const MAX_FILES: usize = 32;
const MAX_TOTAL_BYTES: usize = 256 * 1024;

pub struct ReadFiles;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Args {
    files: Vec<FileArgs>,
    max_bytes: Option<usize>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct FileArgs {
    path: String,
    offset: Option<usize>,
    limit: Option<usize>,
}

#[derive(Debug)]
struct FileResult {
    path: String,
    offset: usize,
    limit: usize,
    /// Output bytes this file consumed from the shared budget.
    bytes_read: usize,
    truncated: bool,
    outcome: FileOutcome,
}

#[derive(Debug)]
enum FileOutcome {
    Read { content: String, returned_lines: usize, total_lines: usize, next_offset: Option<usize> },
    Error(String),
    Skipped(String),
}

#[async_trait]
impl Tool for ReadFiles {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "read_files".into(),
            description: "Read line-numbered windows from several text files in one call (same format and paging footer as read_file). \
Files are returned in request order under `==> path <==` headers and share one output budget; files that do not fit are marked skipped. \
A failure on one file (missing, binary, outside the workspace) is reported inline and does not stop the others.".into(),
            input_schema: json!({
                "type": "object",
                "additionalProperties": false,
                "required": ["files"],
                "properties": {
                    "files": {
                        "description": "Files to read, in the order they should be returned",
                        "type": "array",
                        "minItems": 1,
                        "maxItems": MAX_FILES,
                        "items": {
                            "type": "object",
                            "additionalProperties": false,
                            "required": ["path"],
                            "properties": {
                                "path": { "type": "string", "description": "Workspace-relative file path" },
                                "offset": { "type": "integer", "minimum": 1, "default": 1, "description": "One-based line number to start from" },
                                "limit": { "type": "integer", "minimum": 1, "maximum": MAX_LINE_LIMIT, "default": DEFAULT_LINE_LIMIT, "description": "Maximum number of lines to return" }
                            }
                        }
                    },
                    "max_bytes": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": MAX_TOTAL_BYTES,
                        "description": "Combined output budget in bytes for all files; also capped by the tool context"
                    }
                }
            }),
        }
    }

    async fn execute(&self, value: Value, context: &ToolContext) -> Result<ToolOutput, ToolError> {
        let args: Args = arguments(value, "read_files")?;
        validate_args(&args)?;
        let byte_limit = args
            .max_bytes
            .unwrap_or(context.max_output_bytes)
            .min(context.max_output_bytes)
            .min(MAX_TOTAL_BYTES);
        let mut remaining_bytes = byte_limit;
        let mut results = Vec::with_capacity(args.files.len());

        for file in args.files {
            if context.cancellation.is_cancelled() {
                return Err(ToolError::Cancelled);
            }
            let offset = file.offset.unwrap_or(1);
            let limit = file.limit.unwrap_or(DEFAULT_LINE_LIMIT).min(MAX_LINE_LIMIT);
            if remaining_bytes == 0 {
                results.push(FileResult::skipped(
                    file.path,
                    offset,
                    limit,
                    "output budget reached before this file; read it in a separate call",
                ));
                continue;
            }

            let result = read_file(&file, offset, limit, remaining_bytes, context).await?;
            remaining_bytes = remaining_bytes.saturating_sub(result.bytes_read);
            results.push(result);
        }

        if context.cancellation.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        Ok(format_results(results, byte_limit))
    }
}

fn validate_args(args: &Args) -> Result<(), ToolError> {
    if args.files.is_empty() {
        return Err(ToolError::invalid("read_files", "files must contain at least one entry"));
    }
    if args.files.len() > MAX_FILES {
        return Err(ToolError::invalid(
            "read_files",
            format!("files contains {} entries; the maximum is {MAX_FILES}", args.files.len()),
        ));
    }
    if args.max_bytes == Some(0) {
        return Err(ToolError::invalid("read_files", "max_bytes must be at least 1"));
    }
    for (index, file) in args.files.iter().enumerate() {
        if file.offset == Some(0) || file.limit == Some(0) {
            return Err(ToolError::invalid(
                "read_files",
                format!("files[{index}] offset and limit must be at least 1"),
            ));
        }
    }
    Ok(())
}

async fn read_file(
    args: &FileArgs,
    offset: usize,
    limit: usize,
    budget: usize,
    context: &ToolContext,
) -> Result<FileResult, ToolError> {
    let failure = |path: String, error: String| FileResult {
        path,
        offset,
        limit,
        bytes_read: 0,
        truncated: false,
        outcome: FileOutcome::Error(error),
    };
    let path = match context.workspace.resolve(&args.path) {
        Ok(path) => path,
        Err(error) => return Ok(failure(args.path.clone(), error.to_string())),
    };
    let display_path = context.workspace.display_path(&path);
    let display_path = if display_path.is_empty() { ".".into() } else { display_path };
    if let Err(error) = check_readable(context, &path, &display_path).await {
        return Ok(failure(display_path, io_message(error)));
    }

    let options = ReadOptions { offset, limit, max_bytes: budget };
    let window = match read_window_async(path, options, &context.cancellation).await? {
        Ok(FileRead::Text(window)) => window,
        Ok(FileRead::Binary { kind, bytes }) => {
            return Ok(failure(display_path, binary_message(kind, bytes)));
        }
        Err(error) => return Ok(failure(display_path, error.to_string())),
    };
    if window.total_lines > 0 && offset > window.total_lines {
        let error = format!(
            "offset {offset} is past the end of the file, which has {} lines",
            window.total_lines
        );
        return Ok(failure(display_path, error));
    }

    let mut content =
        if window.total_lines == 0 { "[empty file]".to_owned() } else { window.body.clone() };
    if let Some(footer) = window.footer().filter(|_| window.total_lines > 0) {
        if !content.is_empty() {
            content.push('\n');
        }
        content.push_str(&footer);
    }
    Ok(FileResult {
        path: display_path,
        offset,
        limit,
        bytes_read: window.body.len(),
        truncated: window.total_lines > 0 && window.truncated(),
        outcome: FileOutcome::Read {
            content,
            returned_lines: window.returned_lines,
            total_lines: window.total_lines,
            next_offset: (window.total_lines > 0 && window.has_more())
                .then(|| window.last_line() + 1),
        },
    })
}

/// Strip the `I/O failed for <path>: ` prefix; the path is already the section header.
fn io_message(error: ToolError) -> String {
    match error {
        ToolError::Io { source, .. } => source.to_string(),
        other => other.to_string(),
    }
}

impl FileResult {
    fn skipped(path: String, offset: usize, limit: usize, reason: &str) -> Self {
        Self {
            path,
            offset,
            limit,
            bytes_read: 0,
            truncated: true,
            outcome: FileOutcome::Skipped(reason.into()),
        }
    }

    fn structured(&self) -> Value {
        let mut value = json!({
            "path": self.path,
            "offset": self.offset,
            "limit": self.limit,
            "bytes_read": self.bytes_read,
            "truncated": self.truncated,
        });
        match &self.outcome {
            FileOutcome::Read { returned_lines, total_lines, next_offset, .. } => {
                value["status"] = "read".into();
                value["returned_lines"] = (*returned_lines).into();
                value["total_lines"] = (*total_lines).into();
                value["next_offset"] = json!(next_offset);
            }
            FileOutcome::Error(error) => {
                value["status"] = "error".into();
                value["error"] = error.clone().into();
            }
            FileOutcome::Skipped(reason) => {
                value["status"] = "skipped".into();
                value["reason"] = reason.clone().into();
            }
        }
        value
    }

    fn text(&self) -> String {
        let body = match &self.outcome {
            FileOutcome::Read { content, .. } => content.clone(),
            FileOutcome::Error(error) => format!("[error: {error}]"),
            FileOutcome::Skipped(reason) => format!("[skipped: {reason}]"),
        };
        format!("==> {} <==\n{body}", self.path)
    }
}

fn format_results(results: Vec<FileResult>, byte_limit: usize) -> ToolOutput {
    let count = |predicate: fn(&FileOutcome) -> bool| {
        results.iter().filter(|file| predicate(&file.outcome)).count()
    };
    let files_read = count(|outcome| matches!(outcome, FileOutcome::Read { .. }));
    let files_failed = count(|outcome| matches!(outcome, FileOutcome::Error(_)));
    let files_skipped = count(|outcome| matches!(outcome, FileOutcome::Skipped(_)));
    let bytes_read =
        results.iter().fold(0_usize, |total, file| total.saturating_add(file.bytes_read));
    let files_truncated = results.iter().any(|file| file.truncated);
    let structured_files = results.iter().map(FileResult::structured).collect::<Vec<_>>();
    let text = results.iter().map(FileResult::text).collect::<Vec<_>>().join("\n\n");
    let clamped = truncate_head(&text, byte_limit);
    let truncated = files_truncated || clamped.truncated;
    ToolOutput::text(clamped.text)
        .with_structured(json!({
            "files": structured_files,
            "files_read": files_read,
            "files_failed": files_failed,
            "files_skipped": files_skipped,
            "bytes_read": bytes_read,
            "file_limit": MAX_FILES,
            "byte_limit": byte_limit,
            "truncated": truncated,
        }))
        .truncated(truncated)
}

#[cfg(test)]
mod tests {
    use tempfile::tempdir;
    use tokio::fs;

    use super::*;
    use crate::{Workspace, standard_registry};

    #[tokio::test]
    async fn reads_line_windows_in_request_order() {
        let temp = tempdir().unwrap();
        fs::write(temp.path().join("a.txt"), "alpha\nbeta\ngamma").await.unwrap();
        fs::write(temp.path().join("b.txt"), "one\ntwo\nthree\nfour").await.unwrap();
        let context = ToolContext::new(Workspace::new(temp.path()).unwrap());
        let output = ReadFiles
            .execute(
                json!({
                    "files": [
                        {"path": "b.txt", "offset": 2, "limit": 2},
                        {"path": "a.txt", "offset": 2, "limit": 1}
                    ]
                }),
                &context,
            )
            .await
            .unwrap();

        assert_eq!(
            output.output,
            "==> b.txt <==\n     2\ttwo\n     3\tthree\n[showing lines 2-3 of 4; continue with offset=4]\n\n==> a.txt <==\n     2\tbeta\n[showing lines 2-2 of 3; continue with offset=3]"
        );
        assert_eq!(output.structured["files"][0]["next_offset"], 4);
        assert_eq!(output.structured["files"][0]["total_lines"], 4);
        assert_eq!(output.structured["files"][0]["path"], "b.txt");
        assert_eq!(output.structured["files"][0]["returned_lines"], 2);
        assert_eq!(output.structured["files"][1]["path"], "a.txt");
        assert_eq!(output.structured["files_read"], 2);
        assert!(output.truncated);
    }

    #[tokio::test]
    async fn reports_per_file_errors_and_continues() {
        let temp = tempdir().unwrap();
        fs::write(temp.path().join("first.txt"), "first").await.unwrap();
        fs::write(temp.path().join("invalid.txt"), b"valid\n\xffinvalid").await.unwrap();
        fs::write(temp.path().join("binary.bin"), b"\x7FELF\0\0").await.unwrap();
        fs::write(temp.path().join("empty.txt"), b"").await.unwrap();
        fs::write(temp.path().join("last.txt"), "last").await.unwrap();
        let context = ToolContext::new(Workspace::new(temp.path()).unwrap());
        let output = ReadFiles
            .execute(
                json!({"files": [
                    {"path": "first.txt"},
                    {"path": "missing.txt"},
                    {"path": "invalid.txt"},
                    {"path": "binary.bin"},
                    {"path": "empty.txt"},
                    {"path": "first.txt", "offset": 9},
                    {"path": "../outside.txt"},
                    {"path": "last.txt"}
                ]}),
                &context,
            )
            .await
            .unwrap();

        assert_eq!(output.structured["files_read"], 4);
        assert_eq!(output.structured["files_failed"], 4);
        assert_eq!(output.structured["files"][0]["status"], "read");
        assert_eq!(output.structured["files"][7]["status"], "read");
        assert!(
            output.output.contains("==> missing.txt <==\n[error: file not found; use glob"),
            "{}",
            output.output
        );
        assert!(output.output.contains(
            "==> invalid.txt <==\n     1\tvalid\n     2\t\u{fffd}invalid\n[invalid UTF-8 bytes"
        ));
        assert!(
            output.output.contains("==> binary.bin <==\n[error: binary file (ELF executable, 6 B)")
        );
        assert!(output.output.contains("==> empty.txt <==\n[empty file]\n"));
        assert!(output.output.contains(
            "==> first.txt <==\n[error: offset 9 is past the end of the file, which has 1 lines]"
        ));
        assert!(output.output.contains("path escapes workspace: ../outside.txt"));
        assert!(output.output.ends_with("==> last.txt <==\n     1\tlast"));
    }

    #[tokio::test]
    async fn enforces_total_bytes_and_skips_unread_files() {
        let temp = tempdir().unwrap();
        fs::write(temp.path().join("a.txt"), "abcdef\n").await.unwrap();
        fs::write(temp.path().join("b.txt"), "second").await.unwrap();
        let mut context = ToolContext::new(Workspace::new(temp.path()).unwrap());
        context.max_output_bytes = 6;
        let output = ReadFiles
            .execute(
                json!({"files": [{"path": "a.txt"}, {"path": "b.txt"}], "max_bytes": 100}),
                &context,
            )
            .await
            .unwrap();

        assert!(output.output.len() <= 6);
        assert_eq!(output.structured["byte_limit"], 6);
        assert_eq!(output.structured["bytes_read"], 6);
        assert_eq!(output.structured["files_skipped"], 1);
        assert_eq!(output.structured["files"][1]["status"], "skipped");
        assert!(output.truncated);
    }

    #[tokio::test]
    async fn a_read_cap_does_not_split_utf8_or_report_a_false_encoding_error() {
        let temp = tempdir().unwrap();
        fs::write(temp.path().join("unicode.txt"), "a界b").await.unwrap();
        let context = ToolContext::new(Workspace::new(temp.path()).unwrap());
        let output = ReadFiles
            .execute(json!({"files": [{"path": "unicode.txt"}], "max_bytes": 2}), &context)
            .await
            .unwrap();

        assert!(output.output.len() <= 2);
        assert_eq!(output.structured["files_failed"], 0);
        assert_eq!(output.structured["files"][0]["status"], "read");
        assert_eq!(output.structured["files"][0]["bytes_read"], 2);
        assert_eq!(output.structured["files"][0]["truncated"], true);
    }

    #[tokio::test]
    async fn rejects_empty_excessive_and_zero_valued_arguments() {
        let temp = tempdir().unwrap();
        let context = ToolContext::new(Workspace::new(temp.path()).unwrap());
        let too_many = (0..=MAX_FILES)
            .map(|index| json!({"path": format!("{index}.txt")}))
            .collect::<Vec<_>>();
        let cases = [
            json!({"files": []}),
            json!({"files": too_many}),
            json!({"files": [{"path": "a.txt", "offset": 0}]}),
            json!({"files": [{"path": "a.txt", "limit": 0}]}),
            json!({"files": [{"path": "a.txt"}], "max_bytes": 0}),
        ];

        for arguments in cases {
            let error = ReadFiles.execute(arguments, &context).await.unwrap_err();
            assert!(error.to_string().contains("invalid arguments for read_files"));
        }
    }

    #[tokio::test]
    async fn direct_execution_observes_cancellation() {
        let temp = tempdir().unwrap();
        let context = ToolContext::new(Workspace::new(temp.path()).unwrap());
        context.cancellation.cancel();
        let error =
            ReadFiles.execute(json!({"files": [{"path": "a.txt"}]}), &context).await.unwrap_err();
        assert!(matches!(error, ToolError::Cancelled));
    }

    #[tokio::test]
    async fn every_tiny_budget_is_respected() {
        let temp = tempdir().unwrap();
        fs::write(temp.path().join("unicode.txt"), "a界b\n🦀\n".repeat(20)).await.unwrap();
        let mut context = ToolContext::new(Workspace::new(temp.path()).unwrap());
        for max_bytes in 0..120 {
            context.max_output_bytes = max_bytes;
            let output = ReadFiles
                .execute(
                    json!({"files": [{"path": "unicode.txt"}, {"path": "unicode.txt"}]}),
                    &context,
                )
                .await
                .unwrap();
            assert!(output.output.len() <= max_bytes, "{max_bytes}: {}", output.output.len());
            assert!(output.truncated);
        }
    }

    #[test]
    fn is_registered_as_a_standard_tool() {
        assert!(standard_registry().contains("read_files"));
    }
}
