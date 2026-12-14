//! `read_file`: paged, line-numbered reads of text files.
//!
//! Files are scanned as a stream, so memory stays bounded for arbitrarily large files and for
//! files that consist of one enormous line. The scanner is shared with `read_files`.

use std::{
    fs::File,
    io::{self, Read},
    path::Path,
};

use async_trait::async_trait;
use harness_core::ToolSpec;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use crate::{
    Tool, ToolContext, ToolError, ToolOutput,
    fuzzy::missing_file_error,
    tool::arguments,
    truncate::{floor_char_boundary, format_bytes, truncate_head, truncate_line},
};

/// Lines returned when the caller does not pass `limit`.
pub(crate) const DEFAULT_LINE_LIMIT: usize = 2000;
/// Most lines returned by one read.
pub(crate) const MAX_LINE_LIMIT: usize = 2000;
/// Characters shown per line before the line is truncated.
pub(crate) const MAX_LINE_CHARS: usize = 2000;
/// Bytes buffered per line while scanning; enough for `MAX_LINE_CHARS` four-byte characters.
const LINE_CAPTURE_BYTES: usize = MAX_LINE_CHARS * 4;
/// Bytes inspected for binary content.
const SNIFF_BYTES: usize = 8 * 1024;
/// Once the requested window is complete, stop counting lines after this much of the file.
const MAX_COUNT_SCAN_BYTES: u64 = 512 * 1024 * 1024;
/// Output bytes held back for the paging footer when the budget is large enough to afford it.
const FOOTER_RESERVE: usize = 200;
const UTF8_BOM: &[u8] = b"\xEF\xBB\xBF";

pub struct ReadFile;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Args {
    path: String,
    offset: Option<usize>,
    limit: Option<usize>,
}

/// Which part of a file to return.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ReadOptions {
    /// One-based first line.
    pub offset: usize,
    /// Most lines to return.
    pub limit: usize,
    /// Byte budget for the numbered body.
    pub max_bytes: usize,
}

/// Outcome of scanning a file.
#[derive(Debug)]
pub(crate) enum FileRead {
    Text(TextWindow),
    Binary { kind: &'static str, bytes: u64 },
}

/// A numbered window of a text file plus what is needed to describe the rest of it.
#[derive(Debug)]
pub(crate) struct TextWindow {
    /// `cat -n` style numbered lines, joined by `\n`.
    pub body: String,
    pub first_line: usize,
    pub returned_lines: usize,
    pub total_lines: usize,
    /// False when counting stopped early on a very large file; the total is then a lower bound.
    pub total_is_exact: bool,
    /// The byte budget, not `limit` or the end of the file, ended the window.
    pub budget_exhausted: bool,
    /// Lines shortened because they exceeded the per-line or output budget.
    pub clipped_lines: usize,
    /// Invalid UTF-8 was replaced with U+FFFD.
    pub lossy: bool,
}

impl TextWindow {
    pub(crate) fn last_line(&self) -> usize {
        self.first_line + self.returned_lines.saturating_sub(1)
    }

    /// Whether lines exist after the returned window.
    pub(crate) fn has_more(&self) -> bool {
        self.returned_lines == 0 && self.first_line <= self.total_lines
            || self.last_line() < self.total_lines
            || !self.total_is_exact
    }

    /// Whether the model received less than the lines it asked for, verbatim.
    pub(crate) fn truncated(&self) -> bool {
        self.has_more() || self.clipped_lines > 0
    }

    /// Bracketed notes that tell the model what it is looking at and how to get the rest.
    pub(crate) fn footer(&self) -> Option<String> {
        let mut notes = Vec::new();
        let total = if self.total_is_exact {
            self.total_lines.to_string()
        } else {
            format!("{}+", self.total_lines)
        };
        if self.returned_lines == 0 {
            notes.push(format!(
                "[line {} does not fit the output budget; request a smaller range or search the file instead]",
                self.first_line
            ));
        } else if self.has_more() {
            let reason = if self.budget_exhausted { " (output budget reached)" } else { "" };
            notes.push(format!(
                "[showing lines {}-{} of {total}{reason}; continue with offset={}]",
                self.first_line,
                self.last_line(),
                self.last_line() + 1
            ));
        } else if self.first_line > 1 {
            notes.push(format!(
                "[showing lines {}-{} of {total} (end of file)]",
                self.first_line,
                self.last_line()
            ));
        }
        if self.clipped_lines > 0 {
            notes.push(format!(
                "[{} longer than {MAX_LINE_CHARS} chars truncated]",
                crate::truncate::pluralize(self.clipped_lines, "line")
            ));
        }
        if self.lossy {
            notes.push("[invalid UTF-8 bytes are shown as \u{fffd}]".to_owned());
        }
        (!notes.is_empty()).then(|| notes.join("\n"))
    }
}

/// Scan `path` and return the requested window. Blocking: call from `spawn_blocking`.
pub(crate) fn read_window(
    path: &Path,
    options: ReadOptions,
    cancellation: &CancellationToken,
) -> io::Result<FileRead> {
    let mut file = File::open(path)?;
    let file_bytes = file.metadata()?.len();
    let mut scanner = Scanner::new(options);
    let mut buffer = vec![0_u8; 64 * 1024];
    let mut scanned = 0_u64;
    let mut total_is_exact = true;
    loop {
        if cancellation.is_cancelled() {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"));
        }
        let read = match file.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        let mut chunk = &buffer[..read];
        if scanned == 0 {
            if let Some(kind) = binary_kind(&chunk[..chunk.len().min(SNIFF_BYTES)]) {
                return Ok(FileRead::Binary { kind, bytes: file_bytes });
            }
            chunk = chunk.strip_prefix(UTF8_BOM).unwrap_or(chunk);
        }
        scanner.feed(chunk);
        scanned += read as u64;
        if scanner.past_window() && scanned >= MAX_COUNT_SCAN_BYTES && scanned < file_bytes {
            total_is_exact = false;
            break;
        }
    }
    Ok(FileRead::Text(scanner.finish(total_is_exact)))
}

struct Scanner {
    options: ReadOptions,
    /// One-based number of the line currently being accumulated.
    line: usize,
    /// Whether the current line has any bytes yet.
    partial: bool,
    capture: Vec<u8>,
    line_bytes: usize,
    body: String,
    returned: usize,
    budget_exhausted: bool,
    clipped: usize,
    lossy: bool,
}

impl Scanner {
    fn new(options: ReadOptions) -> Self {
        Self {
            options,
            line: 1,
            partial: false,
            capture: Vec::new(),
            line_bytes: 0,
            body: String::new(),
            returned: 0,
            budget_exhausted: false,
            clipped: 0,
            lossy: false,
        }
    }

    fn wants_current_line(&self) -> bool {
        !self.budget_exhausted
            && self.line >= self.options.offset
            && self.returned < self.options.limit
    }

    fn past_window(&self) -> bool {
        self.line >= self.options.offset && !self.wants_current_line()
    }

    fn feed(&mut self, mut chunk: &[u8]) {
        while !chunk.is_empty() {
            if self.past_window() {
                // Only the line count matters from here on.
                let breaks = chunk.iter().filter(|byte| **byte == b'\n').count();
                self.line += breaks;
                self.partial = if breaks == 0 { true } else { chunk.last() != Some(&b'\n') };
                return;
            }
            match chunk.iter().position(|byte| *byte == b'\n') {
                Some(position) => {
                    self.push(&chunk[..position]);
                    self.end_line();
                    chunk = &chunk[position + 1..];
                }
                None => {
                    self.push(chunk);
                    return;
                }
            }
        }
    }

    fn push(&mut self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        self.partial = true;
        self.line_bytes += bytes.len();
        if self.wants_current_line() {
            let room = LINE_CAPTURE_BYTES.saturating_sub(self.capture.len());
            self.capture.extend_from_slice(&bytes[..bytes.len().min(room)]);
        }
    }

    fn end_line(&mut self) {
        if self.wants_current_line() {
            self.emit();
        }
        self.capture.clear();
        self.line_bytes = 0;
        self.partial = false;
        self.line += 1;
    }

    fn emit(&mut self) {
        let byte_clipped = self.line_bytes > self.capture.len();
        let mut raw = self.capture.as_slice();
        if !byte_clipped {
            raw = raw.strip_suffix(b"\r").unwrap_or(raw);
        } else if let Err(error) = std::str::from_utf8(raw) {
            // The capture limit may have split a character; that is not invalid input.
            if error.error_len().is_none() {
                raw = &raw[..error.valid_up_to()];
            }
        }
        let decoded = String::from_utf8_lossy(raw);
        self.lossy |= matches!(decoded, std::borrow::Cow::Owned(_));
        let shown = if byte_clipped {
            let end = decoded.char_indices().nth(MAX_LINE_CHARS).map_or(decoded.len(), |(i, _)| i);
            self.clipped += 1;
            format!("{}… [line is {}]", &decoded[..end], format_bytes(self.line_bytes))
        } else {
            let shown = truncate_line(&decoded, MAX_LINE_CHARS);
            self.clipped += usize::from(matches!(shown, std::borrow::Cow::Owned(_)));
            shown.into_owned()
        };
        let entry = format!("{:>6}\t{shown}", self.line);
        let separator = usize::from(!self.body.is_empty());
        if self.body.len() + separator + entry.len() > self.options.max_bytes {
            self.budget_exhausted = true;
            if !self.body.is_empty() {
                return;
            }
            // Always return something for the first line rather than an empty page.
            let end = floor_char_boundary(&entry, self.options.max_bytes);
            if end == 0 {
                return;
            }
            self.body.push_str(&entry[..end]);
            self.clipped += usize::from(!byte_clipped && shown.len() == decoded.len());
        } else {
            if separator == 1 {
                self.body.push('\n');
            }
            self.body.push_str(&entry);
        }
        self.returned += 1;
    }

    fn finish(mut self, total_is_exact: bool) -> TextWindow {
        let total_lines = if self.partial {
            if self.wants_current_line() {
                self.emit();
            }
            self.line
        } else {
            self.line - 1
        };
        TextWindow {
            body: self.body,
            first_line: self.options.offset,
            returned_lines: self.returned,
            total_lines,
            total_is_exact,
            budget_exhausted: self.budget_exhausted,
            clipped_lines: self.clipped,
            lossy: self.lossy,
        }
    }
}

/// Name the kind of binary content at the start of a file, or `None` for text.
fn binary_kind(head: &[u8]) -> Option<&'static str> {
    const SIGNATURES: &[(&[u8], &str)] = &[
        (b"\x89PNG\r\n\x1a\n", "PNG image"),
        (b"\xFF\xD8\xFF", "JPEG image"),
        (b"GIF87a", "GIF image"),
        (b"GIF89a", "GIF image"),
        (b"%PDF-", "PDF document"),
        (b"PK\x03\x04", "ZIP archive (or Office/JAR file)"),
        (b"\x1F\x8B", "gzip archive"),
        (b"\x7FELF", "ELF executable"),
        (b"\xCF\xFA\xED\xFE", "Mach-O executable"),
        (b"\xCA\xFE\xBA\xBE", "Mach-O or Java class file"),
        (b"\0asm", "WebAssembly module"),
        (b"SQLite format 3\0", "SQLite database"),
        (b"\xFF\xFE", "UTF-16 text"),
        (b"\xFE\xFF", "UTF-16 text"),
    ];
    SIGNATURES
        .iter()
        .find(|(signature, _)| head.starts_with(signature))
        .map(|(_, kind)| *kind)
        .or_else(|| head.contains(&0).then_some("binary data"))
}

pub(crate) fn binary_message(kind: &str, bytes: u64) -> String {
    format!(
        "binary file ({kind}, {}); this tool only returns text. Inspect it with run_command (for example `file` or `xxd | head`) if you need its contents",
        format_bytes(bytes as usize)
    )
}

/// Body budget that leaves room for the footer whenever the output budget can afford one.
pub(crate) fn body_budget(max_output_bytes: usize) -> usize {
    if max_output_bytes >= FOOTER_RESERVE * 4 {
        max_output_bytes - FOOTER_RESERVE
    } else {
        max_output_bytes
    }
}

/// Run [`read_window`] off the async runtime, honouring cancellation.
pub(crate) async fn read_window_async(
    path: std::path::PathBuf,
    options: ReadOptions,
    cancellation: &CancellationToken,
) -> Result<io::Result<FileRead>, ToolError> {
    let token = cancellation.clone();
    let task = tokio::task::spawn_blocking(move || read_window(&path, options, &token));
    let result = tokio::select! {
        biased;
        () = cancellation.cancelled() => return Err(ToolError::Cancelled),
        result = task => result,
    };
    match result {
        Ok(Err(error)) if error.kind() == io::ErrorKind::Interrupted => Err(ToolError::Cancelled),
        Ok(result) => Ok(result),
        Err(error) => Err(ToolError::Denied(format!("file read task failed: {error}"))),
    }
}

#[async_trait]
impl Tool for ReadFile {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "read_file".into(),
            description: "Read a text file with `cat -n` style line numbers (number, tab, line). \
Returns up to 2000 lines from `offset`; when more remain, a footer such as `[showing lines 1-2000 of 8412; continue with offset=2001]` says how to page. \
For large files prefer search_content to find the relevant lines, then read just that range. \
Lines over 2000 characters are truncated; binary files are reported, not dumped. \
The line-number prefix is not part of the file: omit it when passing text to edit_file.".into(),
            input_schema: json!({
                "type": "object",
                "additionalProperties": false,
                "required": ["path"],
                "properties": {
                    "path": { "type": "string", "description": "Workspace-relative file path" },
                    "offset": { "type": "integer", "minimum": 1, "default": 1, "description": "One-based line number to start from" },
                    "limit": { "type": "integer", "minimum": 1, "maximum": MAX_LINE_LIMIT, "default": DEFAULT_LINE_LIMIT, "description": "Maximum number of lines to return" }
                }
            }),
        }
    }

    async fn execute(&self, value: Value, context: &ToolContext) -> Result<ToolOutput, ToolError> {
        let args: Args = arguments(value, "read_file")?;
        let offset = args.offset.unwrap_or(1);
        let limit = args.limit.unwrap_or(DEFAULT_LINE_LIMIT).min(MAX_LINE_LIMIT);
        if offset == 0 || limit == 0 {
            return Err(ToolError::invalid("read_file", "offset and limit must be at least 1"));
        }
        let path = context.workspace.resolve(&args.path)?;
        let display_path = match context.workspace.display_path(&path) {
            path if path.is_empty() => ".".to_owned(),
            path => path,
        };
        check_readable(context, &path, &display_path).await?;

        let options =
            ReadOptions { offset, limit, max_bytes: body_budget(context.max_output_bytes) };
        let window = match read_window_async(path, options, &context.cancellation).await? {
            Ok(FileRead::Text(window)) => window,
            Ok(FileRead::Binary { kind, bytes }) => {
                return Err(ToolError::io(
                    &display_path,
                    io::Error::new(io::ErrorKind::InvalidData, binary_message(kind, bytes)),
                ));
            }
            Err(error) => return Err(ToolError::io(&display_path, error)),
        };
        if window.total_lines == 0 {
            let note = format!("[{display_path} is empty]");
            let clamped = truncate_head(&note, context.max_output_bytes);
            return Ok(ToolOutput::text(clamped.text)
                .with_structured(json!({
                    "path": display_path,
                    "offset": offset,
                    "returned_lines": 0,
                    "total_lines": 0,
                    "truncated": clamped.truncated,
                }))
                .truncated(clamped.truncated));
        }
        if offset > window.total_lines {
            return Err(ToolError::invalid(
                "read_file",
                format!(
                    "offset {offset} is past the end of {display_path}, which has {} lines",
                    window.total_lines
                ),
            ));
        }

        let mut text = window.body.clone();
        if let Some(footer) = window.footer() {
            if !text.is_empty() {
                text.push('\n');
            }
            text.push_str(&footer);
        }
        let clamped = truncate_head(&text, context.max_output_bytes);
        let truncated = window.truncated() || clamped.truncated;
        let next_offset = window.has_more().then(|| window.last_line() + 1);
        Ok(ToolOutput::text(clamped.text)
            .with_structured(json!({
                "path": display_path,
                "offset": offset,
                "returned_lines": window.returned_lines,
                "total_lines": window.total_lines,
                "total_lines_exact": window.total_is_exact,
                "next_offset": next_offset,
                "truncated": truncated,
            }))
            .truncated(truncated))
    }
}

/// Reject missing paths (with suggestions), directories and special files before reading.
pub(crate) async fn check_readable(
    context: &ToolContext,
    path: &Path,
    display_path: &str,
) -> Result<(), ToolError> {
    let metadata = match tokio::fs::metadata(path).await {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Err(missing_file_error(&context.workspace, display_path).await);
        }
        Err(error) => return Err(ToolError::io(display_path, error)),
    };
    let problem = if metadata.is_dir() {
        "is a directory, not a file; use list_files or glob to see its contents"
    } else if !metadata.is_file() {
        "is not a regular file"
    } else {
        return Ok(());
    };
    Err(ToolError::io(display_path, io::Error::new(io::ErrorKind::InvalidInput, problem)))
}

#[cfg(test)]
mod tests {
    use tempfile::tempdir;
    use tokio::fs;

    use super::*;
    use crate::Workspace;

    fn context(root: &Path) -> ToolContext {
        ToolContext::new(Workspace::new(root).unwrap())
    }

    async fn read(root: &Path, arguments: Value) -> Result<ToolOutput, ToolError> {
        ReadFile.execute(arguments, &context(root)).await
    }

    fn scan(text: &[u8], offset: usize, limit: usize, max_bytes: usize) -> TextWindow {
        let mut scanner = Scanner::new(ReadOptions { offset, limit, max_bytes });
        // Feed in awkward chunk sizes to exercise every boundary.
        for chunk in text.chunks(3) {
            scanner.feed(chunk);
        }
        scanner.finish(true)
    }

    #[tokio::test]
    async fn reads_a_bounded_line_window() {
        let temp = tempdir().unwrap();
        fs::write(temp.path().join("test.txt"), "one\ntwo\nthree\nfour").await.unwrap();
        let output =
            read(temp.path(), json!({"path":"test.txt","offset":2,"limit":2})).await.unwrap();
        assert_eq!(
            output.output,
            "     2\ttwo\n     3\tthree\n[showing lines 2-3 of 4; continue with offset=4]"
        );
        assert!(output.truncated);
        assert_eq!(output.structured["next_offset"], 4);
        assert_eq!(output.structured["total_lines"], 4);
    }

    #[tokio::test]
    async fn a_whole_small_file_has_no_footer() {
        let temp = tempdir().unwrap();
        fs::write(temp.path().join("a.txt"), "alpha\n\nbeta\n").await.unwrap();
        let output = read(temp.path(), json!({"path":"a.txt"})).await.unwrap();
        assert_eq!(output.output, "     1\talpha\n     2\t\n     3\tbeta");
        assert!(!output.truncated);
        assert_eq!(output.structured["next_offset"], Value::Null);
        assert_eq!(output.structured["returned_lines"], 3);
    }

    #[tokio::test]
    async fn the_last_page_says_it_reached_the_end() {
        let temp = tempdir().unwrap();
        fs::write(temp.path().join("a.txt"), "1\n2\n3\n").await.unwrap();
        let output = read(temp.path(), json!({"path":"a.txt","offset":3})).await.unwrap();
        assert_eq!(output.output, "     3\t3\n[showing lines 3-3 of 3 (end of file)]");
        assert!(!output.truncated);
    }

    #[tokio::test]
    async fn default_limit_pages_long_files_with_a_continuation_hint() {
        let temp = tempdir().unwrap();
        let text = (1..=8412).map(|line| format!("line {line}\n")).collect::<String>();
        fs::write(temp.path().join("long.txt"), text).await.unwrap();
        let output = read(temp.path(), json!({"path":"long.txt"})).await.unwrap();
        assert!(output.output.starts_with("     1\tline 1\n     2\tline 2\n"));
        assert!(
            output.output.ends_with(
                "  2000\tline 2000\n[showing lines 1-2000 of 8412; continue with offset=2001]"
            ),
            "{}",
            &output.output[output.output.len() - 120..]
        );
        assert!(output.truncated);

        let next =
            read(temp.path(), json!({"path":"long.txt","offset":8000,"limit":2000})).await.unwrap();
        assert!(
            next.output
                .ends_with("  8412\tline 8412\n[showing lines 8000-8412 of 8412 (end of file)]")
        );
        assert!(!next.truncated);
    }

    #[tokio::test]
    async fn the_byte_budget_ends_a_page_on_a_line_boundary_and_says_how_to_continue() {
        let temp = tempdir().unwrap();
        let text = (1..=500).map(|line| format!("{line:0>60}\n")).collect::<String>();
        fs::write(temp.path().join("wide.txt"), text).await.unwrap();
        let mut context = context(temp.path());
        context.max_output_bytes = 2000;
        let output = ReadFile.execute(json!({"path":"wide.txt"}), &context).await.unwrap();
        assert!(output.output.len() <= 2000);
        let footer = output.output.lines().last().unwrap();
        assert_eq!(
            footer,
            "[showing lines 1-26 of 500 (output budget reached); continue with offset=27]"
        );
        assert_eq!(output.structured["next_offset"], 27);
        // Every returned line is complete.
        for line in output.output.lines().filter(|line| !line.starts_with('[')) {
            assert_eq!(line.len(), 67, "{line}");
        }
    }

    #[tokio::test]
    async fn long_lines_are_truncated_with_a_note() {
        let temp = tempdir().unwrap();
        let text = format!("short\n{}\nafter\n", "x".repeat(5000));
        fs::write(temp.path().join("min.js"), text).await.unwrap();
        let output = read(temp.path(), json!({"path":"min.js"})).await.unwrap();
        let lines: Vec<&str> = output.output.lines().collect();
        assert_eq!(lines[0], "     1\tshort");
        assert!(lines[1].ends_with("x… [+3,000 chars]"), "{}", &lines[1][lines[1].len() - 40..]);
        assert_eq!(lines[2], "     3\tafter");
        assert_eq!(lines[3], "[1 line longer than 2000 chars truncated]");
        assert!(output.truncated);
    }

    #[tokio::test]
    async fn a_single_gigantic_line_is_read_with_bounded_memory() {
        let temp = tempdir().unwrap();
        fs::write(temp.path().join("bundle.js"), "界".repeat(700_000)).await.unwrap();
        let output = read(temp.path(), json!({"path":"bundle.js"})).await.unwrap();
        assert!(output.output.starts_with("     1\t界界"));
        assert!(output.output.contains("… [line is 2.0 MB]"), "{}", output.output.len());
        assert!(output.output.len() < 9000, "{}", output.output.len());
        assert!(!output.output.contains('\u{fffd}'));
        assert_eq!(output.structured["total_lines"], 1);
    }

    #[tokio::test]
    async fn binary_files_are_identified_instead_of_dumped() {
        let temp = tempdir().unwrap();
        fs::write(temp.path().join("logo.png"), b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR").await.unwrap();
        fs::write(temp.path().join("blob.bin"), b"abc\0def").await.unwrap();
        fs::write(temp.path().join("utf16.txt"), b"\xFF\xFEh\0i\0").await.unwrap();
        let png = read(temp.path(), json!({"path":"logo.png"})).await.unwrap_err().to_string();
        assert!(png.starts_with("I/O failed for logo.png: binary file (PNG image, 16 B)"), "{png}");
        assert!(png.contains("run_command"), "{png}");
        let blob = read(temp.path(), json!({"path":"blob.bin"})).await.unwrap_err().to_string();
        assert!(blob.contains("binary file (binary data, 7 B)"), "{blob}");
        let utf16 = read(temp.path(), json!({"path":"utf16.txt"})).await.unwrap_err().to_string();
        assert!(utf16.contains("UTF-16 text"), "{utf16}");
    }

    #[tokio::test]
    async fn invalid_utf8_is_shown_lossily_with_a_note() {
        let temp = tempdir().unwrap();
        fs::write(temp.path().join("latin1.txt"), b"caf\xe9\nplain\n").await.unwrap();
        let output = read(temp.path(), json!({"path":"latin1.txt"})).await.unwrap();
        assert_eq!(
            output.output,
            "     1\tcaf\u{fffd}\n     2\tplain\n[invalid UTF-8 bytes are shown as \u{fffd}]"
        );
    }

    #[tokio::test]
    async fn bom_and_crlf_are_not_shown() {
        let temp = tempdir().unwrap();
        fs::write(temp.path().join("win.txt"), b"\xEF\xBB\xBFfirst\r\nsecond\r\n").await.unwrap();
        let output = read(temp.path(), json!({"path":"win.txt"})).await.unwrap();
        assert_eq!(output.output, "     1\tfirst\n     2\tsecond");
    }

    #[tokio::test]
    async fn empty_files_are_reported_plainly() {
        let temp = tempdir().unwrap();
        fs::write(temp.path().join("empty.txt"), "").await.unwrap();
        fs::write(temp.path().join("bom.txt"), UTF8_BOM).await.unwrap();
        let output = read(temp.path(), json!({"path":"empty.txt"})).await.unwrap();
        assert_eq!(output.output, "[empty.txt is empty]");
        assert!(!output.truncated);
        assert_eq!(output.structured["total_lines"], 0);
        let bom = read(temp.path(), json!({"path":"bom.txt"})).await.unwrap();
        assert_eq!(bom.output, "[bom.txt is empty]");
    }

    #[tokio::test]
    async fn offsets_past_the_end_report_the_line_count() {
        let temp = tempdir().unwrap();
        fs::write(temp.path().join("a.txt"), "1\n2\n").await.unwrap();
        let error = read(temp.path(), json!({"path":"a.txt","offset":10})).await.unwrap_err();
        assert_eq!(
            error.to_string(),
            "invalid arguments for read_file: offset 10 is past the end of a.txt, which has 2 lines"
        );
        let zero = read(temp.path(), json!({"path":"a.txt","limit":0})).await.unwrap_err();
        assert!(zero.to_string().contains("must be at least 1"));
    }

    #[tokio::test]
    async fn missing_files_suggest_similar_names_and_directories_are_explained() {
        let temp = tempdir().unwrap();
        fs::create_dir(temp.path().join("src")).await.unwrap();
        fs::write(temp.path().join("src/lib.rs"), "").await.unwrap();
        let missing = read(temp.path(), json!({"path":"lib.rs"})).await.unwrap_err().to_string();
        assert_eq!(missing, "I/O failed for lib.rs: file not found. Did you mean: src/lib.rs?");
        let directory = read(temp.path(), json!({"path":"src"})).await.unwrap_err().to_string();
        assert!(
            directory.contains("src: is a directory, not a file; use list_files"),
            "{directory}"
        );
        let root = read(temp.path(), json!({"path":"."})).await.unwrap_err().to_string();
        assert!(root.contains("I/O failed for .: is a directory"), "{root}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn symlinks_are_followed_inside_the_workspace_only() {
        let temp = tempdir().unwrap();
        let outside = tempdir().unwrap();
        fs::write(temp.path().join("real.txt"), "inside\n").await.unwrap();
        fs::write(outside.path().join("secret.txt"), "secret\n").await.unwrap();
        fs::symlink("real.txt", temp.path().join("ok.txt")).await.unwrap();
        fs::symlink(outside.path().join("secret.txt"), temp.path().join("bad.txt")).await.unwrap();
        let ok = read(temp.path(), json!({"path":"ok.txt"})).await.unwrap();
        assert_eq!(ok.output, "     1\tinside");
        let bad = read(temp.path(), json!({"path":"bad.txt"})).await.unwrap_err();
        assert!(matches!(bad, ToolError::OutsideWorkspace(_)), "{bad}");
    }

    #[tokio::test]
    async fn cancellation_is_observed() {
        let temp = tempdir().unwrap();
        fs::write(temp.path().join("a.txt"), "text\n").await.unwrap();
        let context = context(temp.path());
        context.cancellation.cancel();
        let error = ReadFile.execute(json!({"path":"a.txt"}), &context).await.unwrap_err();
        assert!(matches!(error, ToolError::Cancelled));
    }

    #[test]
    fn scanner_counts_lines_like_a_text_editor() {
        for (text, total) in
            [("", 0), ("a", 1), ("a\n", 1), ("a\nb", 2), ("a\nb\n", 2), ("\n", 1), ("\n\n", 2)]
        {
            assert_eq!(scan(text.as_bytes(), 1, 10, 1024).total_lines, total, "{text:?}");
            // The count is the same whether or not the lines fall inside the window.
            assert_eq!(scan(text.as_bytes(), 1, 1, 1024).total_lines, total, "{text:?}");
            assert_eq!(scan(text.as_bytes(), 50, 1, 1024).total_lines, total, "{text:?}");
        }
    }

    #[test]
    fn scanner_windows_agree_with_a_naive_implementation() {
        // Property: for every offset/limit, the scanner returns exactly the lines a naive
        // split would, with correct numbering.
        let text = "alpha\r\n\nβeta 🦀\ngamma\r\n\r\nlast line without newline";
        let naive: Vec<&str> = text.lines().collect();
        for offset in 1..=naive.len() + 2 {
            for limit in 1..=naive.len() + 1 {
                let window = scan(text.as_bytes(), offset, limit, usize::MAX);
                let expected: Vec<String> = naive
                    .iter()
                    .enumerate()
                    .skip(offset - 1)
                    .take(limit)
                    .map(|(index, line)| format!("{:>6}\t{line}", index + 1))
                    .collect();
                assert_eq!(window.body, expected.join("\n"), "offset {offset} limit {limit}");
                assert_eq!(window.returned_lines, expected.len());
                assert_eq!(window.total_lines, naive.len());
                assert_eq!(window.has_more(), offset + expected.len() <= naive.len());
                assert!(!window.lossy);
            }
        }
    }

    #[test]
    fn scanner_never_exceeds_its_byte_budget() {
        let text = "🦀é界 line\n".repeat(50);
        for budget in 0..400 {
            let window = scan(text.as_bytes(), 1, 100, budget);
            assert!(window.body.len() <= budget, "budget {budget}: {}", window.body.len());
            assert!(window.budget_exhausted);
            assert!(window.has_more() || window.clipped_lines > 0);
            assert_eq!(window.total_lines, 50);
        }
    }

    #[test]
    fn recognises_common_binary_signatures() {
        assert_eq!(binary_kind(b"%PDF-1.7 ..."), Some("PDF document"));
        assert_eq!(binary_kind(b"\x7FELF\x02\x01"), Some("ELF executable"));
        assert_eq!(binary_kind(b"plain text"), None);
        assert_eq!(binary_kind(b""), None);
        assert_eq!(binary_kind("ünïcödé".as_bytes()), None);
    }
}
