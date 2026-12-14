//! `glob`: find files by name pattern, plus the ignore-aware parallel walker shared with
//! `search_content` and `list_files`.

use std::{
    path::{Path, PathBuf},
    sync::{
        Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::SystemTime,
};

use async_trait::async_trait;
use harness_core::ToolSpec;
use ignore::{
    WalkBuilder, WalkState,
    gitignore::{Gitignore, GitignoreBuilder},
    types::{Types, TypesBuilder},
};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use crate::{
    Tool, ToolContext, ToolError, ToolOutput,
    tool::arguments,
    truncate::{format_count, truncate_head},
};

/// Most files a single walk will collect before giving up on the rest.
pub(crate) const MAX_WALK_FILES: usize = 200_000;
/// Output bytes held back for the summary footer when the budget can afford it.
const FOOTER_RESERVE: usize = 160;
const DEFAULT_LIMIT: usize = 200;
const MAX_LIMIT: usize = 2000;

/// Find files by glob pattern, newest first.
pub struct Glob;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Args {
    pattern: String,
    path: Option<String>,
    limit: Option<usize>,
    #[serde(default)]
    hidden: bool,
}

/// Include/exclude globs and an optional file-type selection.
///
/// Globs use gitignore syntax and are matched against paths relative to the walk's start
/// directory: `*.rs` matches at any depth, `src/*.rs` is anchored, `**` spans directories, and
/// a bare directory name matches everything beneath it.
#[derive(Debug)]
pub(crate) struct FileFilter {
    base: PathBuf,
    include: Option<Gitignore>,
    exclude: Option<Gitignore>,
    types: Option<Types>,
}

impl FileFilter {
    pub(crate) fn new(
        base: &Path,
        include: &[String],
        exclude: &[String],
        file_type: Option<&str>,
        tool: &str,
    ) -> Result<Self, ToolError> {
        Ok(Self {
            base: base.to_path_buf(),
            include: glob_set(base, include, tool)?,
            exclude: glob_set(base, exclude, tool)?,
            types: file_type.map(|name| file_types(name, tool)).transpose()?,
        })
    }

    pub(crate) fn matches(&self, path: &Path) -> bool {
        if let Some(types) = &self.types {
            if !types.matched(path, false).is_whitelist() {
                return false;
            }
        }
        if self.include.is_none() && self.exclude.is_none() {
            return true;
        }
        let Ok(relative) = path.strip_prefix(&self.base) else { return false };
        let hit = |set: &Gitignore| set.matched_path_or_any_parents(relative, false).is_ignore();
        self.include.as_ref().is_none_or(hit) && !self.exclude.as_ref().is_some_and(hit)
    }
}

fn glob_set(base: &Path, patterns: &[String], tool: &str) -> Result<Option<Gitignore>, ToolError> {
    if patterns.is_empty() {
        return Ok(None);
    }
    let mut builder = GitignoreBuilder::new(base);
    for pattern in patterns {
        let trimmed = pattern.trim();
        if trimmed.is_empty() {
            return Err(ToolError::invalid(tool, "glob patterns must not be empty"));
        }
        // A leading "./" is how models often spell "relative to here"; gitignore has no such form.
        let normalized = trimmed.strip_prefix("./").unwrap_or(trimmed);
        // "!" and "#" are gitignore syntax, not part of a file-name pattern.
        let escaped = match normalized.chars().next() {
            Some('!' | '#') => format!("\\{normalized}"),
            _ => normalized.to_owned(),
        };
        builder.add_line(None, &escaped).map_err(|error| {
            ToolError::invalid(tool, format!("invalid glob {pattern:?}: {error}"))
        })?;
    }
    builder
        .build()
        .map(Some)
        .map_err(|error| ToolError::invalid(tool, format!("invalid glob: {error}")))
}

fn file_types(name: &str, tool: &str) -> Result<Types, ToolError> {
    let mut builder = TypesBuilder::new();
    builder.add_defaults();
    let wanted = name.trim().trim_start_matches('.').to_lowercase();
    let definitions = builder.definitions();
    let resolved = if definitions.iter().any(|definition| definition.name() == wanted) {
        wanted.clone()
    } else {
        // Accept an extension ("rs", "tsx") where ripgrep expects a type name ("rust", "ts").
        let extension_glob = format!("*.{wanted}");
        definitions
            .iter()
            .filter(|definition| definition.globs().contains(&extension_glob))
            .min_by_key(|definition| definition.globs().len())
            .map(|definition| definition.name().to_owned())
            .ok_or_else(|| {
                ToolError::invalid(
                    tool,
                    format!(
                        "unknown file type {name:?}; use a ripgrep type such as rust, py, js, ts, go, java, c, cpp, md, json, yaml, toml, html, css, sh, or filter with glob instead"
                    ),
                )
            })?
    };
    builder.select(&resolved);
    builder.build().map_err(|error| ToolError::invalid(tool, error))
}

/// What to walk.
#[derive(Clone, Debug)]
pub(crate) struct WalkOptions {
    /// Directory (or single file) to start from.
    pub start: PathBuf,
    /// Workspace root; returned paths are relative to it.
    pub root: PathBuf,
    /// Include dot-files and dot-directories (`.git` is always skipped).
    pub hidden: bool,
    pub max_depth: Option<usize>,
    pub max_files: usize,
    /// Record modification times (costs one `stat` per file).
    pub modified: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct WalkedFile {
    pub path: PathBuf,
    /// Workspace-relative path with `/` separators.
    pub relative: String,
    pub modified: Option<SystemTime>,
}

#[derive(Debug, Default)]
pub(crate) struct Walked {
    pub files: Vec<WalkedFile>,
    /// The walk stopped at `max_files`; more matching files exist.
    pub capped: bool,
}

/// Walk `options.start` in parallel, honouring `.gitignore`, `.ignore` and git excludes.
///
/// Blocking: call from `spawn_blocking`. The result order is unspecified; callers sort.
pub(crate) fn walk_files(
    options: &WalkOptions,
    filter: &FileFilter,
    cancellation: &CancellationToken,
) -> Walked {
    let collected: Mutex<Vec<WalkedFile>> = Mutex::new(Vec::new());
    let count = AtomicUsize::new(0);
    let capped = AtomicBool::new(false);
    WalkBuilder::new(&options.start)
        .hidden(!options.hidden)
        .git_ignore(true)
        .git_global(true)
        .git_exclude(true)
        .require_git(false)
        .follow_links(false)
        .max_depth(options.max_depth)
        .filter_entry(|entry| entry.file_name() != ".git")
        .build_parallel()
        .run(|| {
            let mut buffer = Buffer { local: Vec::new(), collected: &collected };
            let (count, capped) = (&count, &capped);
            Box::new(move |entry| {
                if cancellation.is_cancelled() || capped.load(Ordering::Relaxed) {
                    return WalkState::Quit;
                }
                let Ok(entry) = entry else { return WalkState::Continue };
                if !entry.file_type().is_some_and(|kind| kind.is_file()) {
                    return WalkState::Continue;
                }
                if !filter.matches(entry.path()) {
                    return WalkState::Continue;
                }
                if count.fetch_add(1, Ordering::Relaxed) >= options.max_files {
                    capped.store(true, Ordering::Relaxed);
                    return WalkState::Quit;
                }
                let relative = entry.path().strip_prefix(&options.root).unwrap_or(entry.path());
                buffer.local.push(WalkedFile {
                    relative: relative_display(relative),
                    modified: options
                        .modified
                        .then(|| entry.metadata().ok().and_then(|meta| meta.modified().ok()))
                        .flatten(),
                    path: entry.into_path(),
                });
                if buffer.local.len() >= 256 {
                    buffer.flush();
                }
                WalkState::Continue
            })
        });
    let files = collected.into_inner().unwrap_or_else(std::sync::PoisonError::into_inner);
    Walked { files, capped: capped.load(Ordering::Relaxed) }
}

/// Per-thread batch of results, merged into the shared list in bulk and when the thread's
/// visitor is dropped at the end of the walk.
struct Buffer<'a> {
    local: Vec<WalkedFile>,
    collected: &'a Mutex<Vec<WalkedFile>>,
}

impl Buffer<'_> {
    fn flush(&mut self) {
        if !self.local.is_empty() {
            self.collected
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .append(&mut self.local);
        }
    }
}

impl Drop for Buffer<'_> {
    fn drop(&mut self) {
        self.flush();
    }
}

/// Display a relative path with forward slashes on every platform.
pub(crate) fn relative_display(path: &Path) -> String {
    let text = path.display().to_string();
    if std::path::MAIN_SEPARATOR == '/' {
        text
    } else {
        text.replace(std::path::MAIN_SEPARATOR, "/")
    }
}

/// Join as many `lines` as fit `max_bytes`, then append the footer produced for the number
/// shown. Returns the text, the number of lines shown, and whether anything was cut.
pub(crate) fn render_lines(
    lines: &[String],
    max_bytes: usize,
    footer: impl Fn(usize) -> Option<String>,
) -> (String, usize, bool) {
    let budget =
        if max_bytes >= FOOTER_RESERVE * 4 { max_bytes - FOOTER_RESERVE } else { max_bytes };
    let mut text = String::new();
    let mut shown = 0;
    for line in lines {
        let separator = usize::from(!text.is_empty());
        if text.len() + separator + line.len() > budget {
            break;
        }
        if separator == 1 {
            text.push('\n');
        }
        text.push_str(line);
        shown += 1;
    }
    if let Some(footer) = footer(shown) {
        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str(&footer);
    }
    let clamped = truncate_head(&text, max_bytes);
    (clamped.text, shown, shown < lines.len() || clamped.truncated)
}

/// Run a blocking walk off the async runtime.
pub(crate) async fn walk_files_async(
    options: WalkOptions,
    filter: FileFilter,
    cancellation: &CancellationToken,
) -> Result<Walked, ToolError> {
    let token = cancellation.clone();
    let walked = tokio::task::spawn_blocking(move || walk_files(&options, &filter, &token))
        .await
        .map_err(|error| ToolError::Denied(format!("file walk task failed: {error}")))?;
    if cancellation.is_cancelled() {
        return Err(ToolError::Cancelled);
    }
    Ok(walked)
}

#[async_trait]
impl Tool for Glob {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "glob".into(),
            description: "Find files by name pattern, fast, in any size of repository. \
Returns workspace-relative paths sorted by modification time, newest first. \
Patterns use gitignore syntax relative to `path`: `*.rs` matches at any depth, `src/**/*.test.ts` and `docs/*.md` are anchored, `*.{ts,tsx}` matches alternatives. \
Respects .gitignore; dot-files are skipped unless the pattern names one or hidden=true. \
Use search_content to search file contents instead.".into(),
            input_schema: json!({
                "type": "object",
                "additionalProperties": false,
                "required": ["pattern"],
                "properties": {
                    "pattern": { "type": "string", "minLength": 1, "description": "Glob such as `**/*.rs`, `src/**/mod.rs` or `*.{json,toml}`" },
                    "path": { "type": "string", "description": "Workspace-relative directory to search in; defaults to the workspace root" },
                    "limit": { "type": "integer", "minimum": 1, "maximum": MAX_LIMIT, "default": DEFAULT_LIMIT, "description": "Maximum number of paths to return" },
                    "hidden": { "type": "boolean", "default": false, "description": "Also match dot-files and files inside dot-directories" }
                }
            }),
        }
    }

    async fn execute(&self, value: Value, context: &ToolContext) -> Result<ToolOutput, ToolError> {
        let args: Args = arguments(value, "glob")?;
        if args.limit == Some(0) {
            return Err(ToolError::invalid("glob", "limit must be at least 1"));
        }
        let limit = args.limit.unwrap_or(DEFAULT_LIMIT).min(MAX_LIMIT);
        let start = context.workspace.resolve(args.path.as_deref().unwrap_or(""))?;
        let display_start = context.workspace.display_path(&start);
        match tokio::fs::metadata(&start).await {
            Ok(metadata) if metadata.is_dir() => {}
            Ok(_) => {
                return Err(ToolError::invalid(
                    "glob",
                    format!("path {display_start:?} is a file; pass a directory to search in"),
                ));
            }
            Err(error) => return Err(ToolError::io(&display_start, error)),
        }
        let filter =
            FileFilter::new(&start, std::slice::from_ref(&args.pattern), &[], None, "glob")?;
        let names_hidden = args
            .pattern
            .split('/')
            .any(|part| part.starts_with('.') && part != "." && part != "..");
        let options = WalkOptions {
            start,
            root: context.workspace.root().to_path_buf(),
            hidden: args.hidden || names_hidden,
            max_depth: None,
            max_files: MAX_WALK_FILES,
            modified: true,
        };
        let mut walked = walk_files_async(options, filter, &context.cancellation).await?;
        walked.files.sort_unstable_by(|left, right| {
            right.modified.cmp(&left.modified).then_with(|| left.relative.cmp(&right.relative))
        });

        let total = walked.files.len();
        let location = if display_start.is_empty() {
            String::new()
        } else {
            format!(" under {display_start}")
        };
        if total == 0 {
            let message = format!(
                "No files match {:?}{location}. Patterns are relative to the search path; try `**/` prefixes or a broader pattern.",
                args.pattern
            );
            return Ok(ToolOutput::text(truncate_head(&message, context.max_output_bytes).text)
                .with_structured(json!({"count": 0, "total": 0, "truncated": false})));
        }
        let paths: Vec<String> =
            walked.files.into_iter().take(limit).map(|file| file.relative).collect();
        let capped = walked.capped;
        let (output, shown, cut) = render_lines(&paths, context.max_output_bytes, |shown| {
            (shown < total || capped).then(|| {
                format!(
                    "[showing {} of {}{} matches, newest first; narrow the pattern or raise limit]",
                    format_count(shown),
                    format_count(total),
                    if capped { "+" } else { "" }
                )
            })
        });
        let truncated = cut || shown < total || capped;
        Ok(ToolOutput::text(output)
            .with_structured(json!({"count": shown, "total": total, "truncated": truncated}))
            .truncated(truncated))
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use tempfile::{TempDir, tempdir};

    use super::*;
    use crate::Workspace;

    fn workspace(files: &[&str]) -> TempDir {
        let temp = tempdir().unwrap();
        for file in files {
            let path = temp.path().join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "content").unwrap();
        }
        temp
    }

    fn set_age(root: &Path, file: &str, seconds_ago: u64) {
        // A fixed reference keeps files given the same age exactly tied.
        let time = SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000 - seconds_ago);
        std::fs::File::options()
            .write(true)
            .open(root.join(file))
            .unwrap()
            .set_modified(time)
            .unwrap();
    }

    async fn glob(root: &Path, arguments: Value) -> Result<ToolOutput, ToolError> {
        Glob.execute(arguments, &ToolContext::new(Workspace::new(root).unwrap())).await
    }

    fn matched(output: &ToolOutput) -> Vec<&str> {
        let mut lines: Vec<&str> =
            output.output.lines().filter(|line| !line.starts_with('[')).collect();
        lines.sort_unstable();
        lines
    }

    #[tokio::test]
    async fn recursive_patterns_match_at_any_depth() {
        let temp = workspace(&["a.rs", "src/b.rs", "src/deep/c.rs", "src/d.txt", "README.md"]);
        let output = glob(temp.path(), json!({"pattern":"**/*.rs"})).await.unwrap();
        assert_eq!(matched(&output), ["a.rs", "src/b.rs", "src/deep/c.rs"]);
        assert_eq!(output.structured, json!({"count":3,"total":3,"truncated":false}));

        let bare = glob(temp.path(), json!({"pattern":"*.rs"})).await.unwrap();
        assert_eq!(matched(&bare), ["a.rs", "src/b.rs", "src/deep/c.rs"]);
    }

    #[tokio::test]
    async fn anchored_patterns_alternatives_and_exact_names_work() {
        let temp = workspace(&[
            "src/a.ts",
            "src/b.tsx",
            "src/c.js",
            "src/nested/d.ts",
            "lib/e.ts",
            "Cargo.toml",
            "crates/x/Cargo.toml",
        ]);
        let anchored = glob(temp.path(), json!({"pattern":"src/*.ts"})).await.unwrap();
        assert_eq!(matched(&anchored), ["src/a.ts"]);
        let alternatives = glob(temp.path(), json!({"pattern":"src/**/*.{ts,tsx}"})).await.unwrap();
        assert_eq!(matched(&alternatives), ["src/a.ts", "src/b.tsx", "src/nested/d.ts"]);
        let named = glob(temp.path(), json!({"pattern":"Cargo.toml"})).await.unwrap();
        assert_eq!(matched(&named), ["Cargo.toml", "crates/x/Cargo.toml"]);
        let dotted = glob(temp.path(), json!({"pattern":"./src/*.js"})).await.unwrap();
        assert_eq!(matched(&dotted), ["src/c.js"]);
    }

    #[tokio::test]
    async fn patterns_are_relative_to_the_search_path_and_outputs_to_the_workspace() {
        let temp = workspace(&["src/a.rs", "src/sub/b.rs", "other/a.rs"]);
        let output = glob(temp.path(), json!({"pattern":"*.rs","path":"src"})).await.unwrap();
        assert_eq!(matched(&output), ["src/a.rs", "src/sub/b.rs"]);
        let anchored = glob(temp.path(), json!({"pattern":"sub/*.rs","path":"src"})).await.unwrap();
        assert_eq!(matched(&anchored), ["src/sub/b.rs"]);
    }

    #[tokio::test]
    async fn results_are_sorted_newest_first_then_by_path() {
        let temp = workspace(&["old.rs", "new.rs", "mid_b.rs", "mid_a.rs"]);
        set_age(temp.path(), "old.rs", 3000);
        set_age(temp.path(), "mid_a.rs", 2000);
        set_age(temp.path(), "mid_b.rs", 2000);
        set_age(temp.path(), "new.rs", 10);
        let output = glob(temp.path(), json!({"pattern":"*.rs"})).await.unwrap();
        assert_eq!(output.output, "new.rs\nmid_a.rs\nmid_b.rs\nold.rs");

        let limited = glob(temp.path(), json!({"pattern":"*.rs","limit":2})).await.unwrap();
        assert_eq!(
            limited.output,
            "new.rs\nmid_a.rs\n[showing 2 of 4 matches, newest first; narrow the pattern or raise limit]"
        );
        assert!(limited.truncated);
        assert_eq!(limited.structured, json!({"count":2,"total":4,"truncated":true}));
    }

    #[tokio::test]
    async fn respects_gitignore_and_skips_hidden_files_by_default() {
        let temp = workspace(&[
            ".gitignore",
            "kept.log",
            "target/build.log",
            ".github/workflows/ci.yml",
            ".git/config.yml",
            "docs/site.yml",
            ".env.log",
        ]);
        std::fs::write(temp.path().join(".gitignore"), "target/\n").unwrap();
        let logs = glob(temp.path(), json!({"pattern":"*.log"})).await.unwrap();
        assert_eq!(matched(&logs), ["kept.log"]);
        let hidden = glob(temp.path(), json!({"pattern":"*.log","hidden":true})).await.unwrap();
        assert_eq!(matched(&hidden), [".env.log", "kept.log"]);
        // Naming a dot-directory opts into hidden files, but never into `.git`.
        let workflows = glob(temp.path(), json!({"pattern":".github/**/*.yml"})).await.unwrap();
        assert_eq!(matched(&workflows), [".github/workflows/ci.yml"]);
        let all_yaml = glob(temp.path(), json!({"pattern":"*.yml","hidden":true})).await.unwrap();
        assert_eq!(matched(&all_yaml), [".github/workflows/ci.yml", "docs/site.yml"]);
    }

    #[tokio::test]
    async fn no_matches_and_bad_arguments_are_explained() {
        let temp = workspace(&["a.rs"]);
        let none = glob(temp.path(), json!({"pattern":"*.py"})).await.unwrap();
        assert!(none.output.starts_with("No files match \"*.py\"."), "{}", none.output);
        assert_eq!(none.structured["count"], 0);
        let file = glob(temp.path(), json!({"pattern":"*","path":"a.rs"})).await.unwrap_err();
        assert!(file.to_string().contains("is a file; pass a directory"), "{file}");
        let missing = glob(temp.path(), json!({"pattern":"*","path":"nope"})).await.unwrap_err();
        assert!(missing.to_string().starts_with("I/O failed for nope:"), "{missing}");
        let outside = glob(temp.path(), json!({"pattern":"*","path":"../"})).await.unwrap_err();
        assert!(matches!(outside, ToolError::OutsideWorkspace(_)));
        let zero = glob(temp.path(), json!({"pattern":"*","limit":0})).await.unwrap_err();
        assert!(zero.to_string().contains("limit must be at least 1"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn symlinked_directories_are_not_followed_out_of_the_workspace() {
        let temp = workspace(&["inside.txt"]);
        let outside = workspace(&["secret.txt"]);
        std::os::unix::fs::symlink(outside.path(), temp.path().join("escape")).unwrap();
        let output = glob(temp.path(), json!({"pattern":"*.txt"})).await.unwrap();
        assert_eq!(matched(&output), ["inside.txt"]);
    }

    #[tokio::test]
    async fn output_is_bounded_by_the_byte_budget() {
        let files: Vec<String> = (0..300).map(|index| format!("dir/file_{index:03}.txt")).collect();
        let refs: Vec<&str> = files.iter().map(String::as_str).collect();
        let temp = workspace(&refs);
        let mut context = ToolContext::new(Workspace::new(temp.path()).unwrap());
        for budget in [0, 1, 17, 64, 700] {
            context.max_output_bytes = budget;
            let output = Glob.execute(json!({"pattern":"*.txt"}), &context).await.unwrap();
            assert!(output.output.len() <= budget, "{budget}: {}", output.output.len());
            assert!(output.truncated);
        }
        context.max_output_bytes = 700;
        let output = Glob.execute(json!({"pattern":"*.txt"}), &context).await.unwrap();
        assert!(
            output
                .output
                .ends_with("of 300 matches, newest first; narrow the pattern or raise limit]")
        );
        assert!(output.output.lines().all(|line| line.starts_with('[') || line.len() == 16));
    }

    #[tokio::test]
    async fn the_walk_cap_is_reported() {
        let temp = workspace(&["a.txt", "b.txt", "c.txt", "d.txt"]);
        let filter = FileFilter::new(temp.path(), &[], &[], None, "glob").unwrap();
        let options = WalkOptions {
            start: temp.path().to_path_buf(),
            root: temp.path().to_path_buf(),
            hidden: false,
            max_depth: None,
            max_files: 2,
            modified: false,
        };
        let walked = walk_files(&options, &filter, &CancellationToken::new());
        assert!(walked.capped);
        assert!(walked.files.len() <= 2);
    }

    #[tokio::test]
    async fn cancellation_stops_the_walk() {
        let temp = workspace(&["a.txt"]);
        let context = ToolContext::new(Workspace::new(temp.path()).unwrap());
        context.cancellation.cancel();
        let error = Glob.execute(json!({"pattern":"*"}), &context).await.unwrap_err();
        assert!(matches!(error, ToolError::Cancelled));
    }

    #[test]
    fn filters_combine_includes_excludes_and_types() {
        let base = Path::new("/repo");
        let filter = FileFilter::new(
            base,
            &["src/**".to_owned()],
            &["*.generated.rs".to_owned(), "vendor".to_owned()],
            Some("rust"),
            "search_content",
        )
        .unwrap();
        assert!(filter.matches(Path::new("/repo/src/lib.rs")));
        assert!(!filter.matches(Path::new("/repo/src/api.generated.rs")));
        assert!(!filter.matches(Path::new("/repo/src/vendor/dep.rs")));
        assert!(!filter.matches(Path::new("/repo/src/notes.md")));
        assert!(!filter.matches(Path::new("/repo/tests/lib.rs")));
        assert!(!filter.matches(Path::new("/elsewhere/src/lib.rs")));
    }

    #[test]
    fn file_types_accept_ripgrep_names_and_extensions() {
        for (name, path, expected) in [
            ("rust", "a.rs", true),
            ("rs", "a.rs", true),
            (".py", "a.py", true),
            ("py", "a.rs", false),
            ("ts", "a.ts", true),
            ("tsx", "a.tsx", true),
            ("md", "README.md", true),
            ("JSON", "a.json", true),
        ] {
            let types = file_types(name, "search_content").unwrap();
            assert_eq!(
                types.matched(Path::new(path), false).is_whitelist(),
                expected,
                "{name} {path}"
            );
        }
        let error = file_types("klingon", "search_content").unwrap_err().to_string();
        assert!(error.contains("unknown file type \"klingon\""), "{error}");
    }

    #[test]
    fn literal_bang_and_hash_patterns_are_not_gitignore_syntax() {
        let filter = FileFilter::new(
            Path::new("/r"),
            &["#notes#".to_owned()],
            &["!important".to_owned()],
            None,
            "glob",
        )
        .unwrap();
        assert!(filter.matches(Path::new("/r/#notes#")));
        assert!(!filter.matches(Path::new("/r/other")));
        let excluded =
            FileFilter::new(Path::new("/r"), &[], &["!important".to_owned()], None, "glob")
                .unwrap();
        assert!(!excluded.matches(Path::new("/r/!important")));
        assert!(excluded.matches(Path::new("/r/important")));
    }

    #[test]
    fn rendering_keeps_whole_lines_and_always_fits() {
        let lines: Vec<String> = (0..100).map(|index| format!("path/number/{index}")).collect();
        for budget in 0..900 {
            let (text, shown, cut) =
                render_lines(&lines, budget, |shown| Some(format!("[{shown} shown]")));
            assert!(text.len() <= budget, "{budget}");
            assert!(shown <= lines.len());
            assert!(cut || shown == lines.len());
        }
        let (text, shown, cut) = render_lines(&lines, 1 << 20, |_| None);
        assert_eq!((shown, cut), (100, false));
        assert_eq!(text, lines.join("\n"));
    }
}
