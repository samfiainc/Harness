//! `edit_file`: targeted string replacement, plus the replacement engine and the safe-write
//! plumbing shared with `multi_edit` and `write_file`.
//!
//! The engine prefers an exact match. When there is none it walks a ladder of progressively
//! looser but still *safe* strategies, each of which is only accepted when it identifies exactly
//! one location. A failed edit reports the closest region of the file so the model can correct
//! its `old_string` in a single step instead of re-reading the file.

use std::{
    collections::HashMap,
    ops::Range,
    path::{Path, PathBuf},
    sync::{Arc, LazyLock, Mutex},
};

use async_trait::async_trait;
use harness_core::ToolSpec;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::{fs, sync::OwnedMutexGuard};

use crate::{
    Tool, ToolContext, ToolError, ToolOutput,
    diff::{DiffStats, compact_diff},
    fs::atomic_write,
    fuzzy::{
        NormalizeOptions, Normalized, describe_closest, line_number_at, missing_file_error,
        split_lines,
    },
    tool::arguments,
    truncate::{format_bytes, pluralize, truncate_middle},
};

/// Largest file the editing tools will load.
pub(crate) const MAX_EDIT_FILE_BYTES: u64 = 32 * 1024 * 1024;
/// Byte budget for the diff echoed back after a successful edit.
pub(crate) const MAX_DIFF_BYTES: usize = 6 * 1024;
/// Unchanged lines shown around each change in the echoed diff.
pub(crate) const DIFF_CONTEXT_LINES: usize = 2;
/// Lines of the closest region shown when an edit does not match.
const MAX_CLOSEST_LINES: usize = 12;
/// Most match locations listed in an ambiguity error.
const MAX_LISTED_MATCHES: usize = 10;

pub struct EditFile;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Args {
    path: String,
    old_string: String,
    new_string: String,
    #[serde(default)]
    replace_all: bool,
}

/// How `old_string` was located in the file.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Strategy {
    Exact,
    LineEndings,
    TrailingWhitespace,
    Indentation,
    Punctuation,
}

impl Strategy {
    /// Stable identifier reported in structured output.
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Exact => "exact",
            Self::LineEndings => "line_endings",
            Self::TrailingWhitespace => "trailing_whitespace",
            Self::Indentation => "indentation",
            Self::Punctuation => "unicode_punctuation",
        }
    }

    /// Model-facing note explaining a non-exact match; `None` for exact matches.
    pub(crate) fn note(self) -> Option<&'static str> {
        match self {
            Self::Exact => None,
            Self::LineEndings => Some("matched after normalising line endings"),
            Self::TrailingWhitespace => Some("matched ignoring trailing whitespace"),
            Self::Indentation => {
                Some("matched with shifted indentation; new_string was re-indented to fit")
            }
            Self::Punctuation => {
                Some("matched after normalising typographic quotes/dashes/spaces to ASCII")
            }
        }
    }
}

/// Dominant line terminator of a file.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum LineEnding {
    Lf,
    Crlf,
    /// No line breaks, or an inconsistent mixture: inserted text is left as sent.
    Unknown,
}

impl LineEnding {
    pub(crate) fn detect(text: &str) -> Self {
        let total = text.bytes().filter(|byte| *byte == b'\n').count();
        let crlf = text.matches("\r\n").count();
        match (total, crlf) {
            (0, _) => Self::Unknown,
            (_, 0) => Self::Lf,
            (total, crlf) if total == crlf => Self::Crlf,
            _ => Self::Unknown,
        }
    }

    /// Convert `text` to this line ending. Borrowed text is returned when nothing changes.
    pub(crate) fn apply(self, text: &str) -> std::borrow::Cow<'_, str> {
        use std::borrow::Cow;
        match self {
            Self::Crlf if text.contains('\n') => {
                Cow::Owned(text.replace("\r\n", "\n").replace('\n', "\r\n"))
            }
            Self::Lf if text.contains("\r\n") => Cow::Owned(text.replace("\r\n", "\n")),
            _ => Cow::Borrowed(text),
        }
    }
}

/// A UTF-8 text file split into its content and the encoding details to restore on write.
#[derive(Debug)]
pub(crate) struct TextFile {
    /// Whether the file starts with a UTF-8 byte-order mark.
    pub bom: bool,
    /// Content without the byte-order mark.
    pub text: String,
    pub line_ending: LineEnding,
}

impl TextFile {
    pub(crate) fn decode(bytes: Vec<u8>, display_path: &str) -> Result<Self, ToolError> {
        if bytes.contains(&0) {
            return Err(ToolError::Edit(format!(
                "{display_path} is a binary file ({}); only UTF-8 text can be edited",
                format_bytes(bytes.len())
            )));
        }
        let mut text = String::from_utf8(bytes).map_err(|error| {
            ToolError::Edit(format!(
                "{display_path} is not valid UTF-8 (first invalid byte at offset {}); only UTF-8 text can be edited",
                error.utf8_error().valid_up_to()
            ))
        })?;
        let bom = text.starts_with('\u{feff}');
        if bom {
            text.drain(..'\u{feff}'.len_utf8());
        }
        let line_ending = LineEnding::detect(&text);
        Ok(Self { bom, text, line_ending })
    }

    /// Serialise `text` with this file's byte-order mark restored.
    pub(crate) fn encode(&self, text: &str) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(text.len() + 3);
        if self.bom {
            bytes.extend_from_slice("\u{feff}".as_bytes());
        }
        bytes.extend_from_slice(text.as_bytes());
        bytes
    }
}

/// One requested replacement.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Replacement<'a> {
    pub old: &'a str,
    pub new: &'a str,
    pub replace_all: bool,
}

/// Result of applying a [`Replacement`].
#[derive(Debug)]
pub(crate) struct Applied {
    pub text: String,
    pub replacements: usize,
    pub strategy: Strategy,
    /// One-based line of each replacement in the text *before* the edit.
    pub lines: Vec<usize>,
}

/// Apply `edit` to `text`, returning the new text or a model-facing explanation of the failure.
pub(crate) fn apply_replacement(
    text: &str,
    line_ending: LineEnding,
    edit: Replacement<'_>,
) -> Result<Applied, String> {
    if edit.old.is_empty() {
        return Err(
            "old_string must not be empty; use write_file to create or overwrite a file".to_owned()
        );
    }
    if edit.old == edit.new {
        return Err("old_string and new_string are identical; nothing to change".to_owned());
    }

    let exact: Vec<Range<usize>> =
        text.match_indices(edit.old).map(|(start, matched)| start..start + matched.len()).collect();
    if !exact.is_empty() {
        if exact.len() > 1 && !edit.replace_all {
            return Err(ambiguous(text, &exact, Strategy::Exact));
        }
        let new = line_ending.apply(edit.new);
        return Ok(splice(text, &exact, &new, Strategy::Exact));
    }

    let old = edit.old.replace("\r\n", "\n");
    let new = line_ending.apply(edit.new);
    let line_endings = NormalizeOptions::default();
    let whitespace = NormalizeOptions { trailing_whitespace: true, punctuation: false };
    let punctuation = NormalizeOptions { trailing_whitespace: true, punctuation: true };

    if let Some(ranges) = normalized_matches(text, &old, line_endings) {
        return unique(text, ranges, &new, Strategy::LineEndings);
    }
    if let Some(ranges) = normalized_matches(text, &old, whitespace) {
        return unique(text, ranges, &new, Strategy::TrailingWhitespace);
    }
    let shifted = indentation_matches(text, &old);
    match shifted.len() {
        0 => {}
        1 => {
            let (range, shift) = &shifted[0];
            let reindented = line_ending.apply(&shift.apply(edit.new)).into_owned();
            return Ok(splice(
                text,
                std::slice::from_ref(range),
                &reindented,
                Strategy::Indentation,
            ));
        }
        _ => {
            let ranges: Vec<Range<usize>> = shifted.into_iter().map(|(range, _)| range).collect();
            return Err(ambiguous(text, &ranges, Strategy::Indentation));
        }
    }
    if let Some(ranges) = normalized_matches(text, &old, punctuation) {
        return unique(text, ranges, &new, Strategy::Punctuation);
    }

    Err(not_found(text, &old))
}

/// Matches of `old` in `text` under `options`, or `None` when there are none.
fn normalized_matches(
    text: &str,
    old: &str,
    options: NormalizeOptions,
) -> Option<Vec<Range<usize>>> {
    let haystack = Normalized::new(text, options);
    let needle = Normalized::new(old, options);
    // If normalising shortened the needle's final line, the match is only trustworthy where the
    // file's line ends too; otherwise "foo  " could match the "foo" in "foo bar".
    let needle_tail_trimmed =
        needle.text().len() < old.len() && !needle.text().ends_with('\n') && {
            let last_line = old.rsplit('\n').next().unwrap_or(old);
            last_line.ends_with([' ', '\t'])
        };
    let ranges = haystack.find_all(needle.text(), needle_tail_trimmed);
    (!ranges.is_empty()).then_some(ranges)
}

fn unique(
    text: &str,
    ranges: Vec<Range<usize>>,
    new: &str,
    strategy: Strategy,
) -> Result<Applied, String> {
    if ranges.len() > 1 {
        return Err(ambiguous(text, &ranges, strategy));
    }
    Ok(splice(text, &ranges, new, strategy))
}

fn splice(text: &str, ranges: &[Range<usize>], new: &str, strategy: Strategy) -> Applied {
    let removed: usize = ranges.iter().map(ExactSizeIterator::len).sum();
    let mut updated = String::with_capacity(text.len() - removed + new.len() * ranges.len());
    let mut lines = Vec::with_capacity(ranges.len());
    let mut cursor = 0;
    let mut line = 1;
    for range in ranges {
        line += text.as_bytes()[cursor..range.start].iter().filter(|byte| **byte == b'\n').count();
        lines.push(line);
        updated.push_str(&text[cursor..range.start]);
        updated.push_str(new);
        line += text.as_bytes()[range.clone()].iter().filter(|byte| **byte == b'\n').count();
        cursor = range.end;
    }
    updated.push_str(&text[cursor..]);
    Applied { text: updated, replacements: ranges.len(), strategy, lines }
}

fn ambiguous(text: &str, ranges: &[Range<usize>], strategy: Strategy) -> String {
    let mut lines: Vec<String> = ranges
        .iter()
        .take(MAX_LISTED_MATCHES)
        .map(|range| line_number_at(text, range.start).to_string())
        .collect();
    if ranges.len() > MAX_LISTED_MATCHES {
        lines.push("…".to_owned());
    }
    let how = match strategy {
        Strategy::Exact => String::new(),
        other => format!(" ({})", other.note().unwrap_or(other.name())),
    };
    let remedy = if strategy == Strategy::Exact {
        "Include more surrounding lines to make it unique, or set replace_all=true to change every occurrence."
    } else {
        "Include more surrounding lines, copied exactly from the file, to make it unique."
    };
    format!(
        "old_string matches {} locations{how}, at lines {}. {remedy} The file was not changed.",
        ranges.len(),
        lines.join(", ")
    )
}

fn not_found(text: &str, old: &str) -> String {
    let mut message = String::from(
        "old_string was not found (tried exact, then ignoring line endings, trailing whitespace, indentation shifts and typographic punctuation). The file was not changed.",
    );
    match describe_closest(&split_lines(text), &split_lines(old), MAX_CLOSEST_LINES) {
        Some(closest) => {
            message.push('\n');
            message.push_str(&closest);
            message.push_str("\nRetry with old_string copied exactly from the lines above.");
        }
        None => message.push_str(
            "\nNothing in the file resembles old_string; read the file again before retrying.",
        ),
    }
    message
}

/// A uniform change of leading whitespace between `old_string` and the file.
#[derive(Clone, Debug, Eq, PartialEq)]
enum IndentShift {
    /// The file is indented by this much more than `old_string`.
    Add(String),
    /// The file is indented by this much less than `old_string`.
    Remove(String),
}

impl IndentShift {
    /// Apply the same shift to replacement text so it lands at the file's indentation.
    fn apply(&self, text: &str) -> String {
        let mut shifted = String::with_capacity(text.len() + 64);
        for line in text.split_inclusive('\n') {
            let body = line.trim_end_matches(['\n', '\r']);
            if body.trim().is_empty() {
                shifted.push_str(line);
                continue;
            }
            match self {
                Self::Add(prefix) => {
                    shifted.push_str(prefix);
                    shifted.push_str(line);
                }
                Self::Remove(prefix) => match line.strip_prefix(prefix.as_str()) {
                    Some(rest) => shifted.push_str(rest),
                    None => {
                        // Less indented than the shift: remove what leading whitespace exists.
                        let indent = body.len() - body.trim_start_matches([' ', '\t']).len();
                        shifted.push_str(&line[indent.min(prefix.len())..]);
                    }
                },
            }
        }
        shifted
    }
}

fn indent_of(line: &str) -> &str {
    &line[..line.len() - line.trim_start_matches([' ', '\t']).len()]
}

/// Whole-line windows of `text` equal to `old` except for a uniform indentation shift (and
/// trailing whitespace).
fn indentation_matches(text: &str, old: &str) -> Vec<(Range<usize>, IndentShift)> {
    let mut old_lines: Vec<&str> = old.split('\n').collect();
    let consumes_final_terminator = old_lines.last() == Some(&"") && old_lines.len() > 1;
    if consumes_final_terminator {
        old_lines.pop();
    }
    if old_lines.iter().all(|line| line.trim().is_empty()) {
        return Vec::new();
    }

    // (start of line, end of text without terminator, end including terminator)
    let mut file_lines: Vec<(usize, usize, usize)> = Vec::new();
    let mut start = 0;
    for line in text.split_inclusive('\n') {
        let end = start + line.len();
        let body =
            line.strip_suffix('\n').map_or(line, |body| body.strip_suffix('\r').unwrap_or(body));
        file_lines.push((start, start + body.len(), end));
        start = end;
    }
    if old_lines.len() > file_lines.len() {
        return Vec::new();
    }

    let mut matches = Vec::new();
    'windows: for window in 0..=file_lines.len() - old_lines.len() {
        let mut shift: Option<IndentShift> = None;
        for (offset, old_line) in old_lines.iter().enumerate() {
            let (line_start, text_end, _) = file_lines[window + offset];
            let file_line = &text[line_start..text_end];
            if file_line.trim() != old_line.trim() {
                continue 'windows;
            }
            if old_line.trim().is_empty() {
                continue;
            }
            let (file_indent, old_indent) = (indent_of(file_line), indent_of(old_line));
            let line_shift = if let Some(prefix) = file_indent.strip_suffix(old_indent) {
                IndentShift::Add(prefix.to_owned())
            } else if let Some(prefix) = old_indent.strip_suffix(file_indent) {
                IndentShift::Remove(prefix.to_owned())
            } else {
                continue 'windows;
            };
            match &shift {
                None => shift = Some(line_shift),
                Some(existing) if *existing == line_shift => {}
                Some(_) => continue 'windows,
            }
        }
        let Some(shift) = shift else { continue };
        let first = file_lines[window];
        let last = file_lines[window + old_lines.len() - 1];
        let end = if consumes_final_terminator { last.2 } else { last.1 };
        matches.push((first.0..end, shift));
    }
    matches
}

/// Serialises edits to one file within this process so concurrent tool calls cannot interleave
/// their read-modify-write cycles.
pub(crate) struct PathLock {
    path: PathBuf,
    cell: Arc<tokio::sync::Mutex<()>>,
    guard: Option<OwnedMutexGuard<()>>,
}

static PATH_LOCKS: LazyLock<Mutex<HashMap<PathBuf, Arc<tokio::sync::Mutex<()>>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn path_locks() -> std::sync::MutexGuard<'static, HashMap<PathBuf, Arc<tokio::sync::Mutex<()>>>> {
    // The map only holds lock cells, so a panic elsewhere cannot leave it inconsistent.
    PATH_LOCKS.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

pub(crate) async fn lock_path(path: &Path) -> PathLock {
    let cell = Arc::clone(path_locks().entry(path.to_path_buf()).or_default());
    let guard = Arc::clone(&cell).lock_owned().await;
    PathLock { path: path.to_path_buf(), cell, guard: Some(guard) }
}

impl Drop for PathLock {
    fn drop(&mut self) {
        self.guard.take();
        let mut locks = path_locks();
        // Two references remain when nobody else is waiting: the map's and this guard's.
        if Arc::strong_count(&self.cell) <= 2 {
            locks.remove(&self.path);
        }
    }
}

/// Resolve the file an edit should be written to: in-workspace symlinks are followed so the
/// link itself survives the atomic rename.
pub(crate) async fn write_target(path: PathBuf) -> PathBuf {
    match fs::symlink_metadata(&path).await {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            fs::canonicalize(&path).await.unwrap_or(path)
        }
        _ => path,
    }
}

/// Load an existing text file for editing, with actionable errors for the common failures.
pub(crate) async fn load_text_file(
    context: &ToolContext,
    path: &Path,
    display_path: &str,
) -> Result<(Vec<u8>, TextFile), ToolError> {
    let metadata = match fs::metadata(path).await {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(missing_file_error(&context.workspace, display_path).await);
        }
        Err(error) => return Err(ToolError::io(display_path, error)),
    };
    if metadata.is_dir() {
        return Err(ToolError::Edit(format!("{display_path} is a directory, not a file")));
    }
    if metadata.len() > MAX_EDIT_FILE_BYTES {
        return Err(ToolError::Edit(format!(
            "{display_path} is {}, larger than the {} editing limit; use run_command with a stream editor instead",
            format_bytes(metadata.len() as usize),
            format_bytes(MAX_EDIT_FILE_BYTES as usize)
        )));
    }
    let bytes = fs::read(path).await.map_err(|error| ToolError::io(display_path, error))?;
    let file = TextFile::decode(bytes.clone(), display_path)?;
    Ok((bytes, file))
}

/// Write `updated` to `path` atomically, recording a checkpoint first.
///
/// `expected` is the content the change was computed from (`None` when the file should not
/// exist). If the file no longer matches it, another writer got there first and the change is
/// rejected rather than silently overwriting their work.
pub(crate) async fn commit_change(
    context: &ToolContext,
    path: &Path,
    display_path: &str,
    expected: Option<&[u8]>,
    updated: &[u8],
) -> Result<(), ToolError> {
    if context.cancellation.is_cancelled() {
        return Err(ToolError::Cancelled);
    }
    let current = match fs::read(path).await {
        Ok(bytes) => Some(bytes),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(ToolError::io(display_path, error)),
    };
    if current.as_deref() != expected {
        return Err(ToolError::Edit(format!(
            "{display_path} changed on disk while the edit was being prepared; read it again and retry"
        )));
    }
    let pending = match &context.checkpoint {
        Some(checkpoint) => Some(checkpoint.before_change(&context.workspace, path).await?),
        None => None,
    };
    atomic_write(path, updated).await?;
    if let Some(pending) = pending {
        pending.commit().await?;
    }
    Ok(())
}

/// Render the summary line, optional strategy note, and diff for a successful edit.
pub(crate) fn edit_summary(
    display_path: &str,
    before: &str,
    after: &str,
    replacements: usize,
    lines: &[usize],
    notes: &[String],
    max_output_bytes: usize,
) -> (String, DiffStats) {
    let (diff, stats) = compact_diff(before, after, DIFF_CONTEXT_LINES, MAX_DIFF_BYTES);
    let location = match lines {
        [] => String::new(),
        [line] => format!(" at line {line}"),
        [first, .., last] => format!(" at lines {first}-{last}"),
    };
    let mut output = format!(
        "Edited {display_path}: {}{location} ({stats})",
        pluralize(replacements, "replacement")
    );
    for note in notes {
        output.push_str("\nNote: ");
        output.push_str(note);
    }
    if !diff.is_empty() {
        output.push('\n');
        output.push_str(&diff);
    }
    (truncate_middle(&output, max_output_bytes).text, stats)
}

#[async_trait]
impl Tool for EditFile {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "edit_file".into(),
            description: "Replace one occurrence of old_string with new_string in an existing UTF-8 text file. \
old_string must identify a single location: include enough surrounding lines to make it unique, copied exactly from read_file output without the line-number prefix. \
Set replace_all=true to change every occurrence (e.g. renaming a symbol). \
Small slips in line endings, trailing whitespace, uniform indentation or typographic quotes are tolerated only when they still identify exactly one location, and are reported. \
On failure the file is untouched and the error shows the closest text in the file. \
Line endings, BOM and permissions are preserved. Use multi_edit for several changes to one file and write_file to create files.".into(),
            input_schema: json!({
                "type": "object",
                "additionalProperties": false,
                "required": ["path", "old_string", "new_string"],
                "properties": {
                    "path": { "type": "string", "description": "Workspace-relative path of an existing file" },
                    "old_string": { "type": "string", "minLength": 1, "description": "Exact text to replace, including indentation; must be unique in the file unless replace_all is true" },
                    "new_string": { "type": "string", "description": "Replacement text; must differ from old_string (empty deletes old_string)" },
                    "replace_all": { "type": "boolean", "default": false, "description": "Replace every exact occurrence instead of requiring a unique match" }
                }
            }),
        }
    }

    async fn execute(&self, value: Value, context: &ToolContext) -> Result<ToolOutput, ToolError> {
        let args: Args = arguments(value, "edit_file")?;
        let requested = context.workspace.resolve(&args.path)?;
        let display_path = context.workspace.display_path(&requested);
        let path = write_target(requested).await;
        let _lock = lock_path(&path).await;
        let (original, file) = load_text_file(context, &path, &display_path).await?;
        let applied = apply_replacement(
            &file.text,
            file.line_ending,
            Replacement {
                old: &args.old_string,
                new: &args.new_string,
                replace_all: args.replace_all,
            },
        )
        .map_err(|message| ToolError::Edit(format!("{display_path}: {message}")))?;
        commit_change(context, &path, &display_path, Some(&original), &file.encode(&applied.text))
            .await?;

        let notes: Vec<String> = applied.strategy.note().map(str::to_owned).into_iter().collect();
        let (output, stats) = edit_summary(
            &display_path,
            &file.text,
            &applied.text,
            applied.replacements,
            &applied.lines,
            &notes,
            context.max_output_bytes,
        );
        Ok(ToolOutput::text(output).with_structured(json!({
            "path": display_path,
            "replacements": applied.replacements,
            "strategy": applied.strategy.name(),
            "added": stats.added,
            "removed": stats.removed,
            "lines": applied.lines,
        })))
    }
}

#[cfg(test)]
mod tests {
    use tempfile::tempdir;

    use super::*;
    use crate::Workspace;

    fn replace(text: &str, old: &str, new: &str) -> Result<Applied, String> {
        apply_replacement(
            text,
            LineEnding::detect(text),
            Replacement { old, new, replace_all: false },
        )
    }

    async fn run(root: &Path, arguments: Value) -> Result<ToolOutput, ToolError> {
        EditFile.execute(arguments, &ToolContext::new(Workspace::new(root).unwrap())).await
    }

    #[test]
    fn exact_match_is_preferred_and_reports_its_line() {
        let applied = replace("one\ntwo\nthree\n", "two", "2").unwrap();
        assert_eq!(applied.text, "one\n2\nthree\n");
        assert_eq!(applied.strategy, Strategy::Exact);
        assert_eq!((applied.replacements, applied.lines), (1, vec![2]));
    }

    #[test]
    fn ambiguous_exact_match_lists_every_line() {
        let error = replace("x = 1\ny = 2\nx = 1\n\nx = 1\n", "x = 1", "x = 9").unwrap_err();
        assert!(error.starts_with("old_string matches 3 locations, at lines 1, 3, 5."), "{error}");
        assert!(error.contains("replace_all=true"), "{error}");
        assert!(error.contains("The file was not changed."), "{error}");
    }

    #[test]
    fn ambiguity_listing_is_bounded() {
        let text = "dup\n".repeat(500);
        let error = replace(&text, "dup", "x").unwrap_err();
        assert!(error.contains("matches 500 locations"), "{error}");
        assert!(error.contains("lines 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, …."), "{error}");
        assert!(error.len() < 400);
    }

    #[test]
    fn replace_all_changes_every_occurrence_and_tracks_lines() {
        let applied = apply_replacement(
            "a b\na\n\nb a\n",
            LineEnding::Lf,
            Replacement { old: "a", new: "long\nvalue", replace_all: true },
        )
        .unwrap();
        assert_eq!(applied.text, "long\nvalue b\nlong\nvalue\n\nb long\nvalue\n");
        assert_eq!((applied.replacements, applied.lines), (3, vec![1, 2, 4]));
    }

    #[test]
    fn empty_and_identical_edits_are_rejected() {
        assert!(replace("text", "", "x").unwrap_err().contains("must not be empty"));
        assert!(replace("text", "text", "text").unwrap_err().contains("identical"));
    }

    #[test]
    fn lf_old_string_matches_a_crlf_file_and_preserves_crlf() {
        let applied = replace("one\r\ntwo\r\nthree\r\n", "one\ntwo\n", "uno\ndos\n").unwrap();
        assert_eq!(applied.text, "uno\r\ndos\r\nthree\r\n");
        assert_eq!(applied.strategy, Strategy::LineEndings);
    }

    #[test]
    fn exact_matches_in_crlf_files_still_insert_crlf() {
        let applied = replace("a\r\nb\r\n", "b", "b\nc").unwrap();
        assert_eq!(applied.text, "a\r\nb\r\nc\r\n");
        assert_eq!(applied.strategy, Strategy::Exact);
    }

    #[test]
    fn crlf_new_string_is_normalised_for_lf_files() {
        let applied = replace("a\nb\n", "b", "b\r\nc").unwrap();
        assert_eq!(applied.text, "a\nb\nc\n");
    }

    #[test]
    fn mixed_line_endings_are_left_untouched() {
        let applied = replace("a\r\nb\nc\n", "c", "c\nd").unwrap();
        assert_eq!(applied.text, "a\r\nb\nc\nd\n");
    }

    #[test]
    fn trailing_whitespace_differences_are_tolerated_when_unique() {
        let text = "fn a() {   \n    body();\t\n}\n";
        let applied =
            replace(text, "fn a() {\n    body();\n}", "fn a() {\n    other();\n}").unwrap();
        assert_eq!(applied.text, "fn a() {\n    other();\n}\n");
        assert_eq!(applied.strategy, Strategy::TrailingWhitespace);

        let reversed = replace("x = 1\ny = 2\n", "x = 1  \ny = 2", "x = 3\ny = 2").unwrap();
        assert_eq!(reversed.text, "x = 3\ny = 2\n");
        assert_eq!(reversed.strategy, Strategy::TrailingWhitespace);
    }

    #[test]
    fn a_trimmed_partial_line_never_matches_mid_line() {
        // "value  " must not be accepted as the "value" inside "value_two".
        let error = replace("let value_two = 1;\n", "value  ", "other").unwrap_err();
        assert!(error.contains("was not found"), "{error}");
    }

    #[test]
    fn ambiguous_fuzzy_candidates_are_rejected_with_their_lines() {
        let text = "call();  \nother();\ncall(); \n";
        let error = replace(text, "call();\n", "done();\n").unwrap_err();
        assert!(
            error.contains("matches 2 locations (matched ignoring trailing whitespace)"),
            "{error}"
        );
        assert!(error.contains("at lines 1, 3."), "{error}");
        assert!(!error.contains("replace_all"), "{error}");
    }

    #[test]
    fn fuzzy_matches_never_apply_to_multiple_locations_even_with_replace_all() {
        let error = apply_replacement(
            "a();  \na(); \n",
            LineEnding::Lf,
            Replacement { old: "a();\n", new: "b();\n", replace_all: true },
        )
        .unwrap_err();
        assert!(error.contains("matches 2 locations"), "{error}");
    }

    #[test]
    fn indentation_shift_is_tolerated_and_new_text_is_reindented() {
        let text = "impl A {\n    fn run(&self) {\n        work();\n    }\n}\n";
        let applied = replace(
            text,
            "fn run(&self) {\n    work();\n}",
            "fn run(&self) {\n    prepare();\n\n    work();\n}",
        )
        .unwrap();
        assert_eq!(
            applied.text,
            "impl A {\n    fn run(&self) {\n        prepare();\n\n        work();\n    }\n}\n"
        );
        assert_eq!(applied.strategy, Strategy::Indentation);
        assert_eq!(applied.lines, vec![2]);
    }

    #[test]
    fn over_indented_old_string_is_dedented_to_the_file() {
        let text = "\tif ready {\n\t\tgo();\n\t}\n";
        let applied = replace(
            text,
            "\t\t\tif ready {\n\t\t\t\tgo();\n\t\t\t}\n",
            "\t\t\tif ready {\n\t\t\t\tstop();\n\t\t\t}\nend\n",
        )
        .unwrap();
        assert_eq!(applied.text, "\tif ready {\n\t\tstop();\n\t}\nend\n");
        assert_eq!(applied.strategy, Strategy::Indentation);
    }

    #[test]
    fn inconsistent_indentation_is_not_a_match() {
        // Python: the relative indentation differs, so the structure is not the same code.
        let text = "if a:\n    x()\n    y()\n";
        let error = replace(text, "if a:\n    x()\ny()", "pass").unwrap_err();
        assert!(error.contains("was not found"), "{error}");
        assert!(error.contains("Closest match is lines 1-3"), "{error}");
    }

    #[test]
    fn ambiguous_indentation_candidates_are_rejected() {
        let text = "    a();\n    b();\nfn x() {\n        a();\n        b();\n}\n";
        let error = replace(text, "a();\nb();\n", "c();\n").unwrap_err();
        assert!(error.contains("matches 2 locations"), "{error}");
        assert!(error.contains("at lines 1, 4."), "{error}");
    }

    #[test]
    fn typographic_punctuation_is_tolerated_when_unique() {
        let text = "let label = “Save – don’t quit”;\n";
        let applied = replace(text, "\"Save - don't quit\"", "\"Save and quit\"").unwrap();
        assert_eq!(applied.text, "let label = \"Save and quit\";\n");
        assert_eq!(applied.strategy, Strategy::Punctuation);
    }

    #[test]
    fn failure_shows_the_closest_region_with_line_numbers() {
        let text = "fn main() {\n    let total = compute(1, 2);\n    println!(\"{total}\");\n}\n";
        let error =
            replace(text, "    let total = compute(1, 3);\n    println!(\"{total}\");", "x")
                .unwrap_err();
        assert!(error.contains("Closest match is lines 2-3"), "{error}");
        assert!(error.contains("     2\t    let total = compute(1, 2);"), "{error}");
        assert!(error.contains("First difference at line 2:"), "{error}");
        assert!(error.contains("file has: \"    let total = compute(1, 2);\""), "{error}");
        assert!(error.contains("copied exactly from the lines above"), "{error}");
    }

    #[test]
    fn failure_without_any_similar_text_says_so() {
        let error = replace("alpha\nbeta\n", "zzzzzz qqqqqq", "x").unwrap_err();
        assert!(error.contains("Nothing in the file resembles old_string"), "{error}");
    }

    #[test]
    fn replacements_preserve_all_untouched_bytes() {
        // Property: for any unique token, the edit changes only that token's bytes.
        let texts = [
            "a TOKEN b",
            "é🦀 TOKEN 界\r\n",
            "\tTOKEN",
            "line\r\nTOKEN\r\nline",
            "x\nTOKEN\n\n\n",
            "  TOKEN  \n",
        ];
        for text in texts {
            for new in ["", "N", "multi\nline", "🦀"] {
                let applied = replace(text, "TOKEN", new).unwrap();
                let position = text.find("TOKEN").unwrap();
                assert_eq!(&applied.text[..position], &text[..position]);
                let suffix = &text[position + "TOKEN".len()..];
                assert!(applied.text.ends_with(suffix), "{text:?} {new:?}");
                assert_eq!(
                    applied.text.len(),
                    text.len() - "TOKEN".len() + applied.text.len() - position - suffix.len()
                );
            }
        }
    }

    #[tokio::test]
    async fn ambiguous_edit_leaves_file_untouched() {
        let temp = tempdir().unwrap();
        let path = temp.path().join("test.txt");
        fs::write(&path, "same same").await.unwrap();
        let error =
            run(temp.path(), json!({"path":"test.txt","old_string":"same","new_string":"new"}))
                .await
                .unwrap_err();
        assert!(error.to_string().contains("test.txt: old_string matches 2 locations"), "{error}");
        assert_eq!(fs::read_to_string(&path).await.unwrap(), "same same");
    }

    #[tokio::test]
    async fn global_edit_is_explicit() {
        let temp = tempdir().unwrap();
        let path = temp.path().join("test.txt");
        fs::write(&path, "same same").await.unwrap();
        let output = run(
            temp.path(),
            json!({"path":"test.txt","old_string":"same","new_string":"new","replace_all":true}),
        )
        .await
        .unwrap();
        assert_eq!(fs::read_to_string(&path).await.unwrap(), "new new");
        assert_eq!(output.structured["replacements"], 2);
    }

    #[tokio::test]
    async fn reports_a_compact_diff_and_structured_result() {
        let temp = tempdir().unwrap();
        fs::create_dir(temp.path().join("src")).await.unwrap();
        fs::write(temp.path().join("src/lib.rs"), "one\ntwo\nthree\nfour\nfive\nsix\n")
            .await
            .unwrap();
        let output = run(
            temp.path(),
            json!({"path":"./src/lib.rs","old_string":"four","new_string":"4\n4.5"}),
        )
        .await
        .unwrap();
        assert_eq!(
            output.output,
            "Edited src/lib.rs: 1 replacement at line 4 (+2 -1)\n@@ -2,5 +2,6 @@\n two\n three\n-four\n+4\n+4.5\n five\n six"
        );
        assert_eq!(
            output.structured,
            json!({"path":"src/lib.rs","replacements":1,"strategy":"exact","added":2,"removed":1,"lines":[4]})
        );
    }

    #[tokio::test]
    async fn fuzzy_strategy_is_reported_to_the_model() {
        let temp = tempdir().unwrap();
        fs::write(temp.path().join("a.txt"), "keep\nvalue = 1   \n").await.unwrap();
        let output = run(
            temp.path(),
            json!({"path":"a.txt","old_string":"value = 1\n","new_string":"value = 2\n"}),
        )
        .await
        .unwrap();
        assert!(
            output.output.contains("Note: matched ignoring trailing whitespace"),
            "{}",
            output.output
        );
        assert_eq!(output.structured["strategy"], "trailing_whitespace");
        assert_eq!(
            fs::read_to_string(temp.path().join("a.txt")).await.unwrap(),
            "keep\nvalue = 2\n"
        );
    }

    #[tokio::test]
    async fn preserves_bom_crlf_and_missing_final_newline() {
        let temp = tempdir().unwrap();
        let path = temp.path().join("win.txt");
        fs::write(&path, b"\xEF\xBB\xBFfirst\r\nsecond\r\nlast").await.unwrap();
        run(
            temp.path(),
            json!({"path":"win.txt","old_string":"first\nsecond","new_string":"1\n2\n3"}),
        )
        .await
        .unwrap();
        assert_eq!(fs::read(&path).await.unwrap(), b"\xEF\xBB\xBF1\r\n2\r\n3\r\nlast");
    }

    #[tokio::test]
    async fn a_bom_never_blocks_matching_the_first_line() {
        let temp = tempdir().unwrap();
        let path = temp.path().join("bom.txt");
        fs::write(&path, "\u{feff}header\nbody\n").await.unwrap();
        run(
            temp.path(),
            json!({"path":"bom.txt","old_string":"header\nbody\n","new_string":"h\n"}),
        )
        .await
        .unwrap();
        assert_eq!(fs::read_to_string(&path).await.unwrap(), "\u{feff}h\n");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn preserves_permissions_and_writes_through_symlinks() {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempdir().unwrap();
        let target = temp.path().join("script.sh");
        fs::write(&target, "#!/bin/sh\necho old\n").await.unwrap();
        fs::set_permissions(&target, std::fs::Permissions::from_mode(0o750)).await.unwrap();
        fs::symlink("script.sh", temp.path().join("link.sh")).await.unwrap();

        let output =
            run(temp.path(), json!({"path":"link.sh","old_string":"old","new_string":"new"}))
                .await
                .unwrap();
        assert_eq!(output.structured["path"], "link.sh");
        assert_eq!(fs::read_to_string(&target).await.unwrap(), "#!/bin/sh\necho new\n");
        assert_eq!(fs::metadata(&target).await.unwrap().permissions().mode() & 0o777, 0o750);
        assert!(fs::symlink_metadata(temp.path().join("link.sh")).await.unwrap().is_symlink());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn refuses_symlinks_that_leave_the_workspace() {
        let temp = tempdir().unwrap();
        let outside = tempdir().unwrap();
        fs::write(outside.path().join("secret.txt"), "secret").await.unwrap();
        fs::symlink(outside.path().join("secret.txt"), temp.path().join("link.txt")).await.unwrap();
        let error =
            run(temp.path(), json!({"path":"link.txt","old_string":"secret","new_string":"x"}))
                .await
                .unwrap_err();
        assert!(matches!(error, ToolError::OutsideWorkspace(_)), "{error}");
        assert_eq!(fs::read_to_string(outside.path().join("secret.txt")).await.unwrap(), "secret");
    }

    #[tokio::test]
    async fn missing_files_suggest_similar_names() {
        let temp = tempdir().unwrap();
        fs::write(temp.path().join("config.toml"), "a = 1\n").await.unwrap();
        let error =
            run(temp.path(), json!({"path":"confg.toml","old_string":"a","new_string":"b"}))
                .await
                .unwrap_err();
        assert_eq!(
            error.to_string(),
            "I/O failed for confg.toml: file not found. Did you mean: config.toml?"
        );
    }

    #[tokio::test]
    async fn binary_invalid_utf8_and_directories_are_rejected_untouched() {
        let temp = tempdir().unwrap();
        fs::write(temp.path().join("bin.dat"), b"ab\0cd").await.unwrap();
        fs::write(temp.path().join("latin1.txt"), b"caf\xe9 ok").await.unwrap();
        fs::create_dir(temp.path().join("dir")).await.unwrap();

        let binary = run(temp.path(), json!({"path":"bin.dat","old_string":"ab","new_string":"x"}))
            .await
            .unwrap_err()
            .to_string();
        assert!(binary.contains("bin.dat is a binary file"), "{binary}");
        let invalid =
            run(temp.path(), json!({"path":"latin1.txt","old_string":"ok","new_string":"x"}))
                .await
                .unwrap_err()
                .to_string();
        assert!(invalid.contains("not valid UTF-8 (first invalid byte at offset 3)"), "{invalid}");
        let directory = run(temp.path(), json!({"path":"dir","old_string":"a","new_string":"x"}))
            .await
            .unwrap_err()
            .to_string();
        assert!(directory.contains("dir is a directory"), "{directory}");
        assert_eq!(fs::read(temp.path().join("bin.dat")).await.unwrap(), b"ab\0cd");
        assert_eq!(fs::read(temp.path().join("latin1.txt")).await.unwrap(), b"caf\xe9 ok");
    }

    #[tokio::test]
    async fn records_a_checkpoint_before_mutating() {
        let temp = tempdir().unwrap();
        let store = tempdir().unwrap();
        let path = temp.path().join("tracked.txt");
        fs::write(&path, "before\n").await.unwrap();
        let workspace = Workspace::new(temp.path()).unwrap();
        let id = harness_core::RunId::new();
        let checkpoint =
            crate::Checkpoint::create(store.path(), workspace.clone(), id).await.unwrap();
        let mut context = ToolContext::new(workspace.clone());
        context.checkpoint = Some(checkpoint.clone());
        EditFile
            .execute(
                json!({"path":"tracked.txt","old_string":"before","new_string":"after"}),
                &context,
            )
            .await
            .unwrap();
        assert_eq!(fs::read_to_string(&path).await.unwrap(), "after\n");
        crate::Checkpoint::restore(store.path(), &workspace, id, false).await.unwrap();
        assert_eq!(fs::read_to_string(&path).await.unwrap(), "before\n");
    }

    #[tokio::test]
    async fn concurrent_edits_to_one_file_all_land() {
        let temp = tempdir().unwrap();
        let path = temp.path().join("shared.txt");
        let lines = (0..40).map(|index| format!("slot_{index} = old\n")).collect::<String>();
        fs::write(&path, &lines).await.unwrap();
        let context = ToolContext::new(Workspace::new(temp.path()).unwrap());
        let mut tasks = tokio::task::JoinSet::new();
        for index in 0..40 {
            let context = context.clone();
            tasks.spawn(async move {
                EditFile
                    .execute(
                        json!({
                            "path": "shared.txt",
                            "old_string": format!("slot_{index} = old\n"),
                            "new_string": format!("slot_{index} = new\n"),
                        }),
                        &context,
                    )
                    .await
            });
        }
        while let Some(result) = tasks.join_next().await {
            result.unwrap().unwrap();
        }
        assert_eq!(fs::read_to_string(&path).await.unwrap(), lines.replace("old", "new"));
        let canonical = fs::canonicalize(&path).await.unwrap();
        assert!(!path_locks().contains_key(&canonical));
    }

    #[tokio::test]
    async fn an_external_write_during_the_edit_is_detected() {
        let temp = tempdir().unwrap();
        let path = temp.path().join("raced.txt");
        fs::write(&path, "original\n").await.unwrap();
        let context = ToolContext::new(Workspace::new(temp.path()).unwrap());
        let error =
            commit_change(&context, &path, "raced.txt", Some(b"stale snapshot\n"), b"mine\n")
                .await
                .unwrap_err();
        assert!(error.to_string().contains("raced.txt changed on disk"), "{error}");
        assert_eq!(fs::read_to_string(&path).await.unwrap(), "original\n");
    }

    #[tokio::test]
    async fn cancelled_edits_do_not_write() {
        let temp = tempdir().unwrap();
        let path = temp.path().join("a.txt");
        fs::write(&path, "old\n").await.unwrap();
        let context = ToolContext::new(Workspace::new(temp.path()).unwrap());
        context.cancellation.cancel();
        let error = EditFile
            .execute(json!({"path":"a.txt","old_string":"old","new_string":"new"}), &context)
            .await
            .unwrap_err();
        assert!(matches!(error, ToolError::Cancelled));
        assert_eq!(fs::read_to_string(&path).await.unwrap(), "old\n");
    }

    #[tokio::test]
    async fn huge_files_edit_quickly_and_echo_a_bounded_diff() {
        let temp = tempdir().unwrap();
        let path = temp.path().join("big.txt");
        let mut text = (0..200_000).map(|line| format!("line number {line}\n")).collect::<String>();
        text.push_str("needle\n");
        fs::write(&path, &text).await.unwrap();
        let replacement = (0..5000).map(|line| format!("inserted {line}\n")).collect::<String>();
        let output = run(
            temp.path(),
            json!({"path":"big.txt","old_string":"needle\n","new_string":replacement}),
        )
        .await
        .unwrap();
        assert!(output.output.len() <= MAX_DIFF_BYTES + 256, "{}", output.output.len());
        assert!(output.output.contains("elided] …"));
        assert_eq!(output.structured["added"], 5000);
        assert_eq!(output.structured["lines"][0], 200_001);
    }
}
