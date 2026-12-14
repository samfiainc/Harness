use async_trait::async_trait;
use harness_core::ToolSpec;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::{fs, io::AsyncReadExt};

use crate::{Tool, ToolContext, ToolError, ToolOutput, tool::arguments};

const MAX_FILES: usize = 32;
const MAX_TOTAL_BYTES: usize = 256 * 1024;
const DEFAULT_LINE_LIMIT: usize = 400;
const MAX_LINE_LIMIT: usize = 2000;
const OUTPUT_TRUNCATION_MARKER: &str = "\n… [output truncated]";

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
    bytes_read: usize,
    truncated: bool,
    outcome: FileOutcome,
}

#[derive(Debug)]
enum FileOutcome {
    Read { content: String, returned_lines: usize, total_lines_in_read_window: usize },
    Error(String),
    Skipped(String),
}

#[async_trait]
impl Tool for ReadFiles {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "read_files".into(),
            description: "Read bounded UTF-8 line windows from multiple workspace files. Per-file failures do not stop other reads.".into(),
            input_schema: json!({
                "type": "object",
                "additionalProperties": false,
                "required": ["files"],
                "properties": {
                    "files": {
                        "type": "array",
                        "minItems": 1,
                        "maxItems": MAX_FILES,
                        "items": {
                            "type": "object",
                            "additionalProperties": false,
                            "required": ["path"],
                            "properties": {
                                "path": { "type": "string", "description": "Workspace-relative file path" },
                                "offset": { "type": "integer", "minimum": 1, "default": 1 },
                                "limit": { "type": "integer", "minimum": 1, "maximum": MAX_LINE_LIMIT, "default": DEFAULT_LINE_LIMIT }
                            }
                        }
                    },
                    "max_bytes": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": MAX_TOTAL_BYTES,
                        "description": "Combined source-byte and text-output budget; also capped by the tool context"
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
                    "total byte limit reached before this file could be read",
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
    read_limit: usize,
    context: &ToolContext,
) -> Result<FileResult, ToolError> {
    let path = match context.workspace.resolve(&args.path) {
        Ok(path) => path,
        Err(error) => {
            return Ok(FileResult::error(
                args.path.clone(),
                offset,
                limit,
                0,
                false,
                error.to_string(),
            ));
        }
    };
    let display_path = context.workspace.display_path(&path);
    let display_path = if display_path.is_empty() { ".".into() } else { display_path };
    let read = read_limited(&path, read_limit);
    let mut bytes = tokio::select! {
        biased;
        () = context.cancellation.cancelled() => return Err(ToolError::Cancelled),
        result = read => match result {
            Ok(bytes) => bytes,
            Err(error) => {
                return Ok(FileResult::error(
                    display_path,
                    offset,
                    limit,
                    0,
                    false,
                    format!("I/O failed: {error}"),
                ));
            }
        },
    };

    let input_truncated = bytes.len() > read_limit;
    bytes.truncate(read_limit);
    let bytes_read = bytes.len();
    let decoded = match std::str::from_utf8(&bytes) {
        Ok(text) => text.to_owned(),
        Err(error) if input_truncated && error.error_len().is_none() => {
            String::from_utf8(bytes[..error.valid_up_to()].to_vec())
                .expect("the prefix reported as valid UTF-8 must decode")
        }
        Err(error) => {
            return Ok(FileResult::error(
                display_path,
                offset,
                limit,
                bytes_read,
                input_truncated,
                format!("file is not valid UTF-8 at byte {}", error.valid_up_to()),
            ));
        }
    };

    let lines = decoded.lines().collect::<Vec<_>>();
    let total_lines = lines.len();
    let selected = lines
        .iter()
        .skip(offset.saturating_sub(1))
        .take(limit)
        .enumerate()
        .map(|(index, line)| format!("{:>6}\t{}", offset + index, line))
        .collect::<Vec<_>>();
    let returned_lines = selected.len();
    let truncated = input_truncated || offset.saturating_add(limit) <= total_lines;
    Ok(FileResult {
        path: display_path,
        offset,
        limit,
        bytes_read,
        truncated,
        outcome: FileOutcome::Read {
            content: selected.join("\n"),
            returned_lines,
            total_lines_in_read_window: total_lines,
        },
    })
}

async fn read_limited(path: &std::path::Path, limit: usize) -> std::io::Result<Vec<u8>> {
    let file = fs::File::open(path).await?;
    let mut bytes = Vec::new();
    file.take(limit as u64 + 1).read_to_end(&mut bytes).await?;
    Ok(bytes)
}

impl FileResult {
    fn error(
        path: String,
        offset: usize,
        limit: usize,
        bytes_read: usize,
        truncated: bool,
        error: String,
    ) -> Self {
        Self { path, offset, limit, bytes_read, truncated, outcome: FileOutcome::Error(error) }
    }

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
        let common = json!({
            "path": self.path,
            "offset": self.offset,
            "limit": self.limit,
            "bytes_read": self.bytes_read,
            "truncated": self.truncated,
        });
        let mut object = common.as_object().expect("common file metadata is an object").clone();
        object.insert(
            "status".into(),
            match &self.outcome {
                FileOutcome::Read { .. } => "read",
                FileOutcome::Error(_) => "error",
                FileOutcome::Skipped(_) => "skipped",
            }
            .into(),
        );
        match &self.outcome {
            FileOutcome::Read { returned_lines, total_lines_in_read_window, .. } => {
                object.insert("returned_lines".into(), (*returned_lines).into());
                object.insert(
                    "total_lines_in_read_window".into(),
                    (*total_lines_in_read_window).into(),
                );
            }
            FileOutcome::Error(error) => {
                object.insert("error".into(), error.clone().into());
            }
            FileOutcome::Skipped(reason) => {
                object.insert("reason".into(), reason.clone().into());
            }
        }
        Value::Object(object)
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
    let files_read =
        results.iter().filter(|file| matches!(&file.outcome, FileOutcome::Read { .. })).count();
    let files_failed =
        results.iter().filter(|file| matches!(&file.outcome, FileOutcome::Error(_))).count();
    let files_skipped =
        results.iter().filter(|file| matches!(&file.outcome, FileOutcome::Skipped(_))).count();
    let bytes_read =
        results.iter().fold(0_usize, |total, file| total.saturating_add(file.bytes_read));
    let files_truncated = results.iter().any(|file| file.truncated);
    let structured_files = results.iter().map(FileResult::structured).collect::<Vec<_>>();
    let text = results.iter().map(FileResult::text).collect::<Vec<_>>().join("\n\n");
    let (output, output_truncated) = truncate_output(&text, byte_limit);
    let truncated = files_truncated || output_truncated;
    ToolOutput::text(output)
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

fn truncate_output(input: &str, max_bytes: usize) -> (String, bool) {
    if input.len() <= max_bytes {
        return (input.into(), false);
    }
    if max_bytes < OUTPUT_TRUNCATION_MARKER.len() {
        let mut end = max_bytes;
        while !input.is_char_boundary(end) {
            end -= 1;
        }
        return (input[..end].into(), true);
    }
    let content_limit = max_bytes - OUTPUT_TRUNCATION_MARKER.len();
    let mut end = content_limit.min(input.len());
    while !input.is_char_boundary(end) {
        end -= 1;
    }
    (format!("{}{OUTPUT_TRUNCATION_MARKER}", &input[..end]), true)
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
            "==> b.txt <==\n     2\ttwo\n     3\tthree\n\n==> a.txt <==\n     2\tbeta"
        );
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
        fs::write(temp.path().join("last.txt"), "last").await.unwrap();
        let context = ToolContext::new(Workspace::new(temp.path()).unwrap());
        let output = ReadFiles
            .execute(
                json!({"files": [
                    {"path": "first.txt"},
                    {"path": "missing.txt"},
                    {"path": "invalid.txt"},
                    {"path": "../outside.txt"},
                    {"path": "last.txt"}
                ]}),
                &context,
            )
            .await
            .unwrap();

        assert_eq!(output.structured["files_read"], 2);
        assert_eq!(output.structured["files_failed"], 3);
        assert_eq!(output.structured["files"][0]["status"], "read");
        assert_eq!(output.structured["files"][4]["status"], "read");
        assert!(output.output.contains("==> missing.txt <==\n[error: I/O failed:"));
        assert!(output.output.contains("file is not valid UTF-8 at byte 6"));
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

    #[test]
    fn truncation_respects_utf8_and_tiny_output_budgets() {
        for max_bytes in 0..="a界b".len() {
            let (output, _) = truncate_output("a界b", max_bytes);
            assert!(output.len() <= max_bytes);
        }
        let (output, truncated) = truncate_output(
            "0123456789abcdefghijklmnopqrstuvwxyz",
            OUTPUT_TRUNCATION_MARKER.len() + 3,
        );
        assert_eq!(output, format!("012{OUTPUT_TRUNCATION_MARKER}"));
        assert!(truncated);
    }

    #[test]
    fn is_registered_as_a_standard_tool() {
        assert!(standard_registry().contains("read_files"));
    }
}
