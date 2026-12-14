//! `apply_patch`: multi-file edits in the Codex `*** Begin Patch` format.
//!
//! The whole patch is parsed and matched against the workspace before anything is written, and
//! a failed write rolls back the files already changed, so a patch applies entirely or not at
//! all. Context matching follows Codex: hunks are located top to bottom, `@@` lines anchor a
//! hunk to an enclosing definition, and context that differs from the file only in whitespace
//! or typographic punctuation still matches (and is reported).

use std::{
    collections::HashSet,
    path::{Path, PathBuf},
};

use async_trait::async_trait;
use harness_core::ToolSpec;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::fs;

use crate::{
    Tool, ToolContext, ToolError, ToolOutput,
    diff::{DiffStats, diff_stats},
    edit_file::lock_path,
    fs::atomic_write,
    fuzzy::{describe_closest, normalize_punctuation},
    tool::arguments,
    truncate::{pluralize, truncate_middle},
};

const BEGIN_PATCH: &str = "*** Begin Patch";
const END_PATCH: &str = "*** End Patch";
const END_OF_FILE: &str = "*** End of File";
const MOVE_TO: &str = "*** Move to:";
const UTF8_BOM: &str = "\u{feff}";
/// Lines of the closest region shown when a hunk does not match.
const MAX_CLOSEST_LINES: usize = 12;
/// Most candidate locations listed when a hunk is ambiguous.
const MAX_LISTED_MATCHES: usize = 8;

/// Apply a multi-file patch as a single, prevalidated transaction.
pub struct ApplyPatch;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Args {
    patch: String,
}

#[derive(Debug)]
struct Operation {
    path: String,
    line: usize,
    kind: OperationKind,
}

#[derive(Debug)]
enum OperationKind {
    Add { lines: Vec<String> },
    Update { hunks: Vec<Hunk>, move_to: Option<String> },
    Delete,
}

#[derive(Debug)]
struct Hunk {
    /// Patch line where the hunk starts, for error messages.
    line: usize,
    /// `@@ text` locator lines, outermost first.
    anchors: Vec<String>,
    lines: Vec<HunkLine>,
    /// The hunk was followed by `*** End of File`.
    end_of_file: bool,
}

#[derive(Debug)]
enum HunkLine {
    Context(String),
    Remove(String),
    Add(String),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Action {
    Add,
    Update,
    Delete,
    Move,
}

impl Action {
    fn letter(self) -> char {
        match self {
            Self::Add => 'A',
            Self::Update => 'M',
            Self::Delete => 'D',
            Self::Move => 'R',
        }
    }
}

#[derive(Debug)]
struct Backup {
    contents: Vec<u8>,
    permissions: std::fs::Permissions,
}

#[derive(Debug)]
struct PreparedOperation {
    path: PathBuf,
    display_path: String,
    action: Action,
    backup: Option<Backup>,
    updated: Option<Vec<u8>>,
    /// Where a moved file is written, with its display path.
    destination: Option<(PathBuf, String)>,
    stats: Option<DiffStats>,
    notes: Vec<String>,
}

#[async_trait]
impl Tool for ApplyPatch {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "apply_patch".into(),
            description: "Apply a patch that adds, updates, deletes or renames files, atomically: every hunk is validated first and nothing is written unless the whole patch applies. Best for changes spanning several files or several places in one file. Format:\n\
*** Begin Patch\n\
*** Add File: path/new.txt\n\
+every line of the new file starts with +\n\
*** Update File: path/existing.rs\n\
*** Move to: path/renamed.rs   (optional)\n\
@@ fn enclosing_function(   (optional anchor: a line above the change, such as the enclosing fn or class)\n\
 unchanged context line (leading space)\n\
-line to remove\n\
+line to add\n\
*** Delete File: path/old.txt\n\
*** End Patch\n\
Give about 3 lines of context before and after each change, copied from the file; start each additional hunk with @@. Hunks for one file must be in top-to-bottom order. Paths are workspace-relative. On failure the error names the hunk and shows the closest text in the file.".into(),
            input_schema: json!({
                "type": "object",
                "additionalProperties": false,
                "required": ["patch"],
                "properties": {
                    "patch": {
                        "type": "string",
                        "minLength": 1,
                        "description": "Full patch text from `*** Begin Patch` to `*** End Patch`"
                    }
                }
            }),
        }
    }

    async fn execute(&self, value: Value, context: &ToolContext) -> Result<ToolOutput, ToolError> {
        let args: Args = arguments(value, "apply_patch")?;
        if context.cancellation.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        let operations = parse_patch(&args.patch)?;

        // Hold every target's edit lock, in a fixed order, from validation through commit.
        let mut targets = Vec::new();
        for operation in &operations {
            targets.push(context.workspace.resolve(&operation.path)?);
            if let OperationKind::Update { move_to: Some(destination), .. } = &operation.kind {
                targets.push(context.workspace.resolve(destination)?);
            }
        }
        targets.sort_unstable();
        targets.dedup();
        let mut locks = Vec::with_capacity(targets.len());
        for target in &targets {
            locks.push(lock_path(target).await);
        }

        let prepared = prepare(operations, context).await?;
        commit(&prepared, context).await?;
        drop(locks);
        Ok(summarize(&prepared, context.max_output_bytes))
    }
}

fn summarize(prepared: &[PreparedOperation], max_output_bytes: usize) -> ToolOutput {
    let count = |action: Action| prepared.iter().filter(|item| item.action == action).count();
    let (added, updated, deleted, moved) =
        (count(Action::Add), count(Action::Update), count(Action::Delete), count(Action::Move));
    let mut output = format!("Applied patch to {}:", pluralize(prepared.len(), "file"));
    let mut files = Vec::with_capacity(prepared.len());
    let mut total = DiffStats::default();
    for item in prepared {
        let stats = match item.stats {
            Some(stats) => {
                total.added += stats.added;
                total.removed += stats.removed;
                match item.action {
                    Action::Add => format!(" (+{})", stats.added),
                    Action::Delete => format!(" (-{})", stats.removed),
                    Action::Update | Action::Move => format!(" ({stats})"),
                }
            }
            None => String::new(),
        };
        let target = match &item.destination {
            Some((_, destination)) => format!("{} -> {destination}", item.display_path),
            None => item.display_path.clone(),
        };
        output.push_str(&format!("\n{} {target}{stats}", item.action.letter()));
        files.push(json!({
            "path": item.display_path,
            "action": match item.action {
                Action::Add => "add",
                Action::Update => "update",
                Action::Delete => "delete",
                Action::Move => "move",
            },
            "moved_to": item.destination.as_ref().map(|(_, destination)| destination),
            "added": item.stats.map(|stats| stats.added),
            "removed": item.stats.map(|stats| stats.removed),
        }));
    }
    for item in prepared {
        for note in &item.notes {
            output.push_str(&format!("\nNote: {}: {note}", item.display_path));
        }
    }
    ToolOutput::text(truncate_middle(&output, max_output_bytes).text).with_structured(json!({
        "operations": prepared.len(),
        "added": added,
        "updated": updated,
        "deleted": deleted,
        "moved": moved,
        "lines_added": total.added,
        "lines_removed": total.removed,
        "files": files,
    }))
}

/// Strip wrappers models add around a patch: surrounding blank lines, a shell heredoc
/// (`<<'EOF'` … `EOF`) or a Markdown code fence.
fn unwrap_envelope<'a>(lines: &[&'a str]) -> Vec<&'a str> {
    let mut lines = lines;
    while let [first, rest @ ..] = lines {
        if !first.trim().is_empty() {
            break;
        }
        lines = rest;
    }
    while let [rest @ .., last] = lines {
        if !last.trim().is_empty() {
            break;
        }
        lines = rest;
    }
    if let [first, inner @ .., last] = lines {
        let first = first.trim();
        let last = last.trim();
        let heredoc = first.strip_prefix("<<").is_some_and(|tag| {
            let tag = tag.trim_matches(['\'', '"', '-', ' ']);
            !tag.is_empty() && tag == last
        });
        let fenced = first.starts_with("```") && last == "```";
        if heredoc || fenced {
            return inner.to_vec();
        }
    }
    lines.to_vec()
}

/// Every workspace path a patch touches, in patch order: the target of each
/// `*** Add File:`, `*** Update File:`, and `*** Delete File:` operation, and
/// each `*** Move to:` destination right after its source.
///
/// Paths are returned exactly as written in the patch (trimmed). `None` when
/// the text does not parse as a patch: such a patch is rejected by the tool,
/// and callers such as permission checks must not treat it as touching
/// nothing.
#[must_use]
pub fn patch_paths(patch: &str) -> Option<Vec<String>> {
    let operations = parse_patch(patch).ok()?;
    let mut paths = Vec::with_capacity(operations.len());
    for operation in operations {
        let destination = match operation.kind {
            OperationKind::Update { move_to, .. } => move_to,
            OperationKind::Add { .. } | OperationKind::Delete => None,
        };
        paths.push(operation.path);
        paths.extend(destination);
    }
    Some(paths)
}

fn parse_patch(patch: &str) -> Result<Vec<Operation>, ToolError> {
    let all_lines: Vec<&str> = patch.lines().collect();
    let lines = unwrap_envelope(&all_lines);
    if lines.first().map(|line| line.trim()) != Some(BEGIN_PATCH) {
        return Err(parse_error(1, "patch must start with *** Begin Patch"));
    }
    // Keep reported line numbers relative to the text the model sent.
    let offset = all_lines.iter().position(|line| line.trim() == BEGIN_PATCH).unwrap_or(0);

    let patch_len = lines.len();
    let mut parser = Parser { lines, index: 1, offset };
    let mut operations = Vec::new();
    while parser.index < parser.lines.len() {
        let line = parser.lines[parser.index];
        let line_number = parser.line_number();
        match line.trim_end() {
            END_PATCH => {
                parser.index += 1;
                if let Some(extra) =
                    parser.lines[parser.index..].iter().position(|line| !line.trim().is_empty())
                {
                    parser.index += extra;
                    return Err(parse_error(
                        parser.line_number(),
                        "unexpected content after *** End Patch",
                    ));
                }
                if operations.is_empty() {
                    return Err(parse_error(line_number, "patch contains no file operations"));
                }
                return Ok(operations);
            }
            BEGIN_PATCH => return Err(parse_error(line_number, "duplicate *** Begin Patch")),
            _ if line.starts_with("*** Add File:") => operations.push(parser.parse_add()?),
            _ if line.starts_with("*** Update File:") => operations.push(parser.parse_update()?),
            _ if line.starts_with("*** Delete File:") => operations.push(parser.parse_delete()?),
            _ if line.starts_with(MOVE_TO) => {
                return Err(parse_error(
                    line_number,
                    "*** Move to: must directly follow an *** Update File: line",
                ));
            }
            _ if line.starts_with("*** ") => {
                return Err(parse_error(line_number, format!("unknown patch directive: {line}")));
            }
            _ => {
                return Err(parse_error(
                    line_number,
                    format!(
                        "expected *** Add File:, *** Update File:, *** Delete File: or *** End Patch, found {line:?}"
                    ),
                ));
            }
        }
    }
    Err(parse_error(patch_len.max(1) + offset, "patch is missing *** End Patch"))
}

struct Parser<'a> {
    lines: Vec<&'a str>,
    index: usize,
    /// Lines of wrapper text before `*** Begin Patch`.
    offset: usize,
}

impl Parser<'_> {
    /// One-based number of the current line in the patch text as sent.
    fn line_number(&self) -> usize {
        self.index + 1 + self.offset
    }

    fn parse_add(&mut self) -> Result<Operation, ToolError> {
        let line_number = self.line_number();
        let path = operation_path(self.lines[self.index], "Add File", line_number)?;
        self.index += 1;
        let mut lines = Vec::new();
        while self.index < self.lines.len() && !self.at_operation_boundary() {
            let line = self.lines[self.index];
            if line == END_OF_FILE {
                self.index += 1;
                self.require_operation_boundary()?;
                break;
            }
            let Some(content) = line.strip_prefix('+') else {
                return Err(parse_error(
                    self.line_number(),
                    format!("added file lines must start with '+', found {line:?}"),
                ));
            };
            lines.push(content.to_owned());
            self.index += 1;
        }
        Ok(Operation { path, line: line_number, kind: OperationKind::Add { lines } })
    }

    fn parse_update(&mut self) -> Result<Operation, ToolError> {
        let line_number = self.line_number();
        let path = operation_path(self.lines[self.index], "Update File", line_number)?;
        self.index += 1;
        let mut move_to = None;
        if let Some(line) = self.lines.get(self.index).filter(|line| line.starts_with(MOVE_TO)) {
            let destination = line[MOVE_TO.len()..].trim();
            if destination.is_empty() {
                return Err(parse_error(self.line_number(), "file path must not be empty"));
            }
            move_to = Some(destination.to_owned());
            self.index += 1;
        }
        let mut hunks = Vec::new();
        while self.index < self.lines.len() && !self.at_operation_boundary() {
            hunks.push(self.parse_hunk()?);
        }
        if hunks.is_empty() && move_to.is_none() {
            return Err(parse_error(line_number, "update operation contains no hunks"));
        }
        Ok(Operation { path, line: line_number, kind: OperationKind::Update { hunks, move_to } })
    }

    fn parse_hunk(&mut self) -> Result<Hunk, ToolError> {
        let line_number = self.line_number();
        let mut anchors = Vec::new();
        while let Some(header) = self.lines.get(self.index).filter(|line| is_hunk_header(line)) {
            if let Some(anchor) = hunk_anchor(header) {
                anchors.push(anchor.to_owned());
            }
            self.index += 1;
        }

        let mut lines = Vec::new();
        let mut changes = 0;
        let mut end_of_file = false;
        while self.index < self.lines.len() && !self.at_operation_boundary() {
            let line = self.lines[self.index];
            if line == END_OF_FILE {
                end_of_file = true;
                self.index += 1;
                break;
            }
            if is_hunk_header(line) {
                break;
            }
            let parsed = if let Some(content) = line.strip_prefix(' ') {
                HunkLine::Context(content.to_owned())
            } else if let Some(content) = line.strip_prefix('-') {
                changes += 1;
                HunkLine::Remove(content.to_owned())
            } else if let Some(content) = line.strip_prefix('+') {
                changes += 1;
                HunkLine::Add(content.to_owned())
            } else if line.is_empty() {
                // An empty line is a blank context line whose leading space was dropped.
                HunkLine::Context(String::new())
            } else {
                return Err(parse_error(
                    self.line_number(),
                    format!(
                        "update hunk lines must start with ' ' (context), '-' (remove) or '+' (add), found {line:?}"
                    ),
                ));
            };
            lines.push(parsed);
            self.index += 1;
        }
        if changes == 0 {
            return Err(parse_error(
                line_number,
                "update hunk must add or remove at least one line",
            ));
        }
        Ok(Hunk { line: line_number, anchors, lines, end_of_file })
    }

    fn parse_delete(&mut self) -> Result<Operation, ToolError> {
        let line_number = self.line_number();
        let path = operation_path(self.lines[self.index], "Delete File", line_number)?;
        self.index += 1;
        if self.index < self.lines.len() && self.lines[self.index] == END_OF_FILE {
            self.index += 1;
        }
        self.require_operation_boundary()?;
        Ok(Operation { path, line: line_number, kind: OperationKind::Delete })
    }

    fn at_operation_boundary(&self) -> bool {
        self.lines[self.index].starts_with("*** ") && self.lines[self.index] != END_OF_FILE
    }

    fn require_operation_boundary(&self) -> Result<(), ToolError> {
        if self.index < self.lines.len() && !self.at_operation_boundary() {
            return Err(parse_error(
                self.line_number(),
                "expected another file operation or *** End Patch",
            ));
        }
        Ok(())
    }
}

fn operation_path(line: &str, operation: &str, line_number: usize) -> Result<String, ToolError> {
    let prefix = format!("*** {operation}:");
    let path = line.strip_prefix(&prefix).map(str::trim).ok_or_else(|| {
        parse_error(line_number, format!("expected '*** {operation}: <workspace-relative path>'"))
    })?;
    if path.is_empty() {
        return Err(parse_error(line_number, "file path must not be empty"));
    }
    Ok(path.to_owned())
}

fn is_hunk_header(line: &str) -> bool {
    line == "@@" || line.starts_with("@@ ")
}

/// The locator text of a hunk header, if it has one. Unified-diff headers such as
/// `@@ -3,7 +3,8 @@ fn main() {` are accepted: the line numbers are ignored.
fn hunk_anchor(header: &str) -> Option<&str> {
    let mut rest = header.strip_prefix("@@")?.trim();
    if let Some((ranges, tail)) = rest.split_once("@@") {
        let is_ranges = ranges.starts_with('-')
            && ranges.chars().all(|c| c.is_ascii_digit() || matches!(c, '-' | '+' | ',' | ' '));
        if is_ranges {
            rest = tail.trim();
        }
    }
    (!rest.is_empty()).then_some(rest)
}

fn parse_error(line: usize, message: impl std::fmt::Display) -> ToolError {
    ToolError::Edit(format!("invalid patch at line {line}: {message}"))
}

async fn prepare(
    operations: Vec<Operation>,
    context: &ToolContext,
) -> Result<Vec<PreparedOperation>, ToolError> {
    let mut paths = HashSet::new();
    let mut prepared = Vec::with_capacity(operations.len());
    for operation in operations {
        if context.cancellation.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        let path = context.workspace.resolve(&operation.path)?;
        let duplicate = |path: &Path| {
            ToolError::Edit(format!(
                "invalid patch at line {}: multiple operations target {}; combine them into one operation",
                operation.line,
                context.workspace.display_path(path)
            ))
        };
        if !paths.insert(path.clone()) {
            return Err(duplicate(&path));
        }
        let display_path = context.workspace.display_path(&path);
        let item = match operation.kind {
            OperationKind::Add { lines } => {
                ensure_missing(&path, &display_path, "add").await?;
                validate_new_file_parent(&path, context.workspace.root(), &display_path).await?;
                let mut contents = lines.join("\n");
                if !lines.is_empty() {
                    contents.push('\n');
                }
                PreparedOperation {
                    path,
                    display_path,
                    action: Action::Add,
                    backup: None,
                    stats: Some(DiffStats { added: lines.len(), removed: 0 }),
                    updated: Some(contents.into_bytes()),
                    destination: None,
                    notes: Vec::new(),
                }
            }
            OperationKind::Update { hunks, move_to } => {
                let backup = read_backup(&path, &display_path, "update").await?;
                let (updated, stats, notes) = if hunks.is_empty() {
                    (backup.contents.clone(), None, Vec::new())
                } else {
                    let original = std::str::from_utf8(&backup.contents).map_err(|_| {
                        ToolError::Edit(format!(
                            "cannot update {display_path}: target is not valid UTF-8"
                        ))
                    })?;
                    let (bom, body) = match original.strip_prefix(UTF8_BOM) {
                        Some(body) => (UTF8_BOM, body),
                        None => ("", original),
                    };
                    let (text, notes) = apply_hunks(body, &hunks, &display_path)?;
                    let stats = diff_stats(body, &text);
                    (format!("{bom}{text}").into_bytes(), Some(stats), notes)
                };
                let destination = match move_to {
                    Some(destination) => {
                        let target = context.workspace.resolve(&destination)?;
                        (target != path).then_some(target)
                    }
                    None => None,
                };
                let destination = match destination {
                    Some(target) => {
                        if !paths.insert(target.clone()) {
                            return Err(duplicate(&target));
                        }
                        let display_target = context.workspace.display_path(&target);
                        ensure_missing(&target, &display_target, "move to").await?;
                        validate_new_file_parent(
                            &target,
                            context.workspace.root(),
                            &display_target,
                        )
                        .await?;
                        Some((target, display_target))
                    }
                    None => None,
                };
                PreparedOperation {
                    path,
                    display_path,
                    action: if destination.is_some() { Action::Move } else { Action::Update },
                    backup: Some(backup),
                    updated: Some(updated),
                    destination,
                    stats,
                    notes,
                }
            }
            OperationKind::Delete => {
                let backup = read_backup(&path, &display_path, "delete").await?;
                let stats = std::str::from_utf8(&backup.contents)
                    .ok()
                    .filter(|text| !text.contains('\0'))
                    .map(|text| DiffStats { added: 0, removed: text.lines().count() });
                PreparedOperation {
                    path,
                    display_path,
                    action: Action::Delete,
                    backup: Some(backup),
                    updated: None,
                    destination: None,
                    stats,
                    notes: Vec::new(),
                }
            }
        };
        prepared.push(item);
    }
    Ok(prepared)
}

async fn ensure_missing(path: &Path, display_path: &str, action: &str) -> Result<(), ToolError> {
    match fs::symlink_metadata(path).await {
        Ok(_) => Err(ToolError::Edit(format!(
            "cannot {action} {display_path}: file already exists; use *** Update File: to change it"
        ))),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(ToolError::io(path, error)),
    }
}

async fn validate_new_file_parent(
    path: &Path,
    root: &Path,
    display_path: &str,
) -> Result<(), ToolError> {
    let mut ancestor = path.parent();
    while let Some(candidate) = ancestor {
        match fs::metadata(candidate).await {
            Ok(metadata) if metadata.is_dir() => return Ok(()),
            Ok(_) => {
                return Err(ToolError::Edit(format!(
                    "cannot add {display_path}: parent is not a directory"
                )));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                if candidate == root {
                    return Err(ToolError::io(candidate, error));
                }
                ancestor = candidate.parent();
            }
            Err(error) => return Err(ToolError::io(candidate, error)),
        }
    }
    Err(ToolError::Edit(format!("cannot add {display_path}: target has no parent directory")))
}

async fn read_backup(path: &Path, display_path: &str, action: &str) -> Result<Backup, ToolError> {
    let metadata = fs::symlink_metadata(path).await.map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            ToolError::Edit(format!("cannot {action} {display_path}: file does not exist"))
        } else {
            ToolError::io(path, error)
        }
    })?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err(ToolError::Edit(format!(
            "cannot {action} {display_path}: target is not a regular file"
        )));
    }
    let contents = fs::read(path).await.map_err(|error| ToolError::io(path, error))?;
    Ok(Backup { contents, permissions: metadata.permissions() })
}

#[derive(Clone, Debug)]
struct SourceLine {
    text: String,
    ending: String,
}

fn split_source_lines(contents: &str) -> Vec<SourceLine> {
    let mut lines = Vec::new();
    let mut start = 0;
    for (index, byte) in contents.bytes().enumerate() {
        if byte != b'\n' {
            continue;
        }
        let without_lf = &contents[start..index];
        let (text, ending) =
            without_lf.strip_suffix('\r').map_or((without_lf, "\n"), |text| (text, "\r\n"));
        lines.push(SourceLine { text: text.to_owned(), ending: ending.to_owned() });
        start = index + 1;
    }
    if start < contents.len() {
        lines.push(SourceLine { text: contents[start..].to_owned(), ending: String::new() });
    }
    lines
}

fn join_source_lines(lines: &[SourceLine]) -> String {
    let capacity = lines.iter().map(|line| line.text.len() + line.ending.len()).sum();
    let mut contents = String::with_capacity(capacity);
    for line in lines {
        contents.push_str(&line.text);
        contents.push_str(&line.ending);
    }
    contents
}

/// How loosely a patch line was compared with a file line.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Tolerance {
    Exact,
    TrailingWhitespace,
    Whitespace,
    Punctuation,
}

impl Tolerance {
    /// Strictest first: a hunk is placed at the strictest level that matches anywhere.
    const LADDER: [Self; 4] =
        [Self::Exact, Self::TrailingWhitespace, Self::Whitespace, Self::Punctuation];

    fn matches(self, file_line: &str, patch_line: &str) -> bool {
        match self {
            Self::Exact => file_line == patch_line,
            Self::TrailingWhitespace => file_line.trim_end() == patch_line.trim_end(),
            Self::Whitespace => file_line.trim() == patch_line.trim(),
            Self::Punctuation => {
                normalize_punctuation(file_line.trim()) == normalize_punctuation(patch_line.trim())
            }
        }
    }

    fn note(self) -> Option<&'static str> {
        match self {
            Self::Exact => None,
            Self::TrailingWhitespace => Some("matched ignoring trailing whitespace"),
            Self::Whitespace => Some(
                "matched ignoring indentation differences; added lines were inserted as written, so check their indentation",
            ),
            Self::Punctuation => {
                Some("matched after normalising typographic quotes/dashes and whitespace")
            }
        }
    }
}

fn matches_at(lines: &[&str], pattern: &[&str], start: usize, tolerance: Tolerance) -> bool {
    lines.get(start..start + pattern.len()).is_some_and(|window| {
        window.iter().zip(pattern).all(|(line, expected)| tolerance.matches(line, expected))
    })
}

/// Every position at or after `from` where `pattern` matches, at the strictest tolerance that
/// matches at all.
fn find_sequence(lines: &[&str], pattern: &[&str], from: usize) -> Option<(Tolerance, Vec<usize>)> {
    if pattern.is_empty() || pattern.len() > lines.len() {
        return None;
    }
    Tolerance::LADDER.into_iter().find_map(|tolerance| {
        let starts: Vec<usize> = (from..=lines.len() - pattern.len())
            .filter(|start| matches_at(lines, pattern, *start, tolerance))
            .collect();
        (!starts.is_empty()).then_some((tolerance, starts))
    })
}

/// Locate an `@@` anchor at or after `from`: the first matching line and how many lines match.
/// Anchors may also be a fragment of the line (`@@ fn main` for `fn main() {`).
fn find_anchor(lines: &[&str], anchor: &str, from: usize) -> Option<(usize, usize)> {
    if let Some((_, starts)) = find_sequence(lines, &[anchor], from) {
        return Some((starts[0], starts.len()));
    }
    let fragment = anchor.trim();
    let starts: Vec<usize> =
        (from..lines.len()).filter(|index| lines[*index].contains(fragment)).collect();
    starts.first().map(|first| (*first, starts.len()))
}

fn listed(starts: &[usize]) -> String {
    let mut lines: Vec<String> =
        starts.iter().take(MAX_LISTED_MATCHES).map(|start| (start + 1).to_string()).collect();
    if starts.len() > MAX_LISTED_MATCHES {
        lines.push("…".to_owned());
    }
    lines.join(", ")
}

/// Apply `hunks` to `original`, returning the new text and notes about tolerant matches.
fn apply_hunks(
    original: &str,
    hunks: &[Hunk],
    display_path: &str,
) -> Result<(String, Vec<String>), ToolError> {
    let mut current = split_source_lines(original);
    let default_ending = current
        .iter()
        .find_map(|line| (!line.ending.is_empty()).then_some(line.ending.clone()))
        .unwrap_or_else(|| "\n".to_owned());
    let total = hunks.len();
    let mut notes = Vec::new();
    // Hunks apply top to bottom: each is searched for after the end of the previous one.
    let mut cursor = 0;

    for (index, hunk) in hunks.iter().enumerate() {
        let number = index + 1;
        let fail = |message: String| {
            ToolError::Edit(format!(
                "{display_path}: hunk {number} of {total} (patch line {}) {message}\nNo files were changed.",
                hunk.line
            ))
        };
        let texts: Vec<&str> = current.iter().map(|line| line.text.as_str()).collect();

        let mut anchor_at = None;
        let mut anchors_unique = true;
        let mut anchor_from = cursor;
        for anchor in &hunk.anchors {
            let Some((found, candidates)) = find_anchor(&texts, anchor, anchor_from) else {
                let mut message = format!(
                    "could not find its anchor `@@ {anchor}` at or after file line {}.",
                    anchor_from + 1
                );
                if let Some((before, _)) = find_anchor(&texts, anchor, 0) {
                    message.push_str(&format!(
                        " It appears at line {}, above the previous hunk; hunks must be in top-to-bottom order.",
                        before + 1
                    ));
                } else if let Some(closest) = describe_closest(&texts, &[anchor.as_str()], 3) {
                    message.push('\n');
                    message.push_str(&closest);
                }
                return Err(fail(message));
            };
            anchor_at = Some(found);
            anchors_unique &= candidates == 1;
            anchor_from = found + 1;
        }

        let old_lines: Vec<&str> = hunk
            .lines
            .iter()
            .filter_map(|line| match line {
                HunkLine::Context(text) | HunkLine::Remove(text) => Some(text.as_str()),
                HunkLine::Add(_) => None,
            })
            .collect();
        let (start, tolerance) = if old_lines.is_empty() {
            // Pure insertion: directly below the anchor, or at the end of the file.
            (anchor_at.map_or(texts.len(), |anchor| anchor + 1), Tolerance::Exact)
        } else {
            // The anchor line itself may be repeated as the hunk's first context line.
            let from = anchor_at.unwrap_or(cursor);
            let pinned_to_end = hunk
                .end_of_file
                .then(|| texts.len().checked_sub(old_lines.len()))
                .flatten()
                .filter(|start| *start >= from)
                .and_then(|start| {
                    Tolerance::LADDER
                        .into_iter()
                        .find(|tolerance| matches_at(&texts, &old_lines, start, *tolerance))
                        .map(|tolerance| (start, tolerance))
                });
            match (pinned_to_end, find_sequence(&texts, &old_lines, from)) {
                (Some(found), _) => found,
                (None, Some((tolerance, starts))) => {
                    let anchored = anchor_at.is_some() && anchors_unique;
                    if starts.len() > 1 && !anchored {
                        return Err(fail(format!(
                            "matches {} places in the file (lines {}). Add more context lines, or an `@@ <line of the enclosing function or class>` anchor above the hunk, so it identifies one place.",
                            starts.len(),
                            listed(&starts)
                        )));
                    }
                    (starts[0], tolerance)
                }
                (None, None) => {
                    let message = match find_sequence(&texts, &old_lines, 0) {
                        Some((_, starts)) => format!(
                            "matches the file at line {}, which overlaps or precedes an earlier hunk or lies above its @@ anchor. Hunks for one file must be listed in top-to-bottom order.",
                            starts[0] + 1
                        ),
                        None => {
                            let mut message = String::from(
                                "did not match the file: its context and '-' lines must appear in the file exactly as written.",
                            );
                            match describe_closest(&texts, &old_lines, MAX_CLOSEST_LINES) {
                                Some(closest) => {
                                    message.push('\n');
                                    message.push_str(&closest);
                                }
                                None => message.push_str(
                                    " Nothing in the file resembles them; read the file again before retrying.",
                                ),
                            }
                            message
                        }
                    };
                    return Err(fail(message));
                }
            }
        };
        if let Some(note) = tolerance.note() {
            notes.push(format!("hunk {number} {note}"));
        }
        let end = start + old_lines.len();

        let old_len = current.len();
        let final_old_ending =
            (end == old_len).then(|| current.last().map(|line| line.ending.clone())).flatten();
        let mut source_index = start;
        let mut replacement = Vec::new();
        for line in &hunk.lines {
            match line {
                HunkLine::Context(_) => {
                    // Keep the file's own text, which may differ in whitespace from the patch.
                    replacement.push(current[source_index].clone());
                    source_index += 1;
                }
                HunkLine::Remove(_) => source_index += 1,
                HunkLine::Add(text) => {
                    replacement
                        .push(SourceLine { text: text.clone(), ending: default_ending.clone() });
                }
            }
        }
        let replacement_len = replacement.len();
        let ends_with_addition = matches!(hunk.lines.last(), Some(HunkLine::Add(_)));
        current.splice(start..end, replacement);

        if let Some(last_nonfinal) = current.len().checked_sub(1) {
            for line in &mut current[..last_nonfinal] {
                if line.ending.is_empty() {
                    line.ending = default_ending.clone();
                }
            }
        }
        if end == old_len
            && ends_with_addition
            && let (Some(ending), Some(last)) = (final_old_ending, current.last_mut())
        {
            last.ending = ending;
        }
        cursor = start + replacement_len;
    }
    Ok((join_source_lines(&current), notes))
}

async fn commit(operations: &[PreparedOperation], context: &ToolContext) -> Result<(), ToolError> {
    commit_inner(operations, context, usize::MAX).await
}

async fn commit_inner(
    operations: &[PreparedOperation],
    context: &ToolContext,
    fail_at: usize,
) -> Result<(), ToolError> {
    if context.cancellation.is_cancelled() {
        return Err(ToolError::Cancelled);
    }
    // Record every file's prior state before the first write so the run can be undone.
    let mut pending = Vec::new();
    if let Some(checkpoint) = &context.checkpoint {
        for operation in operations {
            pending.push(checkpoint.before_change(&context.workspace, &operation.path).await?);
            if let Some((destination, _)) = &operation.destination {
                pending.push(checkpoint.before_change(&context.workspace, destination).await?);
            }
        }
    }
    for (index, operation) in operations.iter().enumerate() {
        let result = if index == fail_at {
            Err(ToolError::Edit("injected write failure".into()))
        } else if context.cancellation.is_cancelled() {
            Err(ToolError::Cancelled)
        } else {
            write_operation(operation).await
        };
        if let Err(error) = result {
            let rollback_errors = rollback(&operations[..index]).await;
            if rollback_errors.is_empty() {
                return Err(error);
            }
            return Err(ToolError::Edit(format!(
                "{error}; rollback also failed: {}",
                rollback_errors.join("; ")
            )));
        }
    }
    for change in pending {
        change.commit().await?;
    }
    Ok(())
}

fn missing_state(what: &str) -> ToolError {
    ToolError::Edit(format!("internal error: prepared operation has no {what}"))
}

async fn write_operation(operation: &PreparedOperation) -> Result<(), ToolError> {
    match operation.action {
        Action::Add | Action::Update => {
            let contents = operation.updated.as_deref().ok_or_else(|| missing_state("contents"))?;
            atomic_write(&operation.path, contents).await
        }
        Action::Delete => fs::remove_file(&operation.path)
            .await
            .map_err(|error| ToolError::io(&operation.path, error)),
        Action::Move => {
            let contents = operation.updated.as_deref().ok_or_else(|| missing_state("contents"))?;
            let (destination, _) =
                operation.destination.as_ref().ok_or_else(|| missing_state("destination"))?;
            let backup = operation.backup.as_ref().ok_or_else(|| missing_state("backup"))?;
            atomic_write(destination, contents).await?;
            let finished = async {
                fs::set_permissions(destination, backup.permissions.clone())
                    .await
                    .map_err(|error| ToolError::io(destination, error))?;
                fs::remove_file(&operation.path)
                    .await
                    .map_err(|error| ToolError::io(&operation.path, error))
            }
            .await;
            if finished.is_err() {
                // Leave no half-moved copy behind; the source is still intact.
                let _ = fs::remove_file(destination).await;
            }
            finished
        }
    }
}

async fn remove_if_present(path: &Path) -> Result<(), ToolError> {
    match fs::remove_file(path).await {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(ToolError::io(path, error)),
    }
}

async fn restore(operation: &PreparedOperation) -> Result<(), ToolError> {
    let backup = operation.backup.as_ref().ok_or_else(|| missing_state("backup"))?;
    atomic_write(&operation.path, &backup.contents).await?;
    fs::set_permissions(&operation.path, backup.permissions.clone())
        .await
        .map_err(|error| ToolError::io(&operation.path, error))
}

async fn rollback(operations: &[PreparedOperation]) -> Vec<String> {
    let mut errors = Vec::new();
    for operation in operations.iter().rev() {
        let result = match operation.action {
            Action::Add => remove_if_present(&operation.path).await,
            Action::Update | Action::Delete => restore(operation).await,
            Action::Move => {
                let removed = match &operation.destination {
                    Some((destination, _)) => remove_if_present(destination).await,
                    None => Ok(()),
                };
                restore(operation).await.and(removed)
            }
        };
        if let Err(error) = result {
            errors.push(format!("{} ({})", operation.display_path, error));
        }
    }
    errors
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use tempfile::tempdir;

    use super::*;
    use crate::Workspace;

    #[test]
    fn patch_paths_lists_every_touched_path_including_move_destinations() {
        let patch = "*** Begin Patch\n\
*** Add File: new.txt\n\
+hello\n\
*** Update File: src/lib.rs\n\
*** Move to: src/renamed.rs\n\
@@\n\
-old\n\
+new\n\
*** Delete File:  old.txt \n\
*** End Patch";
        assert_eq!(
            patch_paths(patch),
            Some(vec![
                "new.txt".to_owned(),
                "src/lib.rs".to_owned(),
                "src/renamed.rs".to_owned(),
                "old.txt".to_owned(),
            ])
        );
        let fenced = format!("```\n{patch}\n```");
        assert_eq!(patch_paths(&fenced).map(|paths| paths.len()), Some(4));
    }

    #[test]
    fn patch_paths_rejects_text_that_is_not_a_patch() {
        assert_eq!(patch_paths(""), None);
        assert_eq!(patch_paths("*** Add File: a.txt\n+x"), None);
        assert_eq!(patch_paths("*** Begin Patch\n*** Add File: a.txt\n+x"), None);
        assert_eq!(patch_paths("*** Begin Patch\n*** End Patch"), None);
        assert_eq!(patch_paths("*** Begin Patch\n*** Frobnicate: a.txt\n*** End Patch"), None);
    }

    fn context(temp: &tempfile::TempDir) -> ToolContext {
        ToolContext::new(Workspace::new(temp.path()).unwrap())
    }

    async fn execute(patch: &str, context: &ToolContext) -> Result<ToolOutput, ToolError> {
        ApplyPatch.execute(json!({"patch": patch}), context).await
    }

    #[tokio::test]
    async fn applies_add_update_and_delete_operations() {
        let temp = tempdir().unwrap();
        fs::write(temp.path().join("update.txt"), "fn main() {\n    old();\n}\n").await.unwrap();
        fs::write(temp.path().join("delete.txt"), b"binary\0data").await.unwrap();
        let context = context(&temp);
        let output = execute(
            "*** Begin Patch\n\
*** Add File: nested/new.txt\n\
+first\n\
+second\n\
*** Update File: update.txt\n\
@@ fn main() {\n\
-    old();\n\
+    new();\n\
\x20}\n\
*** Delete File: delete.txt\n\
*** End Patch\n",
            &context,
        )
        .await
        .unwrap();

        assert_eq!(
            fs::read_to_string(temp.path().join("nested/new.txt")).await.unwrap(),
            "first\nsecond\n"
        );
        assert_eq!(
            fs::read_to_string(temp.path().join("update.txt")).await.unwrap(),
            "fn main() {\n    new();\n}\n"
        );
        assert!(!temp.path().join("delete.txt").exists());
        assert_eq!(output.structured["operations"], 3);
        assert_eq!(output.structured["added"], 1);
        assert_eq!(output.structured["updated"], 1);
        assert_eq!(output.structured["deleted"], 1);
    }

    #[tokio::test]
    async fn supports_empty_files_and_explicit_end_of_file_markers() {
        let temp = tempdir().unwrap();
        fs::write(temp.path().join("populate.txt"), "").await.unwrap();
        let context = context(&temp);
        execute(
            "*** Begin Patch\n\
*** Add File: empty.txt\n\
*** End of File\n\
*** Update File: populate.txt\n\
@@\n\
+text\n\
*** End of File\n\
*** End Patch\n",
            &context,
        )
        .await
        .unwrap();
        assert_eq!(fs::read(temp.path().join("empty.txt")).await.unwrap(), b"");
        assert_eq!(fs::read(temp.path().join("populate.txt")).await.unwrap(), b"text\n");
    }

    #[tokio::test]
    async fn applies_disjoint_hunks_in_order() {
        let temp = tempdir().unwrap();
        let path = temp.path().join("hunks.txt");
        fs::write(&path, "one\ntwo\nthree\nfour\n").await.unwrap();
        let context = context(&temp);
        execute(
            "*** Begin Patch\n\
*** Update File: hunks.txt\n\
@@\n\
-one\n\
+ONE\n\
\x20two\n\
@@\n\
\x20three\n\
-four\n\
+FOUR\n\
*** End Patch\n",
            &context,
        )
        .await
        .unwrap();
        assert_eq!(fs::read_to_string(path).await.unwrap(), "ONE\ntwo\nthree\nFOUR\n");
    }

    #[tokio::test]
    async fn prevalidates_all_files_before_writing() {
        let temp = tempdir().unwrap();
        let context = context(&temp);
        let error = execute(
            "*** Begin Patch\n\
*** Add File: would-have-been-written.txt\n\
+content\n\
*** Update File: missing.txt\n\
@@\n\
-old\n\
+new\n\
*** End Patch\n",
            &context,
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("file does not exist"));
        assert!(!temp.path().join("would-have-been-written.txt").exists());
    }

    #[tokio::test]
    async fn ambiguous_context_is_rejected_without_touching_the_file() {
        let temp = tempdir().unwrap();
        let path = temp.path().join("repeated.txt");
        fs::write(&path, "same\nvalue\nsame\nvalue\n").await.unwrap();
        let context = context(&temp);
        let error = execute(
            "*** Begin Patch\n\
*** Update File: repeated.txt\n\
@@\n\
\x20same\n\
-value\n\
+changed\n\
*** End Patch\n",
            &context,
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("matches 2 places in the file (lines 1, 3)"), "{error}");
        assert_eq!(fs::read_to_string(&path).await.unwrap(), "same\nvalue\nsame\nvalue\n");
    }

    #[tokio::test]
    async fn rejects_overlapping_hunks() {
        let temp = tempdir().unwrap();
        let path = temp.path().join("overlap.txt");
        fs::write(&path, "one\ntwo\nthree\n").await.unwrap();
        let context = context(&temp);
        let error = execute(
            "*** Begin Patch\n\
*** Update File: overlap.txt\n\
@@\n\
\x20one\n\
-two\n\
+TWO\n\
@@\n\
\x20TWO\n\
-three\n\
+THREE\n\
*** End Patch\n",
            &context,
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("overlaps or precedes"));
        assert_eq!(fs::read_to_string(&path).await.unwrap(), "one\ntwo\nthree\n");
    }

    #[tokio::test]
    async fn rolls_back_add_update_and_delete_when_a_later_write_fails() {
        let temp = tempdir().unwrap();
        fs::write(temp.path().join("update.txt"), "before\n").await.unwrap();
        fs::write(temp.path().join("delete.txt"), "restore me\n").await.unwrap();
        let context = context(&temp);
        let operations = parse_patch(
            "*** Begin Patch\n\
*** Add File: added.txt\n\
+new\n\
*** Update File: update.txt\n\
@@\n\
-before\n\
+after\n\
*** Delete File: delete.txt\n\
*** Add File: never.txt\n\
+never\n\
*** End Patch\n",
        )
        .unwrap();
        let prepared = prepare(operations, &context).await.unwrap();

        let error = commit_inner(&prepared, &context, 3).await.unwrap_err();
        assert!(error.to_string().contains("injected write failure"));
        assert!(!temp.path().join("added.txt").exists());
        assert_eq!(fs::read_to_string(temp.path().join("update.txt")).await.unwrap(), "before\n");
        assert_eq!(
            fs::read_to_string(temp.path().join("delete.txt")).await.unwrap(),
            "restore me\n"
        );
        assert!(!temp.path().join("never.txt").exists());
    }

    #[tokio::test]
    async fn cancelled_patch_does_not_start_commit() {
        let temp = tempdir().unwrap();
        let context = context(&temp);
        let operations = parse_patch(
            "*** Begin Patch\n\
*** Add File: first.txt\n\
+first\n\
*** End Patch\n",
        )
        .unwrap();
        let prepared = prepare(operations, &context).await.unwrap();
        context.cancellation.cancel();
        let error = commit(&prepared, &context).await.unwrap_err();
        assert!(matches!(error, ToolError::Cancelled));
        assert!(!temp.path().join("first.txt").exists());
    }

    #[test]
    fn rejects_malformed_patch_structure() {
        let cases = [
            ("", "must start"),
            ("*** Begin Patch\n*** End Patch\n", "no file operations"),
            ("*** Begin Patch\n*** Add File: a\n+ok\n", "missing *** End Patch"),
            ("*** Begin Patch\n*** Add File: a\nnot-added\n*** End Patch\n", "must start with '+'"),
            ("*** Begin Patch\n*** Update File: a\n*** End Patch\n", "contains no hunks"),
            (
                "*** Begin Patch\n*** Update File: a\n@@\n context\n*** End Patch\n",
                "must add or remove",
            ),
            (
                "*** Begin Patch\n*** Delete File: a\nunexpected\n*** End Patch\n",
                "expected another file",
            ),
            ("*** Begin Patch\n*** Unknown: a\n*** End Patch\n", "unknown patch directive"),
            (
                "*** Begin Patch\n*** Add File: a\n+ok\n*** End Patch\ntrailing\n",
                "after *** End Patch",
            ),
        ];
        for (patch, expected) in cases {
            let error = parse_patch(patch).unwrap_err().to_string();
            assert!(error.contains(expected), "expected {expected:?} in {error:?}");
        }
    }

    #[tokio::test]
    async fn rejects_duplicate_and_escaping_paths() {
        let temp = tempdir().unwrap();
        fs::write(temp.path().join("same.txt"), "value\n").await.unwrap();
        let context = context(&temp);
        let duplicate = execute(
            "*** Begin Patch\n\
*** Update File: same.txt\n\
@@\n\
-value\n\
+one\n\
*** Update File: ./same.txt\n\
@@\n\
-value\n\
+two\n\
*** End Patch\n",
            &context,
        )
        .await
        .unwrap_err();
        assert!(duplicate.to_string().contains("multiple operations target"));
        assert_eq!(fs::read_to_string(temp.path().join("same.txt")).await.unwrap(), "value\n");

        let escaping = execute(
            "*** Begin Patch\n*** Add File: ../outside.txt\n+bad\n*** End Patch\n",
            &context,
        )
        .await
        .unwrap_err();
        assert!(escaping.to_string().contains("escapes workspace"));
    }

    #[tokio::test]
    async fn preserves_crlf_and_absence_of_final_newline() {
        let temp = tempdir().unwrap();
        fs::write(temp.path().join("crlf.txt"), "one\r\ntwo\r\n").await.unwrap();
        fs::write(temp.path().join("unterminated.txt"), "one\ntwo").await.unwrap();
        let context = context(&temp);
        execute(
            "*** Begin Patch\n\
*** Update File: crlf.txt\n\
@@\n\
-two\n\
+changed\n\
*** Update File: unterminated.txt\n\
@@\n\
-two\n\
+changed\n\
*** End Patch\n",
            &context,
        )
        .await
        .unwrap();
        assert_eq!(fs::read(temp.path().join("crlf.txt")).await.unwrap(), b"one\r\nchanged\r\n");
        assert_eq!(fs::read(temp.path().join("unterminated.txt")).await.unwrap(), b"one\nchanged");
    }

    #[tokio::test]
    async fn deleting_the_last_unterminated_line_preserves_the_previous_ending() {
        let temp = tempdir().unwrap();
        fs::write(temp.path().join("file.txt"), "one\ntwo").await.unwrap();
        let context = context(&temp);
        execute(
            "*** Begin Patch\n\
*** Update File: file.txt\n\
@@\n\
\x20one\n\
-two\n\
*** End Patch\n",
            &context,
        )
        .await
        .unwrap();
        assert_eq!(fs::read_to_string(temp.path().join("file.txt")).await.unwrap(), "one\n");
    }

    #[tokio::test]
    async fn rejects_non_utf8_updates_but_can_delete_binary_files() {
        let temp = tempdir().unwrap();
        let path = temp.path().join("binary.dat");
        fs::write(&path, [0xff, 0xfe]).await.unwrap();
        let context = context(&temp);
        let error = execute(
            "*** Begin Patch\n*** Update File: binary.dat\n@@\n-old\n+new\n*** End Patch\n",
            &context,
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("not valid UTF-8"));
        assert_eq!(fs::read(&path).await.unwrap(), [0xff, 0xfe]);
    }

    async fn patch_file(original: &str, body: &str) -> Result<(String, ToolOutput), String> {
        let temp = tempdir().unwrap();
        let path = temp.path().join("f.txt");
        fs::write(&path, original).await.unwrap();
        let patch = format!("*** Begin Patch\n*** Update File: f.txt\n{body}*** End Patch\n");
        match execute(&patch, &context(&temp)).await {
            Ok(output) => Ok((fs::read_to_string(&path).await.unwrap(), output)),
            Err(error) => {
                assert_eq!(fs::read_to_string(&path).await.unwrap(), original, "file was modified");
                Err(error.to_string())
            }
        }
    }

    #[tokio::test]
    async fn whitespace_differences_in_context_are_tolerated_and_reported() {
        let (text, output) = patch_file(
            "fn a() {\n\tkeep();  \n\told();\n}\n",
            " fn a() {\n     keep();\n-    old();\n+\tnew();\n }\n",
        )
        .await
        .unwrap();
        // Context lines keep the file's own whitespace; only the changed line is replaced.
        assert_eq!(text, "fn a() {\n\tkeep();  \n\tnew();\n}\n");
        assert!(
            output.output.contains("Note: f.txt: hunk 1 matched ignoring indentation differences"),
            "{}",
            output.output
        );

        let (text, output) =
            patch_file("value  \nnext\n", "-value\n+other\n next\n").await.unwrap();
        assert_eq!(text, "other\nnext\n");
        assert!(output.output.contains("hunk 1 matched ignoring trailing whitespace"));
    }

    #[tokio::test]
    async fn typographic_punctuation_in_context_is_tolerated() {
        let (text, output) = patch_file(
            "title = “Don’t panic”\nbody\n",
            "-title = \"Don't panic\"\n+title = \"Relax\"\n body\n",
        )
        .await
        .unwrap();
        assert_eq!(text, "title = \"Relax\"\nbody\n");
        assert!(output.output.contains("normalising typographic"), "{}", output.output);
    }

    #[tokio::test]
    async fn exact_matches_win_over_tolerant_ones() {
        // Only the second block matches exactly; the first differs in indentation.
        let (text, output) =
            patch_file("  x = 1\n  y = 2\nx = 1\ny = 2\n", " x = 1\n-y = 2\n+y = 3\n")
                .await
                .unwrap();
        assert_eq!(text, "  x = 1\n  y = 2\nx = 1\ny = 3\n");
        assert!(!output.output.contains("Note:"), "{}", output.output);
    }

    #[tokio::test]
    async fn anchors_locate_a_hunk_inside_the_named_definition() {
        let original = "class A:\n    def run(self):\n        return 1\n\nclass B:\n    def run(self):\n        return 1\n";
        let ambiguous =
            patch_file(original, "@@\n-        return 1\n+        return 2\n").await.unwrap_err();
        assert!(
            ambiguous.contains(
                "f.txt: hunk 1 of 1 (patch line 3) matches 2 places in the file (lines 3, 7)"
            ),
            "{ambiguous}"
        );
        assert!(
            ambiguous.contains("`@@ <line of the enclosing function or class>`"),
            "{ambiguous}"
        );
        assert!(ambiguous.ends_with("No files were changed."), "{ambiguous}");

        let (text, _) = patch_file(original, "@@ class B:\n-        return 1\n+        return 2\n")
            .await
            .unwrap();
        assert_eq!(
            text,
            "class A:\n    def run(self):\n        return 1\n\nclass B:\n    def run(self):\n        return 2\n"
        );
    }

    #[tokio::test]
    async fn stacked_and_partial_anchors_narrow_the_search() {
        let original = "class A:\n    def a(self):\n        x = 1\n    def b(self):\n        x = 1\nclass B:\n    def a(self):\n        x = 1\n    def b(self):\n        x = 1\n";
        let (text, _) =
            patch_file(original, "@@ class B\n@@ def b(self):\n-        x = 1\n+        x = 2\n")
                .await
                .unwrap();
        assert_eq!(text.lines().nth(9), Some("        x = 2"));
        assert_eq!(text.matches("x = 1").count(), 3);
    }

    #[tokio::test]
    async fn the_anchor_line_may_be_repeated_as_context() {
        let (text, _) = patch_file(
            "fn a() {\n    one();\n}\nfn b() {\n    one();\n}\n",
            "@@ fn b() {\n fn b() {\n-    one();\n+    two();\n }\n",
        )
        .await
        .unwrap();
        assert_eq!(text, "fn a() {\n    one();\n}\nfn b() {\n    two();\n}\n");
    }

    #[tokio::test]
    async fn an_ambiguous_anchor_does_not_license_a_guess() {
        let original = "def f():\n    pass\ndef f():\n    pass\n";
        let error =
            patch_file(original, "@@ def f():\n-    pass\n+    return 1\n").await.unwrap_err();
        assert!(error.contains("matches 2 places in the file (lines 2, 4)"), "{error}");
    }

    #[tokio::test]
    async fn missing_anchors_are_reported_with_the_nearest_line() {
        let error = patch_file(
            "fn compute_total() {\n    1\n}\n",
            "@@ fn compute_totals() {\n-    1\n+    2\n",
        )
        .await
        .unwrap_err();
        assert!(
            error.contains(
                "could not find its anchor `@@ fn compute_totals() {` at or after file line 1."
            ),
            "{error}"
        );
        assert!(error.contains("Closest match is lines 1-1"), "{error}");
        assert!(error.contains("file has: \"fn compute_total() {\""), "{error}");
    }

    #[tokio::test]
    async fn unified_diff_headers_are_accepted_and_their_numbers_ignored() {
        let (text, _) = patch_file(
            "a\nb\nc\nfn target() {\n    old\n}\n",
            "@@ -99,3 +99,3 @@ fn target() {\n-    old\n+    new\n",
        )
        .await
        .unwrap();
        assert_eq!(text, "a\nb\nc\nfn target() {\n    new\n}\n");
        assert_eq!(hunk_anchor("@@ -1,2 +1,3 @@"), None);
        assert_eq!(hunk_anchor("@@ -1 +1 @@ impl X {"), Some("impl X {"));
        assert_eq!(hunk_anchor("@@ fn main() {"), Some("fn main() {"));
        assert_eq!(hunk_anchor("@@"), None);
    }

    #[tokio::test]
    async fn the_first_hunk_may_omit_its_header() {
        let (text, _) =
            patch_file("one\ntwo\nthree\n", " one\n-two\n+2\n@@\n-three\n+3\n").await.unwrap();
        assert_eq!(text, "one\n2\n3\n");
    }

    #[tokio::test]
    async fn pure_insertions_go_below_the_anchor_or_at_the_end() {
        let (appended, _) = patch_file("one\ntwo\n", "@@\n+three\n").await.unwrap();
        assert_eq!(appended, "one\ntwo\nthree\n");
        let (unterminated, _) = patch_file("one\ntwo", "+three\n").await.unwrap();
        assert_eq!(unterminated, "one\ntwo\nthree");
        let (anchored, _) =
            patch_file("use a;\nuse b;\n\nfn main() {}\n", "@@ use b;\n+use c;\n").await.unwrap();
        assert_eq!(anchored, "use a;\nuse b;\nuse c;\n\nfn main() {}\n");
        let (crlf, _) = patch_file("one\r\ntwo\r\n", "+three\n").await.unwrap();
        assert_eq!(crlf, "one\r\ntwo\r\nthree\r\n");
    }

    #[tokio::test]
    async fn end_of_file_marker_pins_a_hunk_to_the_last_lines() {
        let original = "}\nmiddle\n}\n";
        let ambiguous = patch_file(original, "-}\n+end\n").await.unwrap_err();
        assert!(ambiguous.contains("matches 2 places"), "{ambiguous}");
        let (text, _) = patch_file(original, "-}\n+end\n*** End of File\n").await.unwrap();
        assert_eq!(text, "}\nmiddle\nend\n");
    }

    #[tokio::test]
    async fn failures_name_the_hunk_and_show_the_nearest_text() {
        let original = "fn main() {\n    let total = add(1, 2);\n    print(total);\n}\n\nfn add(a: i32, b: i32) -> i32 {\n    a + b\n}\n";
        let error = patch_file(
            original,
            "@@\n fn main() {\n-    let total = add(1, 2);\n+    let total = add(2, 2);\n@@\n fn add(a: i32, b: i32) -> i32 {\n-    a - b\n+    a * b\n }\n",
        )
        .await
        .unwrap_err();
        assert!(
            error.starts_with(
                "edit failed: f.txt: hunk 2 of 2 (patch line 7) did not match the file"
            ),
            "{error}"
        );
        assert!(error.contains("Closest match is lines 6-8"), "{error}");
        assert!(error.contains("     7\t    a + b"), "{error}");
        assert!(error.contains("First difference at line 7:"), "{error}");
        assert!(error.contains("you sent: \"    a - b\""), "{error}");
        assert!(error.contains("file has: \"    a + b\""), "{error}");
        assert!(error.ends_with("No files were changed."), "{error}");
    }

    #[tokio::test]
    async fn unrelated_hunks_say_nothing_resembles_them() {
        let error = patch_file("alpha\nbeta\n", "-qqqqqqqq zzzzzzzz\n+x\n").await.unwrap_err();
        assert!(error.contains("Nothing in the file resembles them"), "{error}");
    }

    #[tokio::test]
    async fn bom_files_match_their_first_line_and_keep_the_bom() {
        let temp = tempdir().unwrap();
        let path = temp.path().join("bom.txt");
        fs::write(&path, "\u{feff}first\nsecond\n").await.unwrap();
        execute(
            "*** Begin Patch\n*** Update File: bom.txt\n@@\n-first\n+1st\n second\n*** End Patch\n",
            &context(&temp),
        )
        .await
        .unwrap();
        assert_eq!(fs::read_to_string(&path).await.unwrap(), "\u{feff}1st\nsecond\n");
    }

    #[tokio::test]
    async fn moves_files_with_and_without_edits() {
        let temp = tempdir().unwrap();
        fs::write(temp.path().join("old.rs"), "fn old() {}\n").await.unwrap();
        fs::write(temp.path().join("asset.bin"), b"\0\xff\0").await.unwrap();
        let output = execute(
            "*** Begin Patch\n\
*** Update File: old.rs\n\
*** Move to: src/new.rs\n\
@@\n\
-fn old() {}\n\
+fn new() {}\n\
*** Update File: asset.bin\n\
*** Move to: assets/asset.bin\n\
*** End Patch\n",
            &context(&temp),
        )
        .await
        .unwrap();
        assert!(!temp.path().join("old.rs").exists());
        assert!(!temp.path().join("asset.bin").exists());
        assert_eq!(
            fs::read_to_string(temp.path().join("src/new.rs")).await.unwrap(),
            "fn new() {}\n"
        );
        assert_eq!(fs::read(temp.path().join("assets/asset.bin")).await.unwrap(), b"\0\xff\0");
        assert_eq!(
            output.output,
            "Applied patch to 2 files:\nR old.rs -> src/new.rs (+1 -1)\nR asset.bin -> assets/asset.bin"
        );
        assert_eq!(output.structured["moved"], 2);
        assert_eq!(output.structured["files"][0]["moved_to"], "src/new.rs");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn moves_preserve_permissions_and_refuse_existing_destinations() {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempdir().unwrap();
        let script = temp.path().join("run.sh");
        fs::write(&script, "echo hi\n").await.unwrap();
        fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).await.unwrap();
        fs::write(temp.path().join("taken.sh"), "mine\n").await.unwrap();
        let context = context(&temp);

        let error = execute(
            "*** Begin Patch\n*** Update File: run.sh\n*** Move to: taken.sh\n*** End Patch\n",
            &context,
        )
        .await
        .unwrap_err();
        assert!(
            error.to_string().contains("cannot move to taken.sh: file already exists"),
            "{error}"
        );
        assert!(script.exists());

        execute(
            "*** Begin Patch\n*** Update File: run.sh\n*** Move to: bin/run.sh\n*** End Patch\n",
            &context,
        )
        .await
        .unwrap();
        let moved = fs::metadata(temp.path().join("bin/run.sh")).await.unwrap();
        assert_eq!(moved.permissions().mode() & 0o777, 0o755);
    }

    #[tokio::test]
    async fn a_failed_patch_rolls_back_moves() {
        let temp = tempdir().unwrap();
        fs::write(temp.path().join("a.txt"), "a\n").await.unwrap();
        let context = context(&temp);
        let operations = parse_patch(
            "*** Begin Patch\n\
*** Update File: a.txt\n\
*** Move to: b.txt\n\
@@\n\
-a\n\
+b\n\
*** Add File: never.txt\n\
+never\n\
*** End Patch\n",
        )
        .unwrap();
        let prepared = prepare(operations, &context).await.unwrap();
        let error = commit_inner(&prepared, &context, 1).await.unwrap_err();
        assert!(error.to_string().contains("injected write failure"));
        assert_eq!(fs::read_to_string(temp.path().join("a.txt")).await.unwrap(), "a\n");
        assert!(!temp.path().join("b.txt").exists());
        assert!(!temp.path().join("never.txt").exists());
    }

    #[tokio::test]
    async fn every_changed_file_is_checkpointed_and_restorable() {
        let temp = tempdir().unwrap();
        let store = tempdir().unwrap();
        fs::write(temp.path().join("edit.txt"), "before\n").await.unwrap();
        fs::write(temp.path().join("gone.txt"), "keep me\n").await.unwrap();
        fs::write(temp.path().join("from.txt"), "moving\n").await.unwrap();
        let workspace = Workspace::new(temp.path()).unwrap();
        let id = harness_core::RunId::new();
        let checkpoint =
            crate::Checkpoint::create(store.path(), workspace.clone(), id).await.unwrap();
        let mut context = ToolContext::new(workspace.clone());
        context.checkpoint = Some(checkpoint);
        execute(
            "*** Begin Patch\n\
*** Add File: created.txt\n\
+new\n\
*** Update File: edit.txt\n\
@@\n\
-before\n\
+after\n\
*** Delete File: gone.txt\n\
*** Update File: from.txt\n\
*** Move to: to.txt\n\
*** End Patch\n",
            &context,
        )
        .await
        .unwrap();
        assert!(temp.path().join("created.txt").exists());
        assert!(temp.path().join("to.txt").exists());

        crate::Checkpoint::restore(store.path(), &workspace, id, false).await.unwrap();
        assert!(!temp.path().join("created.txt").exists());
        assert!(!temp.path().join("to.txt").exists());
        assert_eq!(fs::read_to_string(temp.path().join("edit.txt")).await.unwrap(), "before\n");
        assert_eq!(fs::read_to_string(temp.path().join("gone.txt")).await.unwrap(), "keep me\n");
        assert_eq!(fs::read_to_string(temp.path().join("from.txt")).await.unwrap(), "moving\n");
    }

    #[tokio::test]
    async fn wrappers_around_the_patch_are_ignored() {
        for (prefix, suffix) in [("<<'EOF'\n", "EOF\n"), ("```diff\n", "```\n"), ("\n\n  ", "\n\n")]
        {
            let temp = tempdir().unwrap();
            let patch = format!(
                "{prefix}*** Begin Patch\n*** Add File: a.txt\n+hello\n*** End Patch\n{suffix}"
            );
            execute(&patch, &context(&temp)).await.unwrap();
            assert_eq!(fs::read_to_string(temp.path().join("a.txt")).await.unwrap(), "hello\n");
        }
        // Line numbers in errors still refer to the text as sent.
        let error = parse_patch("```\n*** Begin Patch\n*** Add File: a\nbad\n*** End Patch\n```\n")
            .unwrap_err()
            .to_string();
        assert!(error.contains("invalid patch at line 4"), "{error}");
        assert!(error.contains("found \"bad\""), "{error}");
    }

    #[tokio::test]
    async fn summary_lists_each_file_with_line_counts() {
        let temp = tempdir().unwrap();
        fs::write(temp.path().join("m.txt"), "a\nb\n").await.unwrap();
        fs::write(temp.path().join("d.txt"), "1\n2\n3\n").await.unwrap();
        let output = execute(
            "*** Begin Patch\n\
*** Add File: n.txt\n\
+x\n\
+y\n\
*** Update File: m.txt\n\
@@\n\
\x20a\n\
-b\n\
+B\n\
+C\n\
*** Delete File: d.txt\n\
*** End Patch\n",
            &context(&temp),
        )
        .await
        .unwrap();
        assert_eq!(
            output.output,
            "Applied patch to 3 files:\nA n.txt (+2)\nM m.txt (+2 -1)\nD d.txt (-3)"
        );
        assert_eq!(output.structured["lines_added"], 4);
        assert_eq!(output.structured["lines_removed"], 4);
        assert_eq!(
            output.structured["files"][1],
            json!({"path":"m.txt","action":"update","moved_to":null,"added":2,"removed":1})
        );
    }

    #[test]
    fn rejects_misplaced_move_and_malformed_hunk_lines_with_the_offending_text() {
        let cases = [
            ("*** Begin Patch\n*** Move to: b\n*** End Patch\n", "must directly follow"),
            (
                "*** Begin Patch\n*** Update File: a\n*** Move to:\n*** End Patch\n",
                "path must not be empty",
            ),
            (
                "*** Begin Patch\n*** Update File: a\n@@\nplain text\n*** End Patch\n",
                "found \"plain text\"",
            ),
            ("*** Begin Patch\nrandom\n*** End Patch\n", "found \"random\""),
            (
                "*** Begin Patch\n*** Update File: a\n@@ anchor only\n*** End Patch\n",
                "must add or remove",
            ),
        ];
        for (patch, expected) in cases {
            let error = parse_patch(patch).unwrap_err().to_string();
            assert!(error.contains(expected), "expected {expected:?} in {error:?}");
        }
    }

    #[test]
    fn hunks_apply_like_a_reference_implementation() {
        // Property: replacing any single line via a context hunk changes exactly that line,
        // for every line position and line-ending style.
        for ending in ["\n", "\r\n"] {
            for terminated in [true, false] {
                let lines: Vec<String> = (0..12).map(|index| format!("line {index}")).collect();
                let mut original = lines.join(ending);
                if terminated {
                    original.push_str(ending);
                }
                for target in 0..lines.len() {
                    let mut body = Vec::new();
                    if target > 0 {
                        body.push(HunkLine::Context(lines[target - 1].clone()));
                    }
                    body.push(HunkLine::Remove(lines[target].clone()));
                    body.push(HunkLine::Add("CHANGED".to_owned()));
                    if target + 1 < lines.len() {
                        body.push(HunkLine::Context(lines[target + 1].clone()));
                    }
                    let hunk =
                        Hunk { line: 3, anchors: Vec::new(), lines: body, end_of_file: false };
                    let (updated, notes) = apply_hunks(&original, &[hunk], "f").unwrap();
                    let mut expected_lines = lines.clone();
                    expected_lines[target] = "CHANGED".to_owned();
                    let mut expected = expected_lines.join(ending);
                    if terminated {
                        expected.push_str(ending);
                    }
                    assert_eq!(updated, expected, "target {target} ending {ending:?}");
                    assert!(notes.is_empty());
                }
            }
        }
    }
}
