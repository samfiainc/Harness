//! File-operation tracking: which files a session read and modified.
//!
//! The tracker is fed from tool calls using tool-name and argument-name
//! conventions rather than a dependency on any concrete tool implementation,
//! so it keeps working for MCP and third-party tools that follow the usual
//! `path` / `file_path` / `paths` / patch-header shapes.

use std::collections::BTreeMap;

use harness_core::{Message, Role, ToolCall};
use serde_json::Value;

use crate::{tokens::estimate_message, transcript::tool_result_is_error};

/// Longest path the tracker records; longer values are not real paths.
const MAX_PATH_BYTES: usize = 4_096;

/// What a tool call did to a file.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum FileOpKind {
    /// The file's content was brought into the conversation.
    Read,
    /// The file was created or changed.
    Write,
    /// The file was removed (or moved away).
    Delete,
}

/// One file touched by one tool call.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FileOp {
    /// Workspace path as the tool call spelled it, minus leading `./`.
    pub path: String,
    /// What happened to the file.
    pub kind: FileOpKind,
    /// For reads: only a line range was requested.
    pub partial: bool,
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum ToolFamily {
    Read,
    Write,
    Delete,
    Move,
    Patch,
}

fn tool_family(name: &str) -> Option<ToolFamily> {
    // Namespaced tools (`mcp__server__read_file`, `fs.read_file`) are
    // classified by their final segment.
    let base = name.rsplit("__").next().unwrap_or(name);
    let base = base.rsplit(['.', '/', ':']).next().unwrap_or(base);
    let matches = |candidates: &[&str]| candidates.iter().any(|c| base.eq_ignore_ascii_case(c));
    if matches(&["apply_patch", "patch", "apply_diff"]) {
        Some(ToolFamily::Patch)
    } else if matches(&["move_file", "rename_file", "mv", "move", "rename"]) {
        Some(ToolFamily::Move)
    } else if matches(&["delete_file", "remove_file", "rm", "delete", "unlink"]) {
        Some(ToolFamily::Delete)
    } else if matches(&[
        "read_file",
        "read_files",
        "read_many_files",
        "read",
        "view",
        "view_file",
        "open_file",
        "cat",
    ]) {
        Some(ToolFamily::Read)
    } else if matches(&[
        "write_file",
        "edit_file",
        "create_file",
        "append_file",
        "write",
        "edit",
        "multi_edit",
        "multiedit",
        "str_replace",
        "str_replace_editor",
        "str_replace_based_edit_tool",
        "insert",
        "replace",
        "notebook_edit",
    ]) {
        Some(ToolFamily::Write)
    } else {
        None
    }
}

const PATH_KEYS: [&str; 5] = ["path", "file_path", "filepath", "filename", "file"];
const RANGE_KEYS: [&str; 8] =
    ["offset", "limit", "start_line", "end_line", "line_start", "line_end", "view_range", "range"];

fn normalize_path(raw: &str) -> Option<String> {
    let mut path = raw.trim();
    while let Some(rest) = path.strip_prefix("./") {
        path = rest.trim_start_matches('/');
    }
    if path.is_empty() || path.len() > MAX_PATH_BYTES || path.contains('\n') {
        None
    } else {
        Some(path.to_owned())
    }
}

fn has_range(arguments: &Value) -> bool {
    RANGE_KEYS.iter().any(|key| arguments.get(key).is_some_and(|value| !value.is_null()))
}

fn push(ops: &mut Vec<FileOp>, raw: &str, kind: FileOpKind, partial: bool) {
    let Some(path) = normalize_path(raw) else { return };
    match ops.iter_mut().find(|op| op.path == path && op.kind == kind) {
        // The same file named twice in one call: a full read wins.
        Some(existing) => existing.partial &= partial,
        None => ops.push(FileOp { path, kind, partial }),
    }
}

fn collect_paths(arguments: &Value, kind: FileOpKind, ops: &mut Vec<FileOp>) {
    let partial = kind == FileOpKind::Read && has_range(arguments);
    for key in PATH_KEYS {
        if let Some(path) = arguments.get(key).and_then(Value::as_str) {
            push(ops, path, kind, partial);
        }
    }
    for key in ["paths", "files", "file_paths"] {
        let Some(items) = arguments.get(key).and_then(Value::as_array) else { continue };
        for item in items {
            match item {
                Value::String(path) => push(ops, path, kind, partial),
                Value::Object(_) => {
                    let item_partial = partial || (kind == FileOpKind::Read && has_range(item));
                    for path_key in PATH_KEYS {
                        if let Some(path) = item.get(path_key).and_then(Value::as_str) {
                            push(ops, path, kind, item_partial);
                        }
                    }
                }
                _ => {}
            }
        }
    }
}

fn collect_patch(patch: &str, ops: &mut Vec<FileOp>) {
    let mut updating: Option<&str> = None;
    let mut removed: Option<&str> = None;
    for line in patch.lines() {
        if let Some(path) = line.strip_prefix("*** Add File:") {
            push(ops, path, FileOpKind::Write, false);
            updating = None;
        } else if let Some(path) = line.strip_prefix("*** Update File:") {
            push(ops, path, FileOpKind::Write, false);
            updating = Some(path);
        } else if let Some(path) = line.strip_prefix("*** Delete File:") {
            push(ops, path, FileOpKind::Delete, false);
            updating = None;
        } else if let Some(path) = line.strip_prefix("*** Move to:") {
            // The file now lives at the new path only.
            if let Some(old) = updating.take() {
                let old = normalize_path(old);
                ops.retain(|op| Some(&op.path) != old.as_ref() || op.kind != FileOpKind::Write);
                if let Some(old) = old {
                    push(ops, &old, FileOpKind::Delete, false);
                }
            }
            push(ops, path, FileOpKind::Write, false);
        } else if let Some(path) = line.strip_prefix("--- ") {
            // Unified diff: remember the old side in case the new side is
            // /dev/null (a deletion).
            removed = Some(diff_path(path));
        } else if let Some(path) = line.strip_prefix("+++ ") {
            let path = diff_path(path);
            if path == "/dev/null" {
                if let Some(old) = removed.filter(|old| *old != "/dev/null") {
                    push(ops, old, FileOpKind::Delete, false);
                }
            } else {
                push(ops, path, FileOpKind::Write, false);
            }
            removed = None;
        }
    }
}

fn diff_path(raw: &str) -> &str {
    let path = raw.split('\t').next().unwrap_or(raw).trim();
    path.strip_prefix("a/").or_else(|| path.strip_prefix("b/")).unwrap_or(path)
}

/// Extracts the files a tool call reads or modifies.
///
/// Recognition is by convention: the tool's name selects a family (read,
/// write, delete, move, patch) and the arguments are searched for `path`,
/// `file_path`, `paths`, `files`, `source`/`destination`, or patch headers
/// (`*** Update File:` and unified-diff `+++` lines). Unknown tools yield no
/// operations.
#[must_use]
pub fn file_ops(call: &ToolCall) -> Vec<FileOp> {
    let mut ops = Vec::new();
    let Some(family) = tool_family(&call.name) else { return ops };
    let arguments = &call.arguments;
    match family {
        ToolFamily::Read => {
            collect_paths(arguments, FileOpKind::Read, &mut ops);
        }
        ToolFamily::Write => {
            // Editor-style tools multiplex on a `command` argument.
            let viewing = arguments.get("command").and_then(Value::as_str) == Some("view");
            let kind = if viewing { FileOpKind::Read } else { FileOpKind::Write };
            collect_paths(arguments, kind, &mut ops);
        }
        ToolFamily::Delete => collect_paths(arguments, FileOpKind::Delete, &mut ops),
        ToolFamily::Move => {
            for key in ["source", "from", "src", "old_path"] {
                if let Some(path) = arguments.get(key).and_then(Value::as_str) {
                    push(&mut ops, path, FileOpKind::Delete, false);
                }
            }
            for key in ["destination", "to", "dest", "dst", "new_path"] {
                if let Some(path) = arguments.get(key).and_then(Value::as_str) {
                    push(&mut ops, path, FileOpKind::Write, false);
                }
            }
        }
        ToolFamily::Patch => {
            for key in ["patch", "input", "diff"] {
                if let Some(patch) = arguments.get(key).and_then(Value::as_str) {
                    collect_patch(patch, &mut ops);
                }
            }
        }
    }
    ops
}

/// Everything known about one file's history in the session.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FileRecord {
    /// Number of successful reads.
    pub reads: u32,
    /// Number of successful writes.
    pub writes: u32,
    /// Logical time of the latest read.
    pub last_read: Option<u64>,
    /// Logical time of the latest write.
    pub last_write: Option<u64>,
    /// The latest operation removed the file.
    pub deleted: bool,
    /// Estimated tokens of the file's content, from the latest full read.
    pub content_tokens: Option<u64>,
}

impl FileRecord {
    const fn last_touched(&self) -> u64 {
        let read = match self.last_read {
            Some(value) => value,
            None => 0,
        };
        let write = match self.last_write {
            Some(value) => value,
            None => 0,
        };
        if read > write { read } else { write }
    }
}

/// One file to re-read after a compaction.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RestoreFile {
    /// Path to read.
    pub path: String,
    /// Most tokens of this file's content to bring back.
    pub token_budget: u64,
}

/// Files worth re-reading after a compaction, most recently edited first.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct RestorationPlan {
    /// Files to read, in priority order.
    pub files: Vec<RestoreFile>,
    /// Sum of the per-file budgets.
    pub total_tokens: u64,
}

/// Cumulative record of the files a session read and modified.
///
/// The tracker outlives compaction: messages that are about to be summarised
/// away are absorbed first, so the file list in a summary and the
/// post-compaction restoration plan cover the whole session.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FileTracker {
    records: BTreeMap<String, FileRecord>,
    clock: u64,
    capacity: usize,
}

impl Default for FileTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl FileTracker {
    /// Default number of distinct files remembered.
    pub const DEFAULT_CAPACITY: usize = 4_096;

    /// An empty tracker with [`Self::DEFAULT_CAPACITY`].
    #[must_use]
    pub const fn new() -> Self {
        Self::with_capacity(Self::DEFAULT_CAPACITY)
    }

    /// An empty tracker remembering at most `capacity` files (at least one).
    /// When full, the least recently touched file is forgotten.
    #[must_use]
    pub const fn with_capacity(capacity: usize) -> Self {
        Self {
            records: BTreeMap::new(),
            clock: 0,
            capacity: if capacity == 0 { 1 } else { capacity },
        }
    }

    /// Builds a tracker from a transcript.
    #[must_use]
    pub fn from_messages(messages: &[Message]) -> Self {
        let mut tracker = Self::new();
        tracker.absorb(messages);
        tracker
    }

    /// Records one operation. `content_tokens` is the observed size of the
    /// file's content when the operation revealed it.
    pub fn record(&mut self, op: &FileOp, content_tokens: Option<u64>) {
        self.clock += 1;
        if !self.records.contains_key(&op.path) && self.records.len() >= self.capacity {
            let oldest = self
                .records
                .iter()
                .min_by_key(|(path, record)| (record.last_touched(), path.as_str()))
                .map(|(path, _)| path.clone());
            if let Some(oldest) = oldest {
                self.records.remove(&oldest);
            }
        }
        let record = self.records.entry(op.path.clone()).or_insert(FileRecord {
            reads: 0,
            writes: 0,
            last_read: None,
            last_write: None,
            deleted: false,
            content_tokens: None,
        });
        match op.kind {
            FileOpKind::Read => {
                record.reads = record.reads.saturating_add(1);
                record.last_read = Some(self.clock);
                record.deleted = false;
                if !op.partial && content_tokens.is_some() {
                    record.content_tokens = content_tokens;
                }
            }
            FileOpKind::Write => {
                record.writes = record.writes.saturating_add(1);
                record.last_write = Some(self.clock);
                record.deleted = false;
                if content_tokens.is_some() {
                    record.content_tokens = content_tokens;
                }
            }
            FileOpKind::Delete => {
                record.writes = record.writes.saturating_add(1);
                record.last_write = Some(self.clock);
                record.deleted = true;
                record.content_tokens = None;
            }
        }
    }

    /// Records every successful file operation in `messages`, in order.
    ///
    /// A call counts only when its result message is present and not flagged
    /// as an error; an unanswered or failed call did not touch the file.
    pub fn absorb(&mut self, messages: &[Message]) {
        for (index, message) in messages.iter().enumerate() {
            if message.role != Role::Assistant {
                continue;
            }
            for call in &message.tool_calls {
                let ops = file_ops(call);
                if ops.is_empty() {
                    continue;
                }
                let result = messages[index + 1..]
                    .iter()
                    .take_while(|candidate| candidate.role == Role::Tool)
                    .find(|candidate| candidate.tool_call_id.as_ref() == Some(&call.id));
                let Some(result) = result else { continue };
                if tool_result_is_error(result) {
                    continue;
                }
                let reads = ops.iter().filter(|op| op.kind == FileOpKind::Read).count() as u64;
                let per_read = estimate_message(result).checked_div(reads);
                for op in &ops {
                    let observed = match op.kind {
                        FileOpKind::Read => per_read,
                        FileOpKind::Write | FileOpKind::Delete => None,
                    };
                    self.record(op, observed);
                }
            }
        }
    }

    /// Number of files tracked.
    #[must_use]
    pub fn len(&self) -> usize {
        self.records.len()
    }

    /// Whether no file has been tracked.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.records.is_empty()
    }

    /// The record for `path`, if tracked.
    #[must_use]
    pub fn get(&self, path: &str) -> Option<&FileRecord> {
        self.records.get(path)
    }

    /// All tracked files in path order.
    pub fn records(&self) -> impl Iterator<Item = (&str, &FileRecord)> {
        self.records.iter().map(|(path, record)| (path.as_str(), record))
    }

    /// Files that were read but never modified, in path order.
    #[must_use]
    pub fn read_only_files(&self) -> Vec<&str> {
        self.records
            .iter()
            .filter(|(_, record)| record.reads > 0 && record.writes == 0)
            .map(|(path, _)| path.as_str())
            .collect()
    }

    /// Files that were created, changed or deleted, most recent first.
    #[must_use]
    pub fn modified_files(&self) -> Vec<&str> {
        let mut modified: Vec<(&str, u64)> = self
            .records
            .iter()
            .filter_map(|(path, record)| record.last_write.map(|at| (path.as_str(), at)))
            .collect();
        modified.sort_by(|left, right| right.1.cmp(&left.1).then(left.0.cmp(right.0)));
        modified.into_iter().map(|(path, _)| path).collect()
    }

    /// Chooses the files to re-read after a compaction: the most recently
    /// edited files that still exist, at most `max_files` of them and at most
    /// `max_tokens` of content in total.
    ///
    /// Every file is capped at an equal share of `max_tokens` so one large
    /// file cannot crowd out the rest; a file whose size is known to be
    /// smaller only reserves what it needs.
    #[must_use]
    pub fn restoration_plan(&self, max_files: usize, max_tokens: u64) -> RestorationPlan {
        let mut plan = RestorationPlan::default();
        if max_files == 0 || max_tokens == 0 {
            return plan;
        }
        let share = (max_tokens / max_files as u64).max(1);
        for path in self.modified_files() {
            if plan.files.len() >= max_files || plan.total_tokens >= max_tokens {
                break;
            }
            let Some(record) = self.records.get(path) else { continue };
            if record.deleted {
                continue;
            }
            let wanted = record.content_tokens.unwrap_or(share).clamp(1, share);
            let token_budget = wanted.min(max_tokens - plan.total_tokens);
            plan.total_tokens += token_budget;
            plan.files.push(RestoreFile { path: path.to_owned(), token_budget });
        }
        plan
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::testkit::{call, result};

    fn ops(name: &str, arguments: Value) -> Vec<(String, FileOpKind, bool)> {
        file_ops(&call("id", name, arguments))
            .into_iter()
            .map(|op| (op.path, op.kind, op.partial))
            .collect()
    }

    #[test]
    fn recognises_single_path_conventions() {
        assert_eq!(
            ops("read_file", json!({"path": "./src/main.rs"})),
            vec![("src/main.rs".into(), FileOpKind::Read, false)]
        );
        assert_eq!(
            ops("Read", json!({"file_path": "/abs/a.rs", "offset": 10})),
            vec![("/abs/a.rs".into(), FileOpKind::Read, true)]
        );
        assert_eq!(
            ops("edit_file", json!({"path": "a.rs", "old_string": "x", "new_string": "y"})),
            vec![("a.rs".into(), FileOpKind::Write, false)]
        );
        assert_eq!(
            ops("mcp__fs__write_file", json!({"path": "b.rs", "content": ""})),
            vec![("b.rs".into(), FileOpKind::Write, false)]
        );
        assert_eq!(
            ops("delete_file", json!({"path": "gone.rs"})),
            vec![("gone.rs".into(), FileOpKind::Delete, false)]
        );
    }

    #[test]
    fn recognises_multi_path_conventions() {
        assert_eq!(
            ops("read_files", json!({"paths": ["a.rs", "b.rs", "a.rs"]})),
            vec![
                ("a.rs".into(), FileOpKind::Read, false),
                ("b.rs".into(), FileOpKind::Read, false)
            ]
        );
        assert_eq!(
            ops(
                "read_files",
                json!({"files": [{"path": "a.rs", "offset": 5}, {"path": "b.rs"}, 7]})
            ),
            vec![("a.rs".into(), FileOpKind::Read, true), ("b.rs".into(), FileOpKind::Read, false)]
        );
    }

    #[test]
    fn move_deletes_the_source_and_writes_the_destination() {
        assert_eq!(
            ops("move_file", json!({"source": "old.rs", "destination": "new.rs"})),
            vec![
                ("old.rs".into(), FileOpKind::Delete, false),
                ("new.rs".into(), FileOpKind::Write, false)
            ]
        );
    }

    #[test]
    fn parses_begin_patch_headers() {
        let patch = "*** Begin Patch\n*** Add File: new.rs\n+fn a() {}\n\
            *** Update File: src/lib.rs\n@@\n-a\n+b\n\
            *** Update File: old_name.rs\n*** Move to: new_name.rs\n@@\n-a\n+b\n\
            *** Delete File: dead.rs\n*** End Patch";
        assert_eq!(
            ops("apply_patch", json!({"patch": patch})),
            vec![
                ("new.rs".into(), FileOpKind::Write, false),
                ("src/lib.rs".into(), FileOpKind::Write, false),
                ("old_name.rs".into(), FileOpKind::Delete, false),
                ("new_name.rs".into(), FileOpKind::Write, false),
                ("dead.rs".into(), FileOpKind::Delete, false),
            ]
        );
    }

    #[test]
    fn parses_unified_diff_headers() {
        let diff = "--- a/src/a.rs\t2024\n+++ b/src/a.rs\t2024\n@@ -1 +1 @@\n-x\n+y\n\
            --- a/src/dead.rs\n+++ /dev/null\n@@ -1 +0,0 @@\n-x\n\
            --- /dev/null\n+++ b/src/new.rs\n@@ -0,0 +1 @@\n+x\n";
        assert_eq!(
            ops("apply_patch", json!({"input": diff})),
            vec![
                ("src/a.rs".into(), FileOpKind::Write, false),
                ("src/dead.rs".into(), FileOpKind::Delete, false),
                ("src/new.rs".into(), FileOpKind::Write, false),
            ]
        );
    }

    #[test]
    fn editor_view_command_is_a_read() {
        assert_eq!(
            ops("str_replace_editor", json!({"command": "view", "path": "a.rs"})),
            vec![("a.rs".into(), FileOpKind::Read, false)]
        );
        assert_eq!(
            ops("str_replace_editor", json!({"command": "str_replace", "path": "a.rs"})),
            vec![("a.rs".into(), FileOpKind::Write, false)]
        );
    }

    #[test]
    fn ignores_unknown_tools_and_malformed_arguments() {
        assert!(ops("run_command", json!({"command": "cat a.rs", "path": "a.rs"})).is_empty());
        assert!(ops("search_content", json!({"path": "src"})).is_empty());
        assert!(ops("read_file", json!({"path": 42})).is_empty());
        assert!(ops("read_file", json!("not an object")).is_empty());
        assert!(ops("read_file", json!({"path": "   "})).is_empty());
        assert!(ops("read_file", json!({"path": "a\nb"})).is_empty());
        assert!(ops("read_file", json!({"path": "x".repeat(MAX_PATH_BYTES + 1)})).is_empty());
        assert!(ops("apply_patch", json!({"patch": "no headers here"})).is_empty());
    }

    fn session() -> Vec<Message> {
        vec![
            Message::user("go"),
            Message::assistant("").with_tool_calls(vec![
                call("1", "read_file", json!({"path": "a.rs"})),
                call("2", "read_file", json!({"path": "missing.rs"})),
                call("3", "read_file", json!({"path": "b.rs"})),
            ]),
            result("1", "read_file", "fn a() {}\n".repeat(50), false),
            result("2", "read_file", "error: not found", true),
            result("3", "read_file", "fn b() {}\n", false),
            Message::assistant("").with_tool_calls(vec![
                call(
                    "4",
                    "edit_file",
                    json!({"path": "a.rs", "old_string": "a", "new_string": "z"}),
                ),
                call("5", "write_file", json!({"path": "c.rs", "content": "x"})),
                call("6", "delete_file", json!({"path": "b.rs"})),
                call("7", "edit_file", json!({"path": "failed.rs"})),
            ]),
            result("4", "edit_file", "ok", false),
            result("5", "write_file", "ok", false),
            result("6", "delete_file", "ok", false),
            result("7", "edit_file", "error: old_string not found", true),
            Message::assistant("").with_tool_calls(vec![call(
                "8",
                "write_file",
                json!({"path": "dangling.rs", "content": "x"}),
            )]),
        ]
    }

    #[test]
    fn absorb_counts_only_successful_answered_calls() {
        let tracker = FileTracker::from_messages(&session());
        assert_eq!(tracker.len(), 3);
        assert!(tracker.get("missing.rs").is_none());
        assert!(tracker.get("failed.rs").is_none());
        assert!(tracker.get("dangling.rs").is_none());
        let a = tracker.get("a.rs").unwrap();
        assert_eq!((a.reads, a.writes, a.deleted), (1, 1, false));
        assert!(a.content_tokens.unwrap() > 100);
        assert!(tracker.get("b.rs").unwrap().deleted);
        assert_eq!(tracker.modified_files(), vec!["b.rs", "c.rs", "a.rs"]);
        assert!(tracker.read_only_files().is_empty());
        assert_eq!(tracker.records().count(), 3);
    }

    #[test]
    fn restoration_prefers_recent_edits_and_skips_deleted_files() {
        let tracker = FileTracker::from_messages(&session());
        let plan = tracker.restoration_plan(5, 10_000);
        let paths: Vec<&str> = plan.files.iter().map(|file| file.path.as_str()).collect();
        assert_eq!(paths, vec!["c.rs", "a.rs"]);
        // c.rs has unknown size and reserves a full share; a.rs is known.
        assert_eq!(plan.files[0].token_budget, 2_000);
        assert_eq!(
            plan.files[1].token_budget,
            tracker.get("a.rs").unwrap().content_tokens.unwrap()
        );
        assert_eq!(plan.total_tokens, plan.files.iter().map(|file| file.token_budget).sum::<u64>());
    }

    #[test]
    fn restoration_respects_file_and_token_limits() {
        let tracker = FileTracker::from_messages(&session());
        assert_eq!(tracker.restoration_plan(0, 10_000), RestorationPlan::default());
        assert_eq!(tracker.restoration_plan(5, 0), RestorationPlan::default());
        let one = tracker.restoration_plan(1, 10_000);
        assert_eq!(one.files.len(), 1);
        assert_eq!(one.files[0].path, "c.rs");
        let tight = tracker.restoration_plan(2, 60);
        assert!(tight.total_tokens <= 60);
        assert!(tight.files.iter().all(|file| file.token_budget <= 30));
    }

    #[test]
    fn reading_again_after_delete_revives_the_file() {
        let mut tracker = FileTracker::new();
        let op = |kind| FileOp { path: "a.rs".into(), kind, partial: false };
        tracker.record(&op(FileOpKind::Write), Some(10));
        tracker.record(&op(FileOpKind::Delete), None);
        assert!(tracker.get("a.rs").unwrap().deleted);
        assert_eq!(tracker.get("a.rs").unwrap().content_tokens, None);
        tracker.record(&op(FileOpKind::Read), Some(25));
        let record = tracker.get("a.rs").unwrap();
        assert!(!record.deleted);
        assert_eq!(record.content_tokens, Some(25));
        tracker.record(
            &FileOp { path: "a.rs".into(), kind: FileOpKind::Read, partial: true },
            Some(3),
        );
        assert_eq!(tracker.get("a.rs").unwrap().content_tokens, Some(25));
    }

    #[test]
    fn capacity_evicts_the_least_recently_touched_file() {
        let mut tracker = FileTracker::with_capacity(2);
        for path in ["a.rs", "b.rs", "a.rs", "c.rs"] {
            tracker.record(
                &FileOp { path: path.into(), kind: FileOpKind::Read, partial: false },
                None,
            );
        }
        assert_eq!(tracker.len(), 2);
        assert!(tracker.get("b.rs").is_none());
        assert!(tracker.get("a.rs").is_some() && tracker.get("c.rs").is_some());
        assert!(!tracker.is_empty());
        assert_eq!(FileTracker::with_capacity(0).capacity, 1);
        assert_eq!(tracker.read_only_files(), vec!["a.rs", "c.rs"]);
    }
}
