//! `search_content`: ripgrep-class content search.
//!
//! The walk and the per-file matching both run in parallel, but results are deterministic:
//! candidate files are sorted first and searched in ordered batches, so a truncated result is
//! always the same prefix of the full, path-ordered result.

use std::{
    ops::Range,
    path::Path,
    sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};

use async_trait::async_trait;
use harness_core::ToolSpec;
use regex::{Regex, RegexBuilder};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use crate::{
    Tool, ToolContext, ToolError, ToolOutput,
    glob::{FileFilter, MAX_WALK_FILES, WalkOptions, WalkedFile, render_lines, walk_files},
    tool::arguments,
    truncate::{format_count, pluralize, truncate_head, truncate_line, truncate_line_around},
};

/// Files larger than this are skipped (and reported) rather than loaded.
const MAX_SEARCH_FILE_BYTES: u64 = 16 * 1024 * 1024;
/// Bytes inspected to decide whether a file is binary.
const SNIFF_BYTES: usize = 8 * 1024;
/// Characters shown per result line.
const MAX_LINE_CHARS: usize = 400;
/// Lines shown for a single multiline match.
const MAX_LINES_PER_MATCH: usize = 30;
const DEFAULT_HEAD_LIMIT: usize = 200;
const MAX_HEAD_LIMIT: usize = 2000;
const MAX_CONTEXT_LINES: usize = 20;
/// Upper bound on search worker threads.
const MAX_THREADS: usize = 12;
/// Files searched per ordered batch. Fixed (not per-core) so that where a truncated search
/// stops, and therefore what it reports, is the same on every machine.
const BATCH_FILES: usize = 256;

pub struct SearchContent;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Args {
    query: String,
    path: Option<String>,
    #[serde(default)]
    regex: bool,
    case_sensitive: Option<bool>,
    #[serde(default)]
    glob: OneOrMany,
    #[serde(default)]
    exclude: OneOrMany,
    #[serde(rename = "type")]
    file_type: Option<String>,
    before: Option<usize>,
    after: Option<usize>,
    context: Option<usize>,
    #[serde(default)]
    output_mode: Mode,
    #[serde(alias = "max_results")]
    head_limit: Option<usize>,
    #[serde(default)]
    multiline: bool,
    #[serde(default)]
    hidden: bool,
}

/// One or several strings, as models send either for list-like parameters.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(untagged)]
enum OneOrMany {
    #[default]
    None,
    One(String),
    Many(Vec<String>),
}

impl OneOrMany {
    fn into_vec(self) -> Vec<String> {
        match self {
            Self::None => Vec::new(),
            Self::One(value) => vec![value],
            Self::Many(values) => values,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
enum Mode {
    /// Matching lines with line numbers.
    #[default]
    Content,
    /// Only the paths of files containing a match.
    FilesWithMatches,
    /// Number of matches per file.
    Count,
}

impl Mode {
    fn name(self) -> &'static str {
        match self {
            Self::Content => "content",
            Self::FilesWithMatches => "files_with_matches",
            Self::Count => "count",
        }
    }
}

/// Everything a worker needs to search one file.
#[derive(Debug)]
struct Plan {
    regex: Regex,
    mode: Mode,
    multiline: bool,
    before: usize,
    after: usize,
    /// Most matches worth recording per file.
    per_file_cap: usize,
}

/// A line of output for one file.
#[derive(Debug, Eq, PartialEq)]
struct Entry {
    /// One-based line number.
    line: usize,
    text: String,
    is_match: bool,
    /// Number of matches whose display begins on this line (zero for continuation and
    /// context lines).
    starts: usize,
    /// Lines were skipped between the previous entry and this one.
    gap_before: bool,
}

#[derive(Debug, Eq, PartialEq)]
struct TextHits {
    /// Matching lines (or multiline matches) found in the file.
    matches: usize,
    /// Matches represented in `entries`; smaller than `matches` when the per-file cap applied.
    recorded: usize,
    entries: Vec<Entry>,
}

#[derive(Debug)]
struct FileHits {
    relative: String,
    hits: TextHits,
}

#[derive(Debug)]
enum FileOutcome {
    Hits(FileHits),
    NoMatch,
    TooLarge,
    Skipped,
}

#[derive(Debug, Default)]
struct SearchResults {
    files: Vec<FileHits>,
    /// Matches across `files` (files, in `files_with_matches` mode).
    units: usize,
    files_not_searched: usize,
    /// A file had more matches than were recorded, so `units` is a lower bound.
    undercounted: bool,
    too_large: usize,
    walk_capped: bool,
}

#[async_trait]
impl Tool for SearchContent {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "search_content".into(),
            description: "Search file contents across the workspace (ripgrep-style): fast, parallel, respects .gitignore, skips binary files. \
`query` is literal text unless regex=true (Rust regex syntax; escape literal braces/parens). Smart case: case-insensitive unless the query contains an uppercase letter. \
Narrow with path, glob (e.g. `*.rs`, `src/**/*.ts`), exclude and type (e.g. `rust`, `py`, `ts`). \
output_mode: `content` (default) prints `line:text` under each file path, with optional before/after/context lines; `files_with_matches` prints only paths; `count` prints `path:matches`. \
Results are ordered by path and capped at head_limit; a footer says when more exist. Use multiline=true for patterns that span lines.".into(),
            input_schema: json!({
                "type": "object",
                "additionalProperties": false,
                "required": ["query"],
                "properties": {
                    "query": { "type": "string", "minLength": 1, "description": "Text to find; a regular expression when regex=true" },
                    "path": { "type": "string", "description": "Workspace-relative file or directory to search; defaults to the workspace root" },
                    "regex": { "type": "boolean", "default": false, "description": "Interpret query as a regular expression instead of literal text" },
                    "case_sensitive": { "type": "boolean", "description": "Force case sensitivity on or off; default is smart case" },
                    "glob": {
                        "description": "Only search files matching these gitignore-style globs, relative to `path` (e.g. `*.rs`, `src/**/*.ts`)",
                        "anyOf": [{ "type": "string" }, { "type": "array", "items": { "type": "string" } }]
                    },
                    "exclude": {
                        "description": "Skip files or directories matching these globs (e.g. `*.min.js`, `vendor`)",
                        "anyOf": [{ "type": "string" }, { "type": "array", "items": { "type": "string" } }]
                    },
                    "type": { "type": "string", "description": "Only search files of this type: a ripgrep type name or file extension (rust, py, js, ts, go, java, md, json, ...)" },
                    "before": { "type": "integer", "minimum": 0, "maximum": MAX_CONTEXT_LINES, "description": "Lines of context to show before each match (content mode)" },
                    "after": { "type": "integer", "minimum": 0, "maximum": MAX_CONTEXT_LINES, "description": "Lines of context to show after each match (content mode)" },
                    "context": { "type": "integer", "minimum": 0, "maximum": MAX_CONTEXT_LINES, "description": "Lines of context before and after each match; before/after override it" },
                    "output_mode": { "type": "string", "enum": ["content", "files_with_matches", "count"], "default": "content", "description": "content: matching lines; files_with_matches: paths only; count: matches per file" },
                    "head_limit": { "type": "integer", "minimum": 1, "maximum": MAX_HEAD_LIMIT, "default": DEFAULT_HEAD_LIMIT, "description": "Maximum matches (content), files (files_with_matches) or entries (count) to return" },
                    "multiline": { "type": "boolean", "default": false, "description": "Let the pattern span lines: `.` also matches newlines" },
                    "hidden": { "type": "boolean", "default": false, "description": "Also search dot-files and dot-directories (never .git)" }
                }
            }),
        }
    }

    async fn execute(&self, value: Value, context: &ToolContext) -> Result<ToolOutput, ToolError> {
        let args: Args = arguments(value, "search_content")?;
        if args.query.is_empty() {
            return Err(ToolError::invalid("search_content", "query must not be empty"));
        }
        if args.head_limit == Some(0) {
            return Err(ToolError::invalid("search_content", "head_limit must be at least 1"));
        }
        let limit = args.head_limit.unwrap_or(DEFAULT_HEAD_LIMIT).min(MAX_HEAD_LIMIT);
        let case_sensitive =
            args.case_sensitive.unwrap_or_else(|| has_uppercase_literal(&args.query, args.regex));
        let regex = build_regex(&args.query, args.regex, case_sensitive, args.multiline)?;
        let before = args.before.or(args.context).unwrap_or(0).min(MAX_CONTEXT_LINES);
        let after = args.after.or(args.context).unwrap_or(0).min(MAX_CONTEXT_LINES);
        let plan = Plan {
            regex,
            mode: args.output_mode,
            multiline: args.multiline,
            before,
            after,
            per_file_cap: limit + 1,
        };

        let start = context.workspace.resolve(args.path.as_deref().unwrap_or(""))?;
        let display_start = context.workspace.display_path(&start);
        let metadata = tokio::fs::metadata(&start).await.map_err(|error| {
            ToolError::io(if display_start.is_empty() { "." } else { &display_start }, error)
        })?;
        let base = if metadata.is_dir() {
            start.clone()
        } else {
            start.parent().unwrap_or(context.workspace.root()).to_path_buf()
        };
        let globs = args.glob.into_vec();
        let excludes = args.exclude.into_vec();
        let filter =
            FileFilter::new(&base, &globs, &excludes, args.file_type.as_deref(), "search_content")?;
        let options = WalkOptions {
            start,
            root: context.workspace.root().to_path_buf(),
            hidden: args.hidden,
            max_depth: None,
            max_files: MAX_WALK_FILES,
            modified: false,
        };

        let token = context.cancellation.clone();
        let results = tokio::task::spawn_blocking(move || {
            let mut walked = walk_files(&options, &filter, &token);
            walked.files.sort_unstable_by(|left, right| left.relative.cmp(&right.relative));
            let mut results = search_files(&walked.files, &plan, limit, &token);
            results.walk_capped = walked.capped;
            (results, plan)
        })
        .await
        .map_err(|error| ToolError::Denied(format!("search task failed: {error}")))?;
        if context.cancellation.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        let (results, plan) = results;

        if results.files.is_empty() {
            let message = no_match_message(
                &args.query,
                args.regex,
                case_sensitive && args.case_sensitive.is_none(),
                &display_start,
                !globs.is_empty() || !excludes.is_empty() || args.file_type.is_some(),
                &results,
            );
            return Ok(ToolOutput::text(truncate_head(&message, context.max_output_bytes).text)
                .with_structured(json!({
                    "mode": plan.mode.name(),
                    "count": 0,
                    "files": 0,
                    "limit": limit,
                    "truncated": false,
                })));
        }
        Ok(render(&results, &plan, limit, context.max_output_bytes))
    }
}

/// Smart case: does the query contain an uppercase *literal*? Escapes such as `\S` and `\W` in
/// a regular expression are not literals.
fn has_uppercase_literal(query: &str, regex: bool) -> bool {
    let mut characters = query.chars();
    while let Some(character) = characters.next() {
        if regex && character == '\\' {
            characters.next();
        } else if character.is_uppercase() {
            return true;
        }
    }
    false
}

fn build_regex(
    query: &str,
    regex: bool,
    case_sensitive: bool,
    multiline: bool,
) -> Result<Regex, ToolError> {
    let pattern = if regex { query.to_owned() } else { regex::escape(query) };
    RegexBuilder::new(&pattern)
        .case_insensitive(!case_sensitive)
        .multi_line(true)
        .crlf(true)
        .dot_matches_new_line(multiline)
        .build()
        .map_err(|error| {
            let detail = error.to_string();
            let reason = detail.lines().last().unwrap_or(&detail).trim();
            ToolError::invalid(
                "search_content",
                format!(
                    "query is not a valid regular expression ({reason}). Escape special characters such as ( ) [ ] {{ }} . * + ? with a backslash, or set regex=false to search for the literal text"
                ),
            )
        })
}

/// Search sorted `files` in ordered parallel batches, stopping once `limit` is reached.
fn search_files(
    files: &[WalkedFile],
    plan: &Plan,
    limit: usize,
    cancellation: &CancellationToken,
) -> SearchResults {
    let threads =
        std::thread::available_parallelism().map_or(4, std::num::NonZero::get).min(MAX_THREADS);
    let mut results = SearchResults::default();
    let mut searched = 0;
    for batch in files.chunks(BATCH_FILES) {
        if cancellation.is_cancelled() || results.units >= limit {
            break;
        }
        for outcome in search_batch(batch, plan, threads, cancellation) {
            match outcome {
                FileOutcome::Hits(file) => {
                    results.units += match plan.mode {
                        Mode::FilesWithMatches | Mode::Count => 1,
                        Mode::Content => {
                            results.undercounted |= file.hits.matches > file.hits.recorded;
                            file.hits.matches
                        }
                    };
                    results.files.push(file);
                }
                FileOutcome::TooLarge => results.too_large += 1,
                FileOutcome::NoMatch | FileOutcome::Skipped => {}
            }
        }
        searched += batch.len();
    }
    results.files_not_searched = files.len() - searched;
    results
}

/// Search one batch, returning outcomes in the batch's order.
fn search_batch(
    batch: &[WalkedFile],
    plan: &Plan,
    threads: usize,
    cancellation: &CancellationToken,
) -> Vec<FileOutcome> {
    let search = |file: &WalkedFile| {
        if cancellation.is_cancelled() {
            FileOutcome::Skipped
        } else {
            search_file(&file.path, &file.relative, plan)
        }
    };
    let workers = threads.min(batch.len().div_ceil(4));
    if workers <= 1 {
        return batch.iter().map(search).collect();
    }
    let next = AtomicUsize::new(0);
    let collected: Mutex<Vec<(usize, FileOutcome)>> = Mutex::new(Vec::with_capacity(batch.len()));
    std::thread::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|| {
                let mut local = Vec::new();
                loop {
                    let index = next.fetch_add(1, Ordering::Relaxed);
                    let Some(file) = batch.get(index) else { break };
                    local.push((index, search(file)));
                }
                collected
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .append(&mut local);
            });
        }
    });
    let mut outcomes = collected.into_inner().unwrap_or_else(std::sync::PoisonError::into_inner);
    outcomes.sort_unstable_by_key(|(index, _)| *index);
    outcomes.into_iter().map(|(_, outcome)| outcome).collect()
}

fn search_file(path: &Path, relative: &str, plan: &Plan) -> FileOutcome {
    match std::fs::metadata(path) {
        Ok(metadata) if metadata.len() > MAX_SEARCH_FILE_BYTES => return FileOutcome::TooLarge,
        Ok(_) => {}
        Err(_) => return FileOutcome::Skipped,
    }
    let Ok(bytes) = std::fs::read(path) else { return FileOutcome::Skipped };
    if bytes[..bytes.len().min(SNIFF_BYTES)].contains(&0) {
        return FileOutcome::Skipped;
    }
    let text = String::from_utf8_lossy(&bytes);
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    match search_text(text, plan) {
        Some(hits) => FileOutcome::Hits(FileHits { relative: relative.to_owned(), hits }),
        None => FileOutcome::NoMatch,
    }
}

/// Find matches in one file's text. Returns `None` when there are none.
fn search_text(text: &str, plan: &Plan) -> Option<TextHits> {
    // One pass over the whole text rejects most files without splitting them into lines.
    if !plan.regex.is_match(text) {
        return None;
    }
    if plan.mode == Mode::FilesWithMatches {
        return Some(TextHits { matches: 1, recorded: 0, entries: Vec::new() });
    }
    let record = plan.mode == Mode::Content;
    let lines: Vec<&str> = text.lines().collect();
    // (first line index, last line index, focus range within the first line)
    let mut spans: Vec<(usize, usize, Range<usize>)> = Vec::new();
    let mut matches = 0;

    if plan.multiline {
        let mut line_starts = vec![0];
        line_starts.extend(text.match_indices('\n').map(|(index, _)| index + 1));
        let line_of = |offset: usize| line_starts.partition_point(|start| *start <= offset) - 1;
        for found in plan.regex.find_iter(text) {
            if found.is_empty() {
                continue;
            }
            matches += 1;
            if record && spans.len() < plan.per_file_cap {
                let first = line_of(found.start());
                let last = line_of(found.end() - 1).min(lines.len().saturating_sub(1));
                let column = found.start() - line_starts[first];
                spans.push((first, last.max(first), column..column + found.len()));
            }
        }
    } else {
        for (index, line) in lines.iter().enumerate() {
            let Some(found) = plan.regex.find(line) else { continue };
            matches += 1;
            if record {
                if spans.len() >= plan.per_file_cap {
                    break;
                }
                spans.push((index, index, found.range()));
            }
        }
    }
    if matches == 0 {
        return None;
    }
    let recorded = spans.len();
    Some(TextHits { matches, recorded, entries: entries(&lines, &spans, plan) })
}

/// Turn match spans into output lines, merging overlapping context windows.
#[expect(clippy::needless_range_loop, reason = "each line is emitted together with its index")]
fn entries(lines: &[&str], spans: &[(usize, usize, Range<usize>)], plan: &Plan) -> Vec<Entry> {
    let mut entries = Vec::new();
    // Index of the next line that has not been emitted yet.
    let mut next_unemitted = 0;
    let has_context = plan.before > 0 || plan.after > 0 || plan.multiline;
    for (position, (first, last, focus)) in spans.iter().enumerate() {
        if *first >= lines.len() {
            break;
        }
        let context_start = first.saturating_sub(plan.before).max(next_unemitted);
        let mut gap = has_context && !entries.is_empty() && context_start > next_unemitted;
        let mut push = |entries: &mut Vec<Entry>, index: usize, starts: Option<usize>, text| {
            entries.push(Entry {
                line: index + 1,
                text,
                is_match: starts.is_some(),
                starts: starts.unwrap_or(0),
                gap_before: gap,
            });
            gap = false;
        };
        for index in context_start..*first {
            push(&mut entries, index, None, context_text(lines[index]));
        }
        let shown_last = (*last).min(first + MAX_LINES_PER_MATCH - 1);
        let mut started = false;
        for index in (*first).max(next_unemitted)..=shown_last {
            let text = if index == *first {
                truncate_line_around(lines[index].trim_end(), focus.clone(), MAX_LINE_CHARS)
                    .into_owned()
            } else {
                context_text(lines[index])
            };
            push(&mut entries, index, Some(usize::from(!started)), text);
            started = true;
        }
        if !started {
            // Every line of this match was already shown as part of the previous one.
            if let Some(previous) = entries.iter_mut().rev().find(|entry| entry.is_match) {
                previous.starts += 1;
            }
        }
        next_unemitted = next_unemitted.max(shown_last + 1);
        if *last > shown_last {
            entries.push(Entry {
                line: shown_last + 2,
                text: format!("… [match continues for {} more lines]", last - shown_last),
                is_match: false,
                starts: 0,
                gap_before: false,
            });
            next_unemitted = last + 1;
        }
        // Trailing context stops where the next match's own lines begin.
        let next_first = spans.get(position + 1).map_or(usize::MAX, |next| next.0);
        let context_end = (last + plan.after).min(lines.len() - 1);
        let trailing_end = (context_end + 1).min(next_first);
        while next_unemitted < trailing_end {
            push(&mut entries, next_unemitted, None, context_text(lines[next_unemitted]));
            next_unemitted += 1;
        }
    }
    entries
}

fn context_text(line: &str) -> String {
    truncate_line(line.trim_end(), MAX_LINE_CHARS).into_owned()
}

fn render(results: &SearchResults, plan: &Plan, limit: usize, max_bytes: usize) -> ToolOutput {
    // Each output line, with the number of result units (matches or files) it completes.
    let mut lines: Vec<String> = Vec::new();
    let mut units_at: Vec<usize> = Vec::new();
    let mut units = 0;
    let total_matches: usize = results.files.iter().map(|file| file.hits.matches).sum();
    'files: for (index, file) in results.files.iter().enumerate() {
        match plan.mode {
            Mode::FilesWithMatches | Mode::Count => {
                if units >= limit {
                    break 'files;
                }
                units += 1;
                lines.push(match plan.mode {
                    Mode::Count => format!("{}:{}", file.relative, file.hits.matches),
                    _ => file.relative.clone(),
                });
                units_at.push(units);
            }
            Mode::Content => {
                if units >= limit {
                    break 'files;
                }
                if index > 0 {
                    lines.push(String::new());
                    units_at.push(units);
                }
                lines.push(file.relative.clone());
                units_at.push(units);
                for entry in &file.hits.entries {
                    if entry.starts > 0 && units >= limit {
                        break;
                    }
                    if entry.gap_before {
                        lines.push("--".to_owned());
                        units_at.push(units);
                    }
                    units += entry.starts;
                    let marker = if entry.is_match { ':' } else { '-' };
                    lines.push(format!("{}{marker}{}", entry.line, entry.text));
                    units_at.push(units);
                }
            }
        }
    }

    let available = results.units;
    let noun = match plan.mode {
        Mode::Content => "matches",
        Mode::FilesWithMatches | Mode::Count => "files",
    };
    let more_possible =
        results.files_not_searched > 0 || results.walk_capped || results.undercounted;
    let footer = |shown_lines: usize| {
        let shown_units = shown_lines.checked_sub(1).map_or(0, |last| units_at[last]);
        let mut notes = Vec::new();
        if shown_units < available || more_possible {
            let mut note = format!(
                "[showing {} of {}{} {noun}",
                format_count(shown_units),
                format_count(available),
                if more_possible { "+" } else { "" },
            );
            if results.files_not_searched > 0 {
                note.push_str(&format!(
                    "; stopped at head_limit with {} unsearched",
                    pluralize(results.files_not_searched, "file")
                ));
            }
            note.push_str("; narrow the query, add path/glob/type filters, or raise head_limit]");
            notes.push(note);
        } else if plan.mode == Mode::Count {
            notes.push(format!(
                "[{} {} in {}]",
                format_count(total_matches),
                if total_matches == 1 { "match" } else { "matches" },
                pluralize(results.files.len(), "file")
            ));
        }
        if results.too_large > 0 {
            notes.push(format!(
                "[skipped {} larger than 16 MB]",
                pluralize(results.too_large, "file")
            ));
        }
        (!notes.is_empty()).then(|| notes.join("\n"))
    };
    let (output, shown_lines, cut) = render_lines(&lines, max_bytes, footer);
    let shown_units = shown_lines.checked_sub(1).map_or(0, |last| units_at[last]);
    let truncated = cut || shown_units < available || more_possible;
    ToolOutput::text(output)
        .with_structured(json!({
            "mode": plan.mode.name(),
            "count": if plan.mode == Mode::Count { total_matches } else { shown_units },
            "files": results.files.len(),
            "limit": limit,
            "truncated": truncated,
            "skipped_large_files": results.too_large,
        }))
        .truncated(truncated)
}

fn no_match_message(
    query: &str,
    regex: bool,
    smart_case_sensitive: bool,
    display_start: &str,
    filtered: bool,
    results: &SearchResults,
) -> String {
    let kind = if regex { "regex" } else { "text" };
    let mut message = format!("No matches for {kind} {query:?}");
    if !display_start.is_empty() {
        message.push_str(&format!(" in {display_start}"));
    }
    message.push('.');
    let mut hints = Vec::new();
    if smart_case_sensitive {
        hints.push("the search was case-sensitive because the query has an uppercase letter (pass case_sensitive=false to relax)");
    }
    if filtered {
        hints.push("glob/exclude/type filters were applied");
    }
    if !regex && query.contains(['\\', '|']) {
        hints.push("the query was treated as literal text (pass regex=true for a pattern)");
    }
    if results.too_large > 0 {
        hints.push("some files larger than 16 MB were skipped");
    }
    if !hints.is_empty() {
        message.push_str(" Note: ");
        message.push_str(&hints.join("; "));
        message.push('.');
    }
    message
}

#[cfg(test)]
mod tests {
    use tempfile::{TempDir, tempdir};

    use super::*;
    use crate::Workspace;

    fn workspace(files: &[(&str, &str)]) -> TempDir {
        let temp = tempdir().unwrap();
        for (file, content) in files {
            let path = temp.path().join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, content).unwrap();
        }
        temp
    }

    async fn search(root: &Path, arguments: Value) -> Result<ToolOutput, ToolError> {
        SearchContent.execute(arguments, &ToolContext::new(Workspace::new(root).unwrap())).await
    }

    fn plan(pattern: &str, mode: Mode, multiline: bool, before: usize, after: usize) -> Plan {
        Plan {
            regex: build_regex(pattern, true, true, multiline).unwrap(),
            mode,
            multiline,
            before,
            after,
            per_file_cap: 100,
        }
    }

    fn shape(hits: &TextHits) -> Vec<(usize, bool, bool)> {
        hits.entries.iter().map(|entry| (entry.line, entry.is_match, entry.gap_before)).collect()
    }

    #[tokio::test]
    async fn literal_search_is_smart_case_and_deterministic() {
        let temp = workspace(&[("b.rs", "needle here\n"), ("a.rs", "  NEEDLE here\n")]);
        std::fs::write(temp.path().join("binary"), b"needle\0hidden").unwrap();
        let output = search(temp.path(), json!({"query":"needle"})).await.unwrap();
        assert_eq!(output.output, "a.rs\n1:  NEEDLE here\n\nb.rs\n1:needle here");
        assert!(!output.truncated);
        assert_eq!(
            output.structured,
            json!({"mode":"content","count":2,"files":2,"limit":200,"truncated":false,"skipped_large_files":0})
        );

        let sensitive = search(temp.path(), json!({"query":"NEEDLE"})).await.unwrap();
        assert_eq!(sensitive.output, "a.rs\n1:  NEEDLE here");
        let forced =
            search(temp.path(), json!({"query":"NEEDLE","case_sensitive":false})).await.unwrap();
        assert_eq!(forced.structured["count"], 2);
    }

    #[tokio::test]
    async fn literal_queries_do_not_interpret_regex_syntax() {
        let temp = workspace(&[("a.txt", "call(a.b)\ncallXaYb\nvec![1]\n")]);
        let literal = search(temp.path(), json!({"query":"call(a.b)"})).await.unwrap();
        assert_eq!(literal.output, "a.txt\n1:call(a.b)");
        let bracket = search(temp.path(), json!({"query":"vec![1]"})).await.unwrap();
        assert_eq!(bracket.output, "a.txt\n3:vec![1]");
        let regex = search(temp.path(), json!({"query":"call.a.b","regex":true})).await.unwrap();
        assert_eq!(regex.output, "a.txt\n1:call(a.b)\n2:callXaYb");
    }

    #[tokio::test]
    async fn regex_validation_is_an_actionable_tool_error() {
        let temp = tempdir().unwrap();
        let error = search(temp.path(), json!({"query":"fn (","regex":true})).await.unwrap_err();
        let message = error.to_string();
        assert!(
            message.starts_with(
                "invalid arguments for search_content: query is not a valid regular expression"
            ),
            "{message}"
        );
        assert!(message.contains("unclosed group"), "{message}");
        assert!(message.contains("regex=false"), "{message}");
    }

    #[tokio::test]
    async fn regex_smart_case_ignores_escape_classes_and_anchors_work_per_line() {
        let temp = workspace(&[("a.txt", "Alpha one\r\nbeta two\r\nalpha three\r\n")]);
        let output =
            search(temp.path(), json!({"query":r"^alpha\S*\s\w+$","regex":true})).await.unwrap();
        assert_eq!(output.output, "a.txt\n1:Alpha one\n3:alpha three");
        assert!(has_uppercase_literal(r"\Sfoo", false));
        assert!(!has_uppercase_literal(r"\Sfoo\W", true));
        assert!(has_uppercase_literal(r"\sFoo", true));
    }

    #[tokio::test]
    async fn glob_exclude_and_type_filters_narrow_the_search() {
        let temp = workspace(&[
            ("src/a.rs", "target\n"),
            ("src/b.ts", "target\n"),
            ("src/gen/c.rs", "target\n"),
            ("docs/d.md", "target\n"),
            ("e.rs", "target\n"),
        ]);
        let files =
            |output: &ToolOutput| output.output.lines().map(str::to_owned).collect::<Vec<_>>();
        let base = json!({"query":"target","output_mode":"files_with_matches"});
        let with = |extra: Value| {
            let mut arguments = base.clone();
            arguments.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
            arguments
        };
        let globbed = search(temp.path(), with(json!({"glob":"*.rs"}))).await.unwrap();
        assert_eq!(files(&globbed), ["e.rs", "src/a.rs", "src/gen/c.rs"]);
        let many = search(temp.path(), with(json!({"glob":["src/*.rs","*.md"]}))).await.unwrap();
        assert_eq!(files(&many), ["docs/d.md", "src/a.rs"]);
        let excluded = search(temp.path(), with(json!({"glob":"*.rs","exclude":["gen","e.rs"]})))
            .await
            .unwrap();
        assert_eq!(files(&excluded), ["src/a.rs"]);
        let typed = search(temp.path(), with(json!({"type":"ts"}))).await.unwrap();
        assert_eq!(files(&typed), ["src/b.ts"]);
        let scoped = search(temp.path(), with(json!({"path":"src","glob":"*.rs"}))).await.unwrap();
        assert_eq!(files(&scoped), ["src/a.rs", "src/gen/c.rs"]);
        let single = search(temp.path(), with(json!({"path":"docs/d.md"}))).await.unwrap();
        assert_eq!(files(&single), ["docs/d.md"]);
        let unknown = search(temp.path(), with(json!({"type":"klingon"}))).await.unwrap_err();
        assert!(unknown.to_string().contains("unknown file type"), "{unknown}");
    }

    #[tokio::test]
    async fn respects_gitignore_hidden_files_and_git_directory() {
        let temp = workspace(&[
            (".gitignore", "build/\n"),
            ("build/out.txt", "token\n"),
            (".hidden/h.txt", "token\n"),
            (".git/objects/x", "token\n"),
            ("seen.txt", "token\n"),
        ]);
        let default =
            search(temp.path(), json!({"query":"token","output_mode":"files_with_matches"}))
                .await
                .unwrap();
        assert_eq!(default.output, "seen.txt");
        let hidden = search(
            temp.path(),
            json!({"query":"token","output_mode":"files_with_matches","hidden":true}),
        )
        .await
        .unwrap();
        assert_eq!(hidden.output, ".hidden/h.txt\nseen.txt");
    }

    #[tokio::test]
    async fn context_lines_are_merged_and_separated() {
        let text = (1..=20).map(|line| format!("line {line}\n")).collect::<String>();
        let temp = workspace(&[("a.txt", &text)]);
        let output = search(
            temp.path(),
            json!({"query":"line (3|5|15)$","regex":true,"before":1,"after":2}),
        )
        .await
        .unwrap();
        assert_eq!(
            output.output,
            "a.txt\n2-line 2\n3:line 3\n4-line 4\n5:line 5\n6-line 6\n7-line 7\n--\n14-line 14\n15:line 15\n16-line 16\n17-line 17"
        );
        assert_eq!(output.structured["count"], 3);

        let symmetric =
            search(temp.path(), json!({"query":"line 1$","regex":true,"context":1})).await.unwrap();
        assert_eq!(symmetric.output, "a.txt\n1:line 1\n2-line 2");
    }

    #[tokio::test]
    async fn count_and_files_modes_summarise() {
        let temp = workspace(&[("a.txt", "x\nx\ny\n"), ("b.txt", "x\n"), ("c.txt", "y\n")]);
        let count = search(temp.path(), json!({"query":"x","output_mode":"count"})).await.unwrap();
        assert_eq!(count.output, "a.txt:2\nb.txt:1\n[3 matches in 2 files]");
        assert_eq!(count.structured["count"], 3);
        assert_eq!(count.structured["files"], 2);
        assert!(!count.truncated);
        let files = search(temp.path(), json!({"query":"x","output_mode":"files_with_matches"}))
            .await
            .unwrap();
        assert_eq!(files.output, "a.txt\nb.txt");
        assert_eq!(files.structured["count"], 2);
    }

    #[tokio::test]
    async fn head_limit_truncates_deterministically_with_a_notice() {
        let files: Vec<(String, String)> = (0..600)
            .map(|index| (format!("d{}/f{index:03}.txt", index % 7), "hit\nhit\n".to_owned()))
            .collect();
        let refs: Vec<(&str, &str)> =
            files.iter().map(|(path, text)| (path.as_str(), text.as_str())).collect();
        let temp = workspace(&refs);
        let arguments = json!({"query":"hit","head_limit":5});
        let first = search(temp.path(), arguments.clone()).await.unwrap();
        for _ in 0..5 {
            let again = search(temp.path(), arguments.clone()).await.unwrap();
            assert_eq!(first.output, again.output);
            assert_eq!(first.structured, again.structured);
        }
        assert!(first.truncated);
        assert_eq!(first.structured["count"], 5);
        assert!(
            first.output.starts_with(
                "d0/f000.txt\n1:hit\n2:hit\n\nd0/f007.txt\n1:hit\n2:hit\n\nd0/f014.txt\n1:hit\n["
            ),
            "{}",
            first.output
        );
        assert!(first.output.contains("[showing 5 of "), "{}", first.output);
        assert!(first.output.contains("raise head_limit]"), "{}", first.output);

        let listed = search(
            temp.path(),
            json!({"query":"hit","output_mode":"files_with_matches","max_results":3}),
        )
        .await
        .unwrap();
        assert!(listed.output.starts_with("d0/f000.txt\nd0/f007.txt\nd0/f014.txt\n[showing 3 of "));
        assert!(listed.truncated);
    }

    #[tokio::test]
    async fn multiline_patterns_span_lines() {
        let temp = workspace(&[(
            "a.rs",
            "struct A {\n    x: u8,\n}\n\nfn other() {}\n\nstruct B {\n    y: u8,\n}\n",
        )]);
        let output = search(
            temp.path(),
            json!({"query":r"struct \w+ \{.*?\}","regex":true,"multiline":true}),
        )
        .await
        .unwrap();
        assert_eq!(
            output.output,
            "a.rs\n1:struct A {\n2:    x: u8,\n3:}\n--\n7:struct B {\n8:    y: u8,\n9:}"
        );
        assert_eq!(output.structured["count"], 2);

        let single_line =
            search(temp.path(), json!({"query":r"struct \w+ \{.*?\}","regex":true})).await.unwrap();
        assert!(single_line.output.starts_with("No matches for regex"), "{}", single_line.output);
    }

    #[tokio::test]
    async fn long_lines_show_a_window_around_the_match() {
        let line = format!("{}needle{}", "a".repeat(3000), "b".repeat(3000));
        let temp = workspace(&[("min.js", &line)]);
        let output = search(temp.path(), json!({"query":"needle"})).await.unwrap();
        assert!(output.output.contains("needle"));
        assert!(output.output.len() < 500, "{}", output.output.len());
        assert!(output.output.starts_with("min.js\n1:…a"));
        assert!(output.output.ends_with("b…"));
    }

    #[tokio::test]
    async fn no_matches_explain_what_was_searched() {
        let temp = workspace(&[("a.txt", "lowercase only\n")]);
        let output = search(temp.path(), json!({"query":"Lowercase|x","glob":"*.txt","path":"."}))
            .await
            .unwrap();
        assert_eq!(
            output.output,
            "No matches for text \"Lowercase|x\". Note: the search was case-sensitive because the query has an uppercase letter (pass case_sensitive=false to relax); glob/exclude/type filters were applied; the query was treated as literal text (pass regex=true for a pattern)."
        );
        assert!(!output.truncated);
        assert_eq!(output.structured["count"], 0);
    }

    #[tokio::test]
    async fn invalid_utf8_bom_and_binary_files_are_handled() {
        let temp = workspace(&[]);
        std::fs::write(temp.path().join("latin1.txt"), b"caf\xe9 needle\n").unwrap();
        std::fs::write(temp.path().join("bom.txt"), b"\xEF\xBB\xBFneedle first\n").unwrap();
        std::fs::write(temp.path().join("blob.bin"), b"\0\0needle\0").unwrap();
        let output =
            search(temp.path(), json!({"query":"^needle|caf","regex":true})).await.unwrap();
        assert_eq!(output.output, "bom.txt\n1:needle first\n\nlatin1.txt\n1:caf\u{fffd} needle");
    }

    #[tokio::test]
    async fn missing_paths_escapes_and_bad_limits_are_rejected() {
        let temp = workspace(&[("a.txt", "x")]);
        let missing = search(temp.path(), json!({"query":"x","path":"nope"})).await.unwrap_err();
        assert!(missing.to_string().starts_with("I/O failed for nope:"), "{missing}");
        let outside = search(temp.path(), json!({"query":"x","path":"../.."})).await.unwrap_err();
        assert!(matches!(outside, ToolError::OutsideWorkspace(_)));
        let zero = search(temp.path(), json!({"query":"x","head_limit":0})).await.unwrap_err();
        assert!(zero.to_string().contains("head_limit must be at least 1"));
        let empty = search(temp.path(), json!({"query":""})).await.unwrap_err();
        assert!(empty.to_string().contains("query must not be empty"));
        let unknown = search(temp.path(), json!({"query":"x","mode":"content"})).await.unwrap_err();
        assert!(unknown.to_string().contains("unknown field"), "{unknown}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn symlinks_out_of_the_workspace_are_not_searched() {
        let temp = workspace(&[("in.txt", "token\n")]);
        let outside = workspace(&[("secret.txt", "token\n")]);
        std::os::unix::fs::symlink(outside.path(), temp.path().join("dir_link")).unwrap();
        std::os::unix::fs::symlink(
            outside.path().join("secret.txt"),
            temp.path().join("file_link"),
        )
        .unwrap();
        let output = search(temp.path(), json!({"query":"token"})).await.unwrap();
        assert_eq!(output.output, "in.txt\n1:token");
        let direct =
            search(temp.path(), json!({"query":"token","path":"file_link"})).await.unwrap_err();
        assert!(matches!(direct, ToolError::OutsideWorkspace(_)));
    }

    #[tokio::test]
    async fn output_respects_every_byte_budget() {
        let text = "🦀 needle é界\n".repeat(40);
        let temp = workspace(&[("a.txt", &text), ("b.txt", &text)]);
        let mut context = ToolContext::new(Workspace::new(temp.path()).unwrap());
        for budget in (0..200).chain([640, 700]) {
            context.max_output_bytes = budget;
            let output = SearchContent
                .execute(json!({"query":"needle","context":1}), &context)
                .await
                .unwrap();
            assert!(output.output.len() <= budget, "{budget}: {}", output.output.len());
            assert!(output.truncated, "{budget}");
        }
        context.max_output_bytes = 700;
        let output = SearchContent.execute(json!({"query":"needle"}), &context).await.unwrap();
        let footer = output.output.lines().last().unwrap();
        assert!(footer.starts_with("[showing "), "{footer}");
        assert!(footer.contains(" of 80 matches;"), "{footer}");
        let shown = output.output.lines().filter(|line| line.contains(":🦀 needle")).count();
        assert_eq!(output.structured["count"], shown);
    }

    #[tokio::test]
    async fn cancellation_is_observed() {
        let temp = workspace(&[("a.txt", "x")]);
        let context = ToolContext::new(Workspace::new(temp.path()).unwrap());
        context.cancellation.cancel();
        let error = SearchContent.execute(json!({"query":"x"}), &context).await.unwrap_err();
        assert!(matches!(error, ToolError::Cancelled));
    }

    #[test]
    fn context_windows_never_duplicate_or_reorder_lines() {
        // Property: for any set of matching lines and context sizes, emitted line numbers are
        // strictly increasing, every match appears exactly once, and gaps are flagged exactly
        // where lines were skipped.
        let text = (1..=40).map(|line| format!("l{line}\n")).collect::<String>();
        let match_sets: [&[usize]; 6] =
            [&[1], &[40], &[1, 2, 3], &[5, 9, 30], &[10, 12, 14, 16], &[1, 20, 40]];
        for wanted in match_sets {
            let pattern = format!(
                "^l({})$",
                wanted.iter().map(usize::to_string).collect::<Vec<_>>().join("|")
            );
            for before in 0..4 {
                for after in 0..4 {
                    let hits =
                        search_text(&text, &plan(&pattern, Mode::Content, false, before, after))
                            .unwrap();
                    let shape = shape(&hits);
                    assert!(shape.windows(2).all(|pair| pair[0].0 < pair[1].0), "{shape:?}");
                    let matched: Vec<usize> =
                        shape.iter().filter(|entry| entry.1).map(|entry| entry.0).collect();
                    assert_eq!(matched, wanted);
                    assert_eq!(hits.matches, wanted.len());
                    for pair in shape.windows(2) {
                        let skipped = pair[1].0 > pair[0].0 + 1;
                        assert_eq!(pair[1].2, skipped && before + after > 0, "{shape:?}");
                    }
                    assert!(!shape[0].2);
                    for (line, is_match, _) in &shape {
                        let near =
                            wanted.iter().any(|m| *line + before >= *m && *line <= *m + after);
                        assert!(*is_match || near, "{line} not near a match: {shape:?}");
                    }
                }
            }
        }
    }

    #[test]
    fn per_file_cap_bounds_recorded_matches() {
        let text = "hit\n".repeat(10_000);
        let mut plan = plan("hit", Mode::Content, false, 0, 0);
        plan.per_file_cap = 7;
        let hits = search_text(&text, &plan).unwrap();
        assert_eq!(hits.recorded, 7);
        assert_eq!(hits.entries.len(), 7);
        let counted = search_text(&text, &self::plan("hit", Mode::Count, false, 0, 0)).unwrap();
        assert_eq!(counted.matches, 10_000);
        assert!(counted.entries.is_empty());
    }

    #[test]
    fn very_long_multiline_matches_are_abbreviated() {
        let text = format!("begin\n{}end\n", "middle\n".repeat(100));
        let hits = search_text(&text, &plan("begin.*end", Mode::Content, true, 0, 0)).unwrap();
        assert_eq!(hits.matches, 1);
        assert_eq!(hits.entries.len(), MAX_LINES_PER_MATCH + 1);
        assert_eq!(hits.entries.last().unwrap().text, "… [match continues for 72 more lines]");
    }
}
