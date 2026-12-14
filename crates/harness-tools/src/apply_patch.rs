use std::{
    collections::HashSet,
    path::{Path, PathBuf},
};

use async_trait::async_trait;
use harness_core::ToolSpec;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::fs;
use tokio_util::sync::CancellationToken;

use crate::{Tool, ToolContext, ToolError, ToolOutput, fs::atomic_write, tool::arguments};

const BEGIN_PATCH: &str = "*** Begin Patch";
const END_PATCH: &str = "*** End Patch";
const END_OF_FILE: &str = "*** End of File";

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
    Update { hunks: Vec<Hunk> },
    Delete,
}

#[derive(Debug)]
struct Hunk {
    line: usize,
    lines: Vec<HunkLine>,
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
}

#[async_trait]
impl Tool for ApplyPatch {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "apply_patch".into(),
            description: "Apply an exact-context Begin Patch transaction across multiple text files. Every operation is validated before writing; failed writes roll back earlier changes.".into(),
            input_schema: json!({
                "type": "object",
                "additionalProperties": false,
                "required": ["patch"],
                "properties": {
                    "patch": {
                        "type": "string",
                        "minLength": 1,
                        "description": "Patch using *** Begin Patch, *** Add File, *** Update File, *** Delete File, and *** End Patch"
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
        let prepared = prepare(operations, context).await?;
        commit(&prepared, &context.cancellation).await?;

        let mut added = 0;
        let mut updated = 0;
        let mut deleted = 0;
        let mut old_bytes = 0;
        let mut new_bytes = 0;
        for operation in &prepared {
            match operation.action {
                Action::Add => added += 1,
                Action::Update => updated += 1,
                Action::Delete => deleted += 1,
            }
            old_bytes += operation.backup.as_ref().map_or(0, |backup| backup.contents.len());
            new_bytes += operation.updated.as_ref().map_or(0, Vec::len);
        }
        let operations = prepared.len();
        Ok(ToolOutput::text(format!(
            "Applied {operations} file operation(s): {added} added, {updated} updated, {deleted} deleted"
        ))
        .with_structured(json!({
            "operations": operations,
            "added": added,
            "updated": updated,
            "deleted": deleted,
            "old_bytes": old_bytes,
            "new_bytes": new_bytes,
        })))
    }
}

fn parse_patch(patch: &str) -> Result<Vec<Operation>, ToolError> {
    let lines: Vec<&str> = patch.lines().collect();
    if lines.first() != Some(&BEGIN_PATCH) {
        return Err(parse_error(1, "patch must start with *** Begin Patch"));
    }

    let patch_len = lines.len();
    let mut parser = Parser { lines, index: 1 };
    let mut operations = Vec::new();
    while parser.index < parser.lines.len() {
        let line = parser.lines[parser.index];
        let line_number = parser.index + 1;
        match line {
            END_PATCH => {
                parser.index += 1;
                for (offset, trailing) in parser.lines[parser.index..].iter().enumerate() {
                    if !trailing.is_empty() {
                        return Err(parse_error(
                            parser.index + offset + 1,
                            "unexpected content after *** End Patch",
                        ));
                    }
                }
                if operations.is_empty() {
                    return Err(parse_error(line_number, "patch contains no file operations"));
                }
                return Ok(operations);
            }
            BEGIN_PATCH => return Err(parse_error(line_number, "duplicate *** Begin Patch")),
            _ if line.starts_with("*** Add File:") => {
                operations.push(parser.parse_add()?);
            }
            _ if line.starts_with("*** Update File:") => {
                operations.push(parser.parse_update()?);
            }
            _ if line.starts_with("*** Delete File:") => {
                operations.push(parser.parse_delete()?);
            }
            _ if line.starts_with("*** ") => {
                return Err(parse_error(line_number, format!("unknown patch directive: {line}")));
            }
            _ => {
                return Err(parse_error(line_number, "expected a file operation or *** End Patch"));
            }
        }
    }
    Err(parse_error(patch_len.max(1), "patch is missing *** End Patch"))
}

struct Parser<'a> {
    lines: Vec<&'a str>,
    index: usize,
}

impl Parser<'_> {
    fn parse_add(&mut self) -> Result<Operation, ToolError> {
        let line_number = self.index + 1;
        let path = operation_path(self.lines[self.index], "Add File", line_number)?;
        self.index += 1;
        let mut lines = Vec::new();
        while self.index < self.lines.len() && !self.at_operation_boundary() {
            let line_number = self.index + 1;
            let line = self.lines[self.index];
            if line == END_OF_FILE {
                self.index += 1;
                self.require_operation_boundary()?;
                break;
            }
            let Some(content) = line.strip_prefix('+') else {
                return Err(parse_error(line_number, "added file lines must start with '+'"));
            };
            lines.push(content.to_owned());
            self.index += 1;
        }
        Ok(Operation { path, line: line_number, kind: OperationKind::Add { lines } })
    }

    fn parse_update(&mut self) -> Result<Operation, ToolError> {
        let line_number = self.index + 1;
        let path = operation_path(self.lines[self.index], "Update File", line_number)?;
        self.index += 1;
        let mut hunks = Vec::new();
        while self.index < self.lines.len() && !self.at_operation_boundary() {
            if self.lines[self.index] == END_OF_FILE {
                self.index += 1;
                self.require_operation_boundary()?;
                break;
            }
            hunks.push(self.parse_hunk()?);
        }
        if hunks.is_empty() {
            return Err(parse_error(line_number, "update operation contains no hunks"));
        }
        Ok(Operation { path, line: line_number, kind: OperationKind::Update { hunks } })
    }

    fn parse_hunk(&mut self) -> Result<Hunk, ToolError> {
        let line_number = self.index + 1;
        let header = self.lines[self.index];
        let anchor = match header.strip_prefix("@@") {
            Some("") => None,
            Some(rest) => Some(rest.strip_prefix(' ').ok_or_else(|| {
                parse_error(line_number, "hunk header must be '@@' or '@@ exact context'")
            })?),
            None => {
                return Err(parse_error(line_number, "expected an update hunk starting with '@@'"));
            }
        };
        if anchor.is_some_and(str::is_empty) {
            return Err(parse_error(line_number, "hunk context must not be empty"));
        }
        self.index += 1;

        let mut lines = Vec::new();
        if let Some(anchor) = anchor {
            lines.push(HunkLine::Context(anchor.to_owned()));
        }
        let mut changes = 0;
        while self.index < self.lines.len()
            && !self.at_operation_boundary()
            && self.lines[self.index] != END_OF_FILE
            && !is_hunk_header(self.lines[self.index])
        {
            let line_number = self.index + 1;
            let line = self.lines[self.index];
            let parsed = if let Some(content) = line.strip_prefix(' ') {
                HunkLine::Context(content.to_owned())
            } else if let Some(content) = line.strip_prefix('-') {
                changes += 1;
                HunkLine::Remove(content.to_owned())
            } else if let Some(content) = line.strip_prefix('+') {
                changes += 1;
                HunkLine::Add(content.to_owned())
            } else if line.is_empty() {
                // Empty context lines are accepted by the conventional patch grammar.
                HunkLine::Context(String::new())
            } else {
                return Err(parse_error(
                    line_number,
                    "update hunk lines must start with ' ', '-', or '+'",
                ));
            };
            lines.push(parsed);
            self.index += 1;
        }
        if lines.is_empty() || changes == 0 {
            return Err(parse_error(
                line_number,
                "update hunk must add or remove at least one line",
            ));
        }
        Ok(Hunk { line: line_number, lines })
    }

    fn parse_delete(&mut self) -> Result<Operation, ToolError> {
        let line_number = self.index + 1;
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
                self.index + 1,
                "expected another file operation or *** End Patch",
            ));
        }
        Ok(())
    }
}

fn operation_path(line: &str, operation: &str, line_number: usize) -> Result<String, ToolError> {
    let prefix = format!("*** {operation}: ");
    let path = line.strip_prefix(&prefix).ok_or_else(|| {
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
        if !paths.insert(path.clone()) {
            return Err(ToolError::Edit(format!(
                "invalid patch at line {}: multiple operations target {}",
                operation.line,
                context.workspace.display_path(&path)
            )));
        }
        let display_path = context.workspace.display_path(&path);
        let item = match operation.kind {
            OperationKind::Add { lines } => {
                ensure_missing(&path, &display_path).await?;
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
                    updated: Some(contents.into_bytes()),
                }
            }
            OperationKind::Update { hunks } => {
                let backup = read_backup(&path, &display_path, "update").await?;
                let original = std::str::from_utf8(&backup.contents).map_err(|_| {
                    ToolError::Edit(format!(
                        "cannot update {display_path}: target is not valid UTF-8"
                    ))
                })?;
                let updated = apply_hunks(original, &hunks, &display_path)?;
                PreparedOperation {
                    path,
                    display_path,
                    action: Action::Update,
                    backup: Some(backup),
                    updated: Some(updated.into_bytes()),
                }
            }
            OperationKind::Delete => {
                let backup = read_backup(&path, &display_path, "delete").await?;
                PreparedOperation {
                    path,
                    display_path,
                    action: Action::Delete,
                    backup: Some(backup),
                    updated: None,
                }
            }
        };
        prepared.push(item);
    }
    Ok(prepared)
}

async fn ensure_missing(path: &Path, display_path: &str) -> Result<(), ToolError> {
    match fs::symlink_metadata(path).await {
        Ok(_) => Err(ToolError::Edit(format!("cannot add {display_path}: file already exists"))),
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

fn apply_hunks(original: &str, hunks: &[Hunk], display_path: &str) -> Result<String, ToolError> {
    let mut current = split_source_lines(original);
    let default_ending = current
        .iter()
        .find_map(|line| (!line.ending.is_empty()).then_some(line.ending.clone()))
        .unwrap_or_else(|| "\n".to_owned());
    let mut previous_end = None;

    for hunk in hunks {
        let old_lines: Vec<&str> = hunk
            .lines
            .iter()
            .filter_map(|line| match line {
                HunkLine::Context(text) | HunkLine::Remove(text) => Some(text.as_str()),
                HunkLine::Add(_) => None,
            })
            .collect();
        let start = find_unique_match(&current, &old_lines).map_err(|message| {
            ToolError::Edit(format!("{display_path}: hunk at line {} {message}", hunk.line))
        })?;
        let end = start + old_lines.len();
        if previous_end.is_some_and(|previous_end| start < previous_end) {
            return Err(ToolError::Edit(format!(
                "{display_path}: hunk at line {} overlaps or precedes an earlier hunk",
                hunk.line
            )));
        }

        let old_len = current.len();
        let final_old_ending =
            (end == old_len).then(|| current.last().map(|line| line.ending.clone())).flatten();
        let mut source_index = start;
        let mut replacement = Vec::new();
        for line in &hunk.lines {
            match line {
                HunkLine::Context(_) => {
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
        if end == old_len && ends_with_addition && !current.is_empty() {
            if let Some(ending) = final_old_ending {
                current.last_mut().expect("checked nonempty").ending = ending;
            }
        }
        previous_end = Some(start + replacement_len);
    }
    Ok(join_source_lines(&current))
}

fn find_unique_match(lines: &[SourceLine], pattern: &[&str]) -> Result<usize, &'static str> {
    if pattern.is_empty() {
        return if lines.is_empty() {
            Ok(0)
        } else {
            Err("has no context or removed lines; insertion point is ambiguous")
        };
    }
    if pattern.len() > lines.len() {
        return Err("context did not match");
    }
    let mut found = None;
    for start in 0..=lines.len() - pattern.len() {
        if lines[start..start + pattern.len()]
            .iter()
            .zip(pattern)
            .all(|(line, expected)| line.text == *expected)
        {
            if found.is_some() {
                return Err("context matched more than once; add more exact context");
            }
            found = Some(start);
        }
    }
    found.ok_or("context did not match")
}

async fn commit(
    operations: &[PreparedOperation],
    cancellation: &CancellationToken,
) -> Result<(), ToolError> {
    commit_inner(operations, cancellation, usize::MAX).await
}

async fn commit_inner(
    operations: &[PreparedOperation],
    cancellation: &CancellationToken,
    fail_at: usize,
) -> Result<(), ToolError> {
    for (index, operation) in operations.iter().enumerate() {
        let result = if index == fail_at {
            Err(ToolError::Edit("injected write failure".into()))
        } else if cancellation.is_cancelled() {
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
    Ok(())
}

async fn write_operation(operation: &PreparedOperation) -> Result<(), ToolError> {
    match operation.action {
        Action::Add | Action::Update => {
            let contents = operation.updated.as_deref().expect("writes have updated contents");
            atomic_write(&operation.path, contents).await
        }
        Action::Delete => fs::remove_file(&operation.path)
            .await
            .map_err(|error| ToolError::io(&operation.path, error)),
    }
}

async fn rollback(operations: &[PreparedOperation]) -> Vec<String> {
    let mut errors = Vec::new();
    for operation in operations.iter().rev() {
        let result = match operation.action {
            Action::Add => match fs::remove_file(&operation.path).await {
                Ok(()) => Ok(()),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(error) => Err(ToolError::io(&operation.path, error)),
            },
            Action::Update | Action::Delete => {
                let backup = operation.backup.as_ref().expect("existing files have backups");
                match atomic_write(&operation.path, &backup.contents).await {
                    Ok(()) if operation.action == Action::Delete => {
                        fs::set_permissions(&operation.path, backup.permissions.clone())
                            .await
                            .map_err(|error| ToolError::io(&operation.path, error))
                    }
                    result => result,
                }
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
        assert!(error.to_string().contains("matched more than once"));
        assert_eq!(fs::read_to_string(&path).await.unwrap(), "same\nvalue\nsame\nvalue\n");
    }

    #[tokio::test]
    async fn exact_context_does_not_trim_whitespace() {
        let temp = tempdir().unwrap();
        let path = temp.path().join("whitespace.txt");
        fs::write(&path, "  value  \n").await.unwrap();
        let context = context(&temp);
        let error = execute(
            "*** Begin Patch\n\
*** Update File: whitespace.txt\n\
@@\n\
-value\n\
+other\n\
*** End Patch\n",
            &context,
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("context did not match"));
        assert_eq!(fs::read_to_string(&path).await.unwrap(), "  value  \n");
    }

    #[tokio::test]
    async fn unanchored_insertion_is_ambiguous_in_a_nonempty_file() {
        let temp = tempdir().unwrap();
        let path = temp.path().join("existing.txt");
        fs::write(&path, "one\ntwo\n").await.unwrap();
        let context = context(&temp);
        let error = execute(
            "*** Begin Patch\n\
*** Update File: existing.txt\n\
@@\n\
+inserted\n\
*** End Patch\n",
            &context,
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("insertion point is ambiguous"));
        assert_eq!(fs::read_to_string(&path).await.unwrap(), "one\ntwo\n");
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

        let error = commit_inner(&prepared, &context.cancellation, 3).await.unwrap_err();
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
        let error = commit(&prepared, &context.cancellation).await.unwrap_err();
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
}
