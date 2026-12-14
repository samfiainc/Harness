//! Structured Git tools: history, inspection, branches and path-scoped commits.
//!
//! Every tool goes through [`git_capture`](crate::git::git_capture), so Git never prompts
//! or pages and its output is bounded. Model-supplied values can never become options:
//! paths are resolved inside the workspace and passed after `--`, and revisions are
//! validated and, where Git supports it, passed after `--end-of-options`.

use async_trait::async_trait;
use harness_core::ToolSpec;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{
    Tool, ToolContext, ToolError, ToolOutput,
    fs::truncate_utf8,
    git::{git_capture, git_checked, workspace_path},
    tool::arguments,
};

/// Longest accepted revision expression, in bytes.
const MAX_REVISION_BYTES: usize = 256;
/// Separates fields within one record of machine-readable Git output.
const FIELD: char = '\u{1f}';

/// Reject revision expressions that Git could read as an option or that hide characters.
///
/// Revisions are additionally passed after `--end-of-options` where Git supports it; this
/// check is what protects the commands that do not.
fn validate_revision<'a>(tool: &str, revision: &'a str) -> Result<&'a str, ToolError> {
    let problem = if revision.is_empty() {
        Some("must not be empty")
    } else if revision.len() > MAX_REVISION_BYTES {
        Some("is too long")
    } else if revision.starts_with('-') {
        Some("must not start with '-'")
    } else if revision.chars().any(|character| character.is_whitespace() || character.is_control())
    {
        Some("must not contain whitespace or control characters")
    } else {
        None
    };
    match problem {
        Some(problem) => Err(ToolError::invalid(tool, format!("revision {revision:?} {problem}"))),
        None => Ok(revision),
    }
}

// ---------------------------------------------------------------------------
// git_log
// ---------------------------------------------------------------------------

/// Default number of commits `git_log` returns.
const DEFAULT_LOG_COUNT: usize = 20;
/// Most commits `git_log` returns in one call.
const MAX_LOG_COUNT: usize = 200;
/// Raw bytes read from `git log`; far above what `MAX_LOG_COUNT` records need.
const LOG_CAPTURE_BYTES: usize = 1024 * 1024;

/// Lists commits as structured records.
pub struct GitLog;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct LogArgs {
    max_count: Option<usize>,
    #[serde(default)]
    skip: usize,
    rev: Option<String>,
    path: Option<String>,
}

/// One commit as reported by `git_log`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
struct LogEntry {
    hash: String,
    short_hash: String,
    author_name: String,
    author_email: String,
    /// Author date, ISO 8601 with offset.
    date: String,
    parents: Vec<String>,
    /// Branches and tags pointing at this commit.
    refs: Vec<String>,
    subject: String,
}

fn parse_log(output: &str) -> Vec<LogEntry> {
    output
        .split('\0')
        .filter_map(|record| {
            let mut fields = record.trim_start_matches('\n').splitn(8, FIELD);
            let mut next = || fields.next().map(str::to_owned);
            let entry = LogEntry {
                hash: next()?,
                short_hash: next()?,
                author_name: next()?,
                author_email: next()?,
                date: next()?,
                parents: next()?.split_whitespace().map(str::to_owned).collect(),
                refs: next()?
                    .split(", ")
                    .filter(|name| !name.is_empty())
                    .map(str::to_owned)
                    .collect(),
                subject: next()?,
            };
            Some(entry)
        })
        .collect()
}

#[async_trait]
impl Tool for GitLog {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "git_log".into(),
            description: "List commits, newest first, as one line each (short hash, date, author, subject) plus structured records. Optionally limit to a revision or range (main..feature) and to a file or directory. Returns 20 commits by default; page with skip.".into(),
            input_schema: json!({
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "max_count": { "type": "integer", "minimum": 1, "maximum": MAX_LOG_COUNT, "default": DEFAULT_LOG_COUNT, "description": "Number of commits to return" },
                    "skip": { "type": "integer", "minimum": 0, "default": 0, "description": "Commits to skip before the first one returned" },
                    "rev": { "type": "string", "description": "Revision or range to list, e.g. a branch, tag, hash or main..feature; defaults to HEAD" },
                    "path": { "type": "string", "description": "Workspace-relative file or directory; only commits touching it are listed" }
                }
            }),
        }
    }

    async fn execute(&self, value: Value, context: &ToolContext) -> Result<ToolOutput, ToolError> {
        let args: LogArgs = arguments(value, "git_log")?;
        let max_count = args.max_count.unwrap_or(DEFAULT_LOG_COUNT);
        if !(1..=MAX_LOG_COUNT).contains(&max_count) {
            return Err(ToolError::invalid(
                "git_log",
                format!("max_count must be between 1 and {MAX_LOG_COUNT}"),
            ));
        }
        let rev = args.rev.as_deref().map(|rev| validate_revision("git_log", rev)).transpose()?;
        let path = workspace_path(context, args.path.as_deref())?;

        let mut git_args = vec![
            "log".to_owned(),
            "-z".to_owned(),
            format!(
                "--format=%H{FIELD}%h{FIELD}%an{FIELD}%ae{FIELD}%aI{FIELD}%P{FIELD}%D{FIELD}%s"
            ),
            // One extra commit tells us whether another page exists.
            format!("--max-count={}", max_count + 1),
            format!("--skip={}", args.skip),
            "--end-of-options".to_owned(),
        ];
        git_args.extend(rev.map(str::to_owned));
        git_args.push("--".to_owned());
        git_args.extend(path.clone());
        let capture = git_checked(context, &git_args, LOG_CAPTURE_BYTES).await?;

        let mut commits = parse_log(&capture.stdout);
        if capture.truncated {
            // The last record may have been cut off mid-field.
            commits.pop();
        }
        let has_more = commits.len() > max_count || capture.truncated;
        commits.truncate(max_count);

        let mut text = commits
            .iter()
            .map(|commit| {
                let date = commit.date.get(..10).unwrap_or(&commit.date);
                let refs = if commit.refs.is_empty() {
                    String::new()
                } else {
                    format!(" ({})", commit.refs.join(", "))
                };
                format!(
                    "{} {date} {}: {}{refs}",
                    commit.short_hash, commit.author_name, commit.subject
                )
            })
            .collect::<Vec<_>>()
            .join("\n");
        if commits.is_empty() {
            text.push_str("No commits.");
        } else if has_more {
            text.push_str(&format!(
                "\n[more commits exist; continue with skip={}]",
                args.skip + commits.len()
            ));
        }
        let (text, clipped) = truncate_utf8(&text, context.max_output_bytes);
        Ok(ToolOutput::text(text)
            .with_structured(json!({
                "commits": commits,
                "count": commits.len(),
                "skip": args.skip,
                "has_more": has_more,
                "rev": rev,
                "path": path,
            }))
            .truncated(clipped))
    }
}

// ---------------------------------------------------------------------------
// git_show
// ---------------------------------------------------------------------------

/// Shows one commit (or other object) with its patch or a change summary.
pub struct GitShow;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ShowArgs {
    rev: Option<String>,
    path: Option<String>,
    #[serde(default)]
    stat: bool,
}

#[async_trait]
impl Tool for GitShow {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "git_show".into(),
            description: "Show a commit: author, date, message and its patch, or with stat=true a per-file change summary instead of the patch. Optionally limit the patch to one file or directory. Use rev like HEAD~2, a hash, a tag, or REV:path to print a file as of that revision.".into(),
            input_schema: json!({
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "rev": { "type": "string", "default": "HEAD", "description": "Revision to show" },
                    "path": { "type": "string", "description": "Workspace-relative file or directory to limit the patch to" },
                    "stat": { "type": "boolean", "default": false, "description": "Show changed files with line counts instead of the full patch" }
                }
            }),
        }
    }

    async fn execute(&self, value: Value, context: &ToolContext) -> Result<ToolOutput, ToolError> {
        let args: ShowArgs = arguments(value, "git_show")?;
        let rev = validate_revision("git_show", args.rev.as_deref().unwrap_or("HEAD"))?;
        let path = workspace_path(context, args.path.as_deref())?;

        let mut git_args = vec![
            "show",
            "--no-color",
            "--no-ext-diff",
            "--no-textconv",
            "--format=medium",
            "--date=iso-strict",
        ];
        git_args.extend(if args.stat { &["--stat", "--summary"][..] } else { &["--patch"][..] });
        git_args.extend(["--end-of-options", rev, "--"]);
        git_args.extend(path.as_deref());
        let capture =
            git_checked(context, &git_args, context.max_output_bytes.saturating_add(1)).await?;

        let commit = capture
            .stdout
            .lines()
            .next()
            .and_then(|line| line.strip_prefix("commit "))
            .map(|hash| hash.split_whitespace().next().unwrap_or(hash).to_owned());
        let (text, clipped) = truncate_utf8(capture.stdout.trim_end(), context.max_output_bytes);
        Ok(ToolOutput::text(text)
            .with_structured(json!({
                "rev": rev,
                "commit": commit,
                "path": path,
                "stat": args.stat,
            }))
            .truncated(clipped || capture.truncated))
    }
}

// ---------------------------------------------------------------------------
// git_blame
// ---------------------------------------------------------------------------

/// Most lines `git_blame` annotates in one call.
const MAX_BLAME_LINES: usize = 500;
/// Raw bytes read from `git blame --line-porcelain` (roughly 400 bytes per line).
const BLAME_CAPTURE_BYTES: usize = 2 * 1024 * 1024;

/// Shows which commit last changed each line of a file.
pub struct GitBlame;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct BlameArgs {
    path: String,
    start_line: Option<usize>,
    end_line: Option<usize>,
    rev: Option<String>,
}

/// One annotated line as reported by `git_blame`.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize)]
struct BlameLine {
    line: usize,
    commit: String,
    author: String,
    author_email: String,
    /// Author date in UTC, RFC 3339; absent if Git reported none.
    date: Option<String>,
    summary: String,
    content: String,
}

/// Parse `git blame --line-porcelain` output. A trailing incomplete record is dropped.
fn parse_blame(output: &str) -> Vec<BlameLine> {
    let mut lines = Vec::new();
    let mut current: Option<BlameLine> = None;
    for raw in output.split('\n') {
        if let Some(content) = raw.strip_prefix('\t') {
            if let Some(mut line) = current.take() {
                line.content = content.to_owned();
                lines.push(line);
            }
            continue;
        }
        let (key, value) = raw.split_once(' ').unwrap_or((raw, ""));
        match &mut current {
            None => {
                // Header: <hash> <original line> <final line> [<lines in group>].
                let is_hash = key.len() >= 40 && key.bytes().all(|byte| byte.is_ascii_hexdigit());
                let final_line = value.split(' ').nth(1).and_then(|line| line.parse().ok());
                if let (true, Some(line)) = (is_hash, final_line) {
                    current =
                        Some(BlameLine { line, commit: key.to_owned(), ..BlameLine::default() });
                }
            }
            Some(line) => match key {
                "author" => line.author = value.to_owned(),
                "author-mail" => {
                    line.author_email = value.trim_matches(['<', '>']).to_owned();
                }
                "author-time" => {
                    line.date = value
                        .parse()
                        .ok()
                        .and_then(|seconds| chrono::DateTime::from_timestamp(seconds, 0))
                        .map(|date| date.to_rfc3339_opts(chrono::SecondsFormat::Secs, true));
                }
                "summary" => line.summary = value.to_owned(),
                _ => {}
            },
        }
    }
    lines
}

#[async_trait]
impl Tool for GitBlame {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "git_blame".into(),
            description: "Show, for each line of a file, the commit, author and date that last changed it. Give start_line/end_line to annotate a range; at most 500 lines are returned per call. Uncommitted lines show an all-zero commit.".into(),
            input_schema: json!({
                "type": "object",
                "additionalProperties": false,
                "required": ["path"],
                "properties": {
                    "path": { "type": "string", "minLength": 1, "description": "Workspace-relative file" },
                    "start_line": { "type": "integer", "minimum": 1, "default": 1, "description": "First line to annotate (1-based)" },
                    "end_line": { "type": "integer", "minimum": 1, "description": "Last line to annotate, inclusive; defaults to 499 lines after start_line" },
                    "rev": { "type": "string", "description": "Blame the file as of this revision instead of the working tree" }
                }
            }),
        }
    }

    async fn execute(&self, value: Value, context: &ToolContext) -> Result<ToolOutput, ToolError> {
        let args: BlameArgs = arguments(value, "git_blame")?;
        let invalid = |message: String| ToolError::invalid("git_blame", message);
        let Some(path) = workspace_path(context, Some(&args.path))? else {
            return Err(invalid("path must name a file, not the workspace root".into()));
        };
        let rev = args.rev.as_deref().map(|rev| validate_revision("git_blame", rev)).transpose()?;
        let start = args.start_line.unwrap_or(1);
        if start == 0 {
            return Err(invalid("start_line is 1-based and must be at least 1".into()));
        }
        let end = match args.end_line {
            Some(end) if end < start => {
                return Err(invalid(format!("end_line {end} is before start_line {start}")));
            }
            Some(end) if end - start >= MAX_BLAME_LINES => {
                return Err(invalid(format!(
                    "at most {MAX_BLAME_LINES} lines can be blamed per call; narrow the range"
                )));
            }
            Some(end) => end,
            None => start.saturating_add(MAX_BLAME_LINES - 1),
        };

        // `git blame` does not understand --end-of-options, so the revision relies on
        // validate_revision alone; Git clamps an end line past the end of the file.
        let mut git_args = vec![
            "blame".to_owned(),
            "--line-porcelain".to_owned(),
            "-L".to_owned(),
            format!("{start},{end}"),
        ];
        git_args.extend(rev.map(str::to_owned));
        git_args.extend(["--".to_owned(), path.clone()]);
        let capture = git_checked(context, &git_args, BLAME_CAPTURE_BYTES).await?;
        let lines = parse_blame(&capture.stdout);

        let author_width =
            lines.iter().map(|line| line.author.chars().count()).max().unwrap_or(0).min(24);
        let number_width = lines.last().map_or(1, |line| line.line.to_string().len());
        let mut text = lines
            .iter()
            .map(|line| {
                let author = line.author.chars().take(author_width).collect::<String>();
                let date =
                    line.date.as_deref().and_then(|date| date.get(..10)).unwrap_or("          ");
                format!(
                    "{} {author:<author_width$} {date} {:>number_width$}| {}",
                    line.commit.get(..8).unwrap_or(&line.commit),
                    line.line,
                    line.content
                )
            })
            .collect::<Vec<_>>()
            .join("\n");
        // A defaulted range that came back full probably has more lines after it.
        let limit_reached = args.end_line.is_none() && lines.len() == MAX_BLAME_LINES;
        if limit_reached {
            text.push_str(&format!(
                "\n[showing {MAX_BLAME_LINES} lines; continue with start_line={}]",
                end + 1
            ));
        }
        let (text, clipped) = truncate_utf8(&text, context.max_output_bytes);
        Ok(ToolOutput::text(text)
            .with_structured(json!({
                "path": path,
                "rev": rev,
                "start_line": start,
                "end_line": lines.last().map(|line| line.line),
                "lines": lines,
                "line_limit_reached": limit_reached,
            }))
            .truncated(clipped || capture.truncated))
    }
}

// ---------------------------------------------------------------------------
// git_branch
// ---------------------------------------------------------------------------

/// Most branches `git_branch` lists.
const MAX_BRANCHES: usize = 500;
const BRANCH_CAPTURE_BYTES: usize = 512 * 1024;

/// Reports the current branch and lists branches. Never creates, deletes or switches.
pub struct GitBranch;

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct BranchArgs {
    #[serde(default)]
    all: bool,
}

/// One branch as reported by `git_branch`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
struct BranchEntry {
    name: String,
    remote: bool,
    current: bool,
    commit: String,
    upstream: Option<String>,
    /// Relation to the upstream, e.g. `ahead 2, behind 1` or `gone`.
    tracking: Option<String>,
    subject: String,
}

fn parse_branches(output: &str, current: Option<&str>) -> Vec<BranchEntry> {
    output
        .lines()
        .filter_map(|line| {
            let mut fields = line.splitn(6, FIELD);
            let full_name = fields.next()?;
            let name = fields.next()?.to_owned();
            let commit = fields.next()?.to_owned();
            let optional = |value: &str| (!value.is_empty()).then(|| value.to_owned());
            let upstream = optional(fields.next()?);
            let tracking = optional(fields.next()?.trim_matches(['[', ']']));
            let subject = fields.next()?.to_owned();
            let remote = full_name.starts_with("refs/remotes/");
            // `origin/HEAD` is a pointer to the remote's default branch, not a branch.
            if remote && full_name.ends_with("/HEAD") {
                return None;
            }
            let current = !remote && current == Some(name.as_str());
            Some(BranchEntry { name, remote, current, commit, upstream, tracking, subject })
        })
        .collect()
}

#[async_trait]
impl Tool for GitBranch {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "git_branch".into(),
            description: "Report the current branch (or detached HEAD) and list local branches with their latest commit and upstream status; all=true adds remote-tracking branches. Read-only: it does not create, delete or switch branches.".into(),
            input_schema: json!({
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "all": { "type": "boolean", "default": false, "description": "Also list remote-tracking branches" }
                }
            }),
        }
    }

    async fn execute(&self, value: Value, context: &ToolContext) -> Result<ToolOutput, ToolError> {
        let args: BranchArgs =
            if value.is_null() { BranchArgs::default() } else { arguments(value, "git_branch")? };

        // Fails outside a repository with Git's own explanation.
        git_checked(context, &["rev-parse", "--git-dir"], 4096).await?;
        // Succeeds on a branch (even one without commits); fails when HEAD is detached.
        let symbolic =
            git_capture(context, &["symbolic-ref", "--quiet", "--short", "HEAD"], 4096).await?;
        let current = symbolic.success.then(|| symbolic.stdout.trim().to_owned());
        let head =
            git_capture(context, &["rev-parse", "--short", "--verify", "--quiet", "HEAD"], 4096)
                .await?;
        let head = head.success.then(|| head.stdout.trim().to_owned());

        let mut git_args = vec![
            "for-each-ref".to_owned(),
            format!("--count={}", MAX_BRANCHES + 1),
            "--format=%(refname)%1f%(refname:short)%1f%(objectname:short)%1f%(upstream:short)%1f%(upstream:track)%1f%(contents:subject)"
                .to_owned(),
            "refs/heads".to_owned(),
        ];
        if args.all {
            git_args.push("refs/remotes".to_owned());
        }
        let capture = git_checked(context, &git_args, BRANCH_CAPTURE_BYTES).await?;
        let mut branches = parse_branches(&capture.stdout, current.as_deref());
        let more = branches.len() > MAX_BRANCHES || capture.truncated;
        branches.truncate(MAX_BRANCHES);

        let mut text = match (&current, &head) {
            (Some(branch), Some(_)) => format!("On branch {branch}"),
            (Some(branch), None) => format!("On branch {branch} (no commits yet)"),
            (None, Some(head)) => format!("HEAD detached at {head}"),
            (None, None) => "HEAD is not on a branch".to_owned(),
        };
        for branch in &branches {
            let marker = if branch.current { '*' } else { ' ' };
            text.push_str(&format!("\n{marker} {} {}", branch.name, branch.commit));
            match (&branch.upstream, &branch.tracking) {
                (Some(upstream), Some(tracking)) => {
                    text.push_str(&format!(" [{upstream}: {tracking}]"))
                }
                (Some(upstream), None) => text.push_str(&format!(" [{upstream}]")),
                (None, _) => {}
            }
            text.push_str(&format!(" {}", branch.subject));
        }
        if more {
            text.push_str(&format!("\n[more than {MAX_BRANCHES} branches; list truncated]"));
        }
        let (text, clipped) = truncate_utf8(&text, context.max_output_bytes);
        Ok(ToolOutput::text(text)
            .with_structured(json!({
                "current": current,
                "detached": current.is_none(),
                "head": head,
                "branches": branches,
            }))
            .truncated(clipped || more))
    }
}

// ---------------------------------------------------------------------------
// git_commit
// ---------------------------------------------------------------------------

/// Most paths one `git_commit` call may name.
const MAX_COMMIT_PATHS: usize = 200;
/// Longest accepted commit message, in bytes.
const MAX_COMMIT_MESSAGE_BYTES: usize = 16 * 1024;

/// Commits exactly the named paths.
///
/// The tool has no way to express `--all`, `--amend` or `--no-verify`: the message travels
/// in a single `--message=` argument and paths follow `--`, so hooks always run and
/// history is only ever appended to. Changes staged for other paths are left staged and
/// are not part of the commit.
pub struct GitCommit;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CommitArgs {
    message: String,
    paths: Vec<String>,
}

#[async_trait]
impl Tool for GitCommit {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "git_commit".into(),
            description: "Create a commit containing the current contents of exactly the listed files or directories (new, modified and deleted files alike). Nothing else is committed, even if staged. Hooks run and can reject the commit. Cannot amend, push, or commit everything at once.".into(),
            input_schema: json!({
                "type": "object",
                "additionalProperties": false,
                "required": ["message", "paths"],
                "properties": {
                    "message": { "type": "string", "minLength": 1, "description": "Commit message: a short subject line, optionally a blank line and a body" },
                    "paths": {
                        "type": "array",
                        "minItems": 1,
                        "maxItems": MAX_COMMIT_PATHS,
                        "items": { "type": "string", "minLength": 1 },
                        "description": "Workspace-relative files or directories to commit"
                    }
                }
            }),
        }
    }

    async fn execute(&self, value: Value, context: &ToolContext) -> Result<ToolOutput, ToolError> {
        let args: CommitArgs = arguments(value, "git_commit")?;
        let invalid = |message: String| ToolError::invalid("git_commit", message);
        if args.message.trim().is_empty() {
            return Err(invalid("message must not be empty".into()));
        }
        if args.message.contains('\0') {
            return Err(invalid("message must not contain NUL bytes".into()));
        }
        if args.message.len() > MAX_COMMIT_MESSAGE_BYTES {
            return Err(invalid(format!(
                "message is longer than {MAX_COMMIT_MESSAGE_BYTES} bytes"
            )));
        }
        if args.paths.is_empty() {
            return Err(invalid("paths must name at least one file or directory".into()));
        }
        if args.paths.len() > MAX_COMMIT_PATHS {
            return Err(invalid(format!(
                "at most {MAX_COMMIT_PATHS} paths can be committed per call"
            )));
        }
        let mut paths: Vec<String> = Vec::with_capacity(args.paths.len());
        for path in &args.paths {
            let Some(path) = workspace_path(context, Some(path))? else {
                return Err(invalid(
                    "a path resolves to the workspace root; list the files or directories to commit".into(),
                ));
            };
            if !paths.contains(&path) {
                paths.push(path);
            }
        }

        // Stage first so untracked files and deletions are known to the commit.
        let mut add = vec!["add".to_owned(), "--".to_owned()];
        add.extend(paths.iter().cloned());
        git_checked(context, &add, context.max_output_bytes).await?;

        let mut commit = vec![
            "commit".to_owned(),
            // Commit only the named paths, leaving anything else that is staged alone.
            "--only".to_owned(),
            format!("--message={}", args.message),
            "--".to_owned(),
        ];
        commit.extend(paths.iter().cloned());
        let capture = git_capture(context, &commit, context.max_output_bytes).await?;
        if !capture.success {
            let (detail, _) = truncate_utf8(&capture.failure_detail(), context.max_output_bytes);
            return Err(ToolError::Denied(format!(
                "git commit failed: {detail}\n(no commit was created; the listed paths remain staged)"
            )));
        }

        let hash =
            git_checked(context, &["rev-parse", "HEAD"], 256).await?.stdout.trim().to_owned();
        let branch =
            git_capture(context, &["symbolic-ref", "--quiet", "--short", "HEAD"], 4096).await?;
        let branch = branch.success.then(|| branch.stdout.trim().to_owned());
        let (text, clipped) = truncate_utf8(capture.stdout.trim_end(), context.max_output_bytes);
        Ok(ToolOutput::text(text)
            .with_structured(json!({
                "commit": hash,
                "short_commit": hash.get(..7).unwrap_or(&hash),
                "branch": branch,
                "paths": paths,
                "message": args.message,
            }))
            .truncated(clipped || capture.truncated))
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use std::{fs, path::Path, process::Command};

    use tempfile::{TempDir, tempdir};

    use crate::{ToolContext, Workspace};

    pub(crate) fn git(repository: &Path, args: &[&str]) -> String {
        let output = Command::new("git")
            .args(args)
            .current_dir(repository)
            .env("GIT_AUTHOR_DATE", "2024-03-01T12:00:00+02:00")
            .env("GIT_COMMITTER_DATE", "2024-03-01T12:00:00+02:00")
            .output()
            .expect("git should be available for repository tests");
        assert!(
            output.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_owned()
    }

    pub(crate) fn repository() -> TempDir {
        let temp = tempdir().unwrap();
        git(temp.path(), &["init", "--quiet", "--initial-branch=main"]);
        git(temp.path(), &["config", "user.name", "Harness Tests"]);
        git(temp.path(), &["config", "user.email", "harness@example.invalid"]);
        git(temp.path(), &["config", "commit.gpgsign", "false"]);
        temp
    }

    pub(crate) fn write(repository: &Path, path: &str, contents: &str) {
        let path = repository.join(path);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, contents).unwrap();
    }

    pub(crate) fn commit(repository: &Path, path: &str, contents: &str, message: &str) -> String {
        write(repository, path, contents);
        git(repository, &["add", "--", path]);
        git(repository, &["commit", "--quiet", "-m", message]);
        git(repository, &["rev-parse", "HEAD"])
    }

    pub(crate) fn context(repository: &TempDir) -> ToolContext {
        ToolContext::new(Workspace::new(repository.path()).unwrap())
    }
}

#[cfg(test)]
mod tests {
    use super::{test_support::*, *};

    fn invalid(error: &ToolError) -> String {
        assert!(matches!(error, ToolError::InvalidArguments { .. }), "{error}");
        error.to_string()
    }

    #[test]
    fn revisions_that_could_be_options_are_rejected() {
        for revision in
            ["HEAD", "HEAD~3", "main..feature", "v1.0^{commit}", "abc123", "HEAD:src/a.rs", "@{u}"]
        {
            assert_eq!(validate_revision("t", revision).unwrap(), revision);
        }
        let long = "a".repeat(MAX_REVISION_BYTES + 1);
        for revision in
            ["", "-n", "--output=/tmp/x", "--all", "a b", "a\tb", "a\nb", "a\u{0}b", long.as_str()]
        {
            assert!(validate_revision("t", revision).is_err(), "{revision:?}");
        }
    }

    #[tokio::test]
    async fn log_lists_commits_newest_first_with_structure() {
        let repository = repository();
        let first = commit(repository.path(), "a.txt", "1\n", "first commit");
        let second = commit(repository.path(), "b.txt", "2\n", "second: with | odd \"chars\"");
        git(repository.path(), &["tag", "v1"]);

        let output = GitLog.execute(json!({}), &context(&repository)).await.unwrap();
        let lines = output.output.lines().collect::<Vec<_>>();
        assert_eq!(lines.len(), 2);
        assert_eq!(
            lines[0],
            format!(
                "{} 2024-03-01 Harness Tests: second: with | odd \"chars\" (HEAD -> main, tag: v1)",
                &second[..7]
            )
        );
        assert_eq!(lines[1], format!("{} 2024-03-01 Harness Tests: first commit", &first[..7]));
        assert_eq!(output.structured["count"], 2);
        assert_eq!(output.structured["has_more"], false);
        let newest = &output.structured["commits"][0];
        assert_eq!(newest["hash"], second);
        assert_eq!(newest["author_email"], "harness@example.invalid");
        assert_eq!(newest["date"], "2024-03-01T12:00:00+02:00");
        assert_eq!(newest["parents"], json!([first]));
        assert_eq!(newest["refs"], json!(["HEAD -> main", "tag: v1"]));
        assert_eq!(output.structured["commits"][1]["parents"], json!([]));
    }

    #[tokio::test]
    async fn log_pages_with_max_count_and_skip() {
        let repository = repository();
        for index in 0..5 {
            commit(repository.path(), "a.txt", &format!("{index}\n"), &format!("commit {index}"));
        }
        let context = context(&repository);
        let page = GitLog.execute(json!({"max_count": 2}), &context).await.unwrap();
        assert_eq!(page.structured["count"], 2);
        assert_eq!(page.structured["has_more"], true);
        assert!(page.output.ends_with("[more commits exist; continue with skip=2]"));
        assert_eq!(page.structured["commits"][0]["subject"], "commit 4");

        let last = GitLog.execute(json!({"max_count": 2, "skip": 4}), &context).await.unwrap();
        assert_eq!(last.structured["count"], 1);
        assert_eq!(last.structured["has_more"], false);
        assert_eq!(last.structured["commits"][0]["subject"], "commit 0");

        let beyond = GitLog.execute(json!({"skip": 50}), &context).await.unwrap();
        assert_eq!(beyond.output, "No commits.");
    }

    #[tokio::test]
    async fn log_filters_by_path_and_revision_range() {
        let repository = repository();
        commit(repository.path(), "src/a.txt", "1\n", "touch a");
        commit(repository.path(), "docs/b.txt", "1\n", "touch b");
        git(repository.path(), &["checkout", "--quiet", "-b", "feature"]);
        commit(repository.path(), "src/a.txt", "2\n", "feature work");
        let context = context(&repository);

        let by_path = GitLog.execute(json!({"path": "src"}), &context).await.unwrap();
        let subjects = by_path.structured["commits"]
            .as_array()
            .unwrap()
            .iter()
            .map(|commit| commit["subject"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>();
        assert_eq!(subjects, ["feature work", "touch a"]);
        assert_eq!(by_path.structured["path"], "src");

        let range = GitLog.execute(json!({"rev": "main..feature"}), &context).await.unwrap();
        assert_eq!(range.structured["count"], 1);
        assert_eq!(range.structured["commits"][0]["subject"], "feature work");
        let main = GitLog.execute(json!({"rev": "main"}), &context).await.unwrap();
        assert_eq!(main.structured["count"], 2);
    }

    #[tokio::test]
    async fn log_rejects_option_injection_and_bad_input() {
        let repository = repository();
        commit(repository.path(), "a.txt", "1\n", "first");
        let context = context(&repository);
        let marker = repository.path().join("injected");
        for arguments in [
            json!({"rev": format!("--output={}", marker.display())}),
            json!({"rev": "-n1"}),
            json!({"rev": "HEAD --all"}),
            json!({"max_count": 0}),
            json!({"max_count": MAX_LOG_COUNT + 1}),
            json!({"skip": -1}),
            json!({"since": "yesterday"}),
        ] {
            invalid(&GitLog.execute(arguments, &context).await.unwrap_err());
        }
        assert!(!marker.exists());

        for path in ["../outside", "/etc"] {
            let error = GitLog.execute(json!({"path": path}), &context).await.unwrap_err();
            assert!(matches!(error, ToolError::OutsideWorkspace(_)), "{error}");
        }
        // A path that looks like an option is still only a path.
        let output = GitLog.execute(json!({"path": "--all"}), &context).await.unwrap();
        assert_eq!(output.output, "No commits.");

        let error = GitLog.execute(json!({"rev": "no-such-branch"}), &context).await.unwrap_err();
        assert!(error.to_string().contains("git log failed"), "{error}");
    }

    #[tokio::test]
    async fn log_fails_clearly_outside_a_repository_and_without_commits() {
        let empty = repository();
        let error = GitLog.execute(json!({}), &context(&empty)).await.unwrap_err();
        assert!(error.to_string().contains("does not have any commits"), "{error}");

        let plain = tempfile::tempdir().unwrap();
        let error = GitLog.execute(json!({}), &context(&plain)).await.unwrap_err();
        assert!(error.to_string().contains("not a git repository"), "{error}");
    }

    #[tokio::test]
    async fn log_output_is_bounded() {
        let repository = repository();
        for index in 0..30 {
            commit(repository.path(), "a.txt", &format!("{index}\n"), &"long subject ".repeat(20));
        }
        let mut context = context(&repository);
        context.max_output_bytes = 512;
        let output = GitLog.execute(json!({"max_count": 30}), &context).await.unwrap();
        assert!(output.truncated);
        assert!(output.output.len() <= 512);
        assert_eq!(output.structured["count"], 30);
    }

    #[tokio::test]
    async fn show_prints_message_and_patch() {
        let repository = repository();
        commit(repository.path(), "a.txt", "old\n", "first");
        let head = commit(repository.path(), "a.txt", "new\n", "change a\n\nBody line.");
        let output = GitShow.execute(json!({}), &context(&repository)).await.unwrap();
        assert!(output.output.starts_with(&format!("commit {head}")));
        assert!(output.output.contains("Author: Harness Tests <harness@example.invalid>"));
        assert!(output.output.contains("Date:   2024-03-01T12:00:00+02:00"));
        assert!(output.output.contains("\n    change a\n"));
        assert!(output.output.contains("\n    Body line.\n"));
        assert!(output.output.contains("-old\n+new"));
        assert_eq!(output.structured["commit"], head);
        assert_eq!(output.structured["rev"], "HEAD");
        assert!(!output.truncated);
    }

    #[tokio::test]
    async fn show_supports_stat_paths_and_other_revisions() {
        let repository = repository();
        let first = commit(repository.path(), "a.txt", "a1\n", "first");
        write(repository.path(), "a.txt", "a2\n");
        write(repository.path(), "b.txt", "b1\n");
        git(repository.path(), &["add", "--", "a.txt", "b.txt"]);
        git(repository.path(), &["commit", "--quiet", "-m", "both"]);
        let context = context(&repository);

        let stat = GitShow.execute(json!({"stat": true}), &context).await.unwrap();
        assert!(stat.output.contains("a.txt | 2 +-"));
        assert!(stat.output.contains("2 files changed"));
        assert!(stat.output.contains("create mode 100644 b.txt"));
        assert!(!stat.output.contains("+a2"));

        let limited = GitShow.execute(json!({"path": "b.txt"}), &context).await.unwrap();
        assert!(limited.output.contains("+b1"));
        assert!(!limited.output.contains("a.txt"));

        let older = GitShow.execute(json!({"rev": "HEAD~1"}), &context).await.unwrap();
        assert_eq!(older.structured["commit"], first);
        assert!(older.output.contains("+a1"));

        let blob = GitShow.execute(json!({"rev": "HEAD~1:a.txt"}), &context).await.unwrap();
        assert_eq!(blob.output, "a1");
        assert_eq!(blob.structured["commit"], Value::Null);
    }

    #[tokio::test]
    async fn show_is_bounded_and_rejects_bad_input() {
        let repository = repository();
        commit(repository.path(), "big.txt", &"line of text\n".repeat(5000), "big");
        let mut context = context(&repository);
        context.max_output_bytes = 2048;
        let output = GitShow.execute(json!({}), &context).await.unwrap();
        assert!(output.truncated);
        assert!(output.output.len() <= 2048);
        assert!(output.output.starts_with("commit "));

        for arguments in [json!({"rev": "--output=x"}), json!({"rev": ""}), json!({"patch": true})]
        {
            invalid(&GitShow.execute(arguments, &context).await.unwrap_err());
        }
        let error = GitShow.execute(json!({"rev": "deadbeef"}), &context).await.unwrap_err();
        assert!(error.to_string().contains("git show failed"), "{error}");
        let error = GitShow.execute(json!({"path": "../x"}), &context).await.unwrap_err();
        assert!(matches!(error, ToolError::OutsideWorkspace(_)));
    }

    #[tokio::test]
    async fn blame_annotates_lines_with_commit_metadata() {
        let repository = repository();
        let first = commit(repository.path(), "src/a.txt", "one\ntwo\nthree\n", "add file");
        let second = commit(repository.path(), "src/a.txt", "one\nTWO\nthree\n", "shout two");
        let output =
            GitBlame.execute(json!({"path": "src/a.txt"}), &context(&repository)).await.unwrap();
        let lines = output.output.lines().collect::<Vec<_>>();
        assert_eq!(
            lines,
            [
                format!("{} Harness Tests 2024-03-01 1| one", &first[..8]),
                format!("{} Harness Tests 2024-03-01 2| TWO", &second[..8]),
                format!("{} Harness Tests 2024-03-01 3| three", &first[..8]),
            ]
        );
        let line = &output.structured["lines"][1];
        assert_eq!(line["line"], 2);
        assert_eq!(line["commit"], second);
        assert_eq!(line["author"], "Harness Tests");
        assert_eq!(line["author_email"], "harness@example.invalid");
        assert_eq!(line["date"], "2024-03-01T10:00:00Z");
        assert_eq!(line["summary"], "shout two");
        assert_eq!(line["content"], "TWO");
        assert_eq!(output.structured["end_line"], 3);
        assert_eq!(output.structured["line_limit_reached"], false);
    }

    #[tokio::test]
    async fn blame_respects_line_ranges_revisions_and_uncommitted_changes() {
        let repository = repository();
        let content = (1..=20).map(|n| format!("line {n}\n")).collect::<String>();
        let first = commit(repository.path(), "a.txt", &content, "twenty lines");
        commit(repository.path(), "a.txt", &content.replace("line 5\n", "LINE 5\n"), "edit five");
        let context = context(&repository);

        let range = GitBlame
            .execute(json!({"path": "a.txt", "start_line": 4, "end_line": 6}), &context)
            .await
            .unwrap();
        let numbers = range.structured["lines"]
            .as_array()
            .unwrap()
            .iter()
            .map(|line| line["line"].as_u64().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(numbers, [4, 5, 6]);
        assert!(range.output.lines().nth(1).unwrap().ends_with("5| LINE 5"));

        // An open-ended range is clamped to the end of the file.
        let tail =
            GitBlame.execute(json!({"path": "a.txt", "start_line": 19}), &context).await.unwrap();
        assert_eq!(tail.structured["lines"].as_array().unwrap().len(), 2);

        let old = GitBlame
            .execute(
                json!({"path": "a.txt", "start_line": 5, "end_line": 5, "rev": "HEAD~1"}),
                &context,
            )
            .await
            .unwrap();
        assert_eq!(old.structured["lines"][0]["content"], "line 5");
        assert_eq!(old.structured["lines"][0]["commit"], first);

        write(repository.path(), "a.txt", &content.replace("line 1\n", "dirty\n"));
        let dirty =
            GitBlame.execute(json!({"path": "a.txt", "end_line": 1}), &context).await.unwrap();
        assert_eq!(dirty.structured["lines"][0]["commit"], "0".repeat(40));
        assert_eq!(dirty.structured["lines"][0]["content"], "dirty");
    }

    #[tokio::test]
    async fn blame_caps_the_number_of_lines() {
        let repository = repository();
        let content = (1..=MAX_BLAME_LINES + 20).map(|n| format!("{n}\n")).collect::<String>();
        commit(repository.path(), "big.txt", &content, "big");
        let context = context(&repository);
        let output = GitBlame.execute(json!({"path": "big.txt"}), &context).await.unwrap();
        assert_eq!(output.structured["lines"].as_array().unwrap().len(), MAX_BLAME_LINES);
        assert_eq!(output.structured["line_limit_reached"], true);
        assert!(output.output.ends_with("[showing 500 lines; continue with start_line=501]"));

        let rest = GitBlame
            .execute(json!({"path": "big.txt", "start_line": 501}), &context)
            .await
            .unwrap();
        assert_eq!(rest.structured["lines"].as_array().unwrap().len(), 20);
        assert_eq!(rest.structured["line_limit_reached"], false);
    }

    #[tokio::test]
    async fn blame_rejects_bad_ranges_paths_and_revisions() {
        let repository = repository();
        commit(repository.path(), "a.txt", "one\n", "add");
        let context = context(&repository);
        for (arguments, expected) in [
            (json!({"path": "a.txt", "start_line": 0}), "at least 1"),
            (json!({"path": "a.txt", "start_line": 5, "end_line": 4}), "before start_line"),
            (json!({"path": "a.txt", "start_line": 1, "end_line": 501}), "at most 500 lines"),
            (json!({"path": "a.txt", "rev": "--contents=/etc/passwd"}), "must not start with '-'"),
            (json!({"path": ""}), "not the workspace root"),
            (json!({}), "missing field"),
            (json!({"path": "a.txt", "porcelain": true}), "unknown field"),
        ] {
            let message = invalid(&GitBlame.execute(arguments, &context).await.unwrap_err());
            assert!(message.contains(expected), "{message}");
        }
        let error = GitBlame.execute(json!({"path": "../a.txt"}), &context).await.unwrap_err();
        assert!(matches!(error, ToolError::OutsideWorkspace(_)));
        for (arguments, expected) in [
            (json!({"path": "missing.txt"}), "git blame failed"),
            (json!({"path": "a.txt", "start_line": 9}), "has only 1 line"),
            (json!({"path": "--help"}), "git blame failed"),
        ] {
            let error = GitBlame.execute(arguments, &context).await.unwrap_err();
            assert!(error.to_string().contains(expected), "{error}");
        }
    }

    #[test]
    fn blame_parser_drops_incomplete_records() {
        let hash = "a".repeat(40);
        let complete = format!(
            "{hash} 1 1 1\nauthor A\nauthor-mail <a@x>\nauthor-time 0\nsummary s\nfilename f\n\tcontent\n"
        );
        let truncated = format!("{complete}{hash} 2 2\nauthor B\n");
        let parsed = parse_blame(&truncated);
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].author_email, "a@x");
        assert_eq!(parsed[0].date.as_deref(), Some("1970-01-01T00:00:00Z"));
        assert_eq!(parse_blame("garbage\n\tnot a record\n"), Vec::new());
    }

    #[tokio::test]
    async fn branch_reports_current_and_lists_local_branches() {
        let repository = repository();
        let head = commit(repository.path(), "a.txt", "1\n", "first");
        git(repository.path(), &["branch", "feature/login"]);
        git(repository.path(), &["checkout", "--quiet", "-b", "work"]);
        let tip = commit(repository.path(), "a.txt", "2\n", "work in progress");

        let output = GitBranch.execute(Value::Null, &context(&repository)).await.unwrap();
        assert_eq!(
            output.output,
            format!(
                "On branch work\n  feature/login {} first\n  main {} first\n* work {} work in progress",
                &head[..7],
                &head[..7],
                &tip[..7]
            )
        );
        assert_eq!(output.structured["current"], "work");
        assert_eq!(output.structured["detached"], false);
        assert_eq!(output.structured["head"], tip[..7]);
        let branches = output.structured["branches"].as_array().unwrap();
        assert_eq!(branches.len(), 3);
        assert_eq!(
            branches[2],
            json!({
                "name": "work", "remote": false, "current": true, "commit": tip[..7],
                "upstream": null, "tracking": null, "subject": "work in progress"
            })
        );
    }

    #[tokio::test]
    async fn branch_handles_detached_and_unborn_heads() {
        let unborn = repository();
        let output = GitBranch.execute(json!({}), &context(&unborn)).await.unwrap();
        assert_eq!(output.output, "On branch main (no commits yet)");
        assert_eq!(output.structured["current"], "main");
        assert_eq!(output.structured["head"], Value::Null);
        assert_eq!(output.structured["branches"], json!([]));

        let repository = repository();
        let first = commit(repository.path(), "a.txt", "1\n", "first");
        commit(repository.path(), "a.txt", "2\n", "second");
        git(repository.path(), &["checkout", "--quiet", "--detach", &first]);
        let output = GitBranch.execute(json!({}), &context(&repository)).await.unwrap();
        assert!(output.output.starts_with(&format!("HEAD detached at {}", &first[..7])));
        assert_eq!(output.structured["current"], Value::Null);
        assert_eq!(output.structured["detached"], true);
        assert!(output.output.contains("\n  main "));
    }

    #[tokio::test]
    async fn branch_shows_upstream_tracking_and_remote_branches() {
        let origin = repository();
        commit(origin.path(), "a.txt", "1\n", "first");
        let clone = tempfile::tempdir().unwrap();
        git(clone.path(), &["clone", "--quiet", origin.path().to_str().unwrap(), "."]);
        git(clone.path(), &["config", "user.name", "Harness Tests"]);
        git(clone.path(), &["config", "user.email", "harness@example.invalid"]);
        git(clone.path(), &["config", "commit.gpgsign", "false"]);
        commit(clone.path(), "a.txt", "2\n", "local only");
        let context = context(&clone);

        let local = GitBranch.execute(json!({}), &context).await.unwrap();
        assert!(local.output.contains("* main "), "{}", local.output);
        assert!(local.output.contains("[origin/main: ahead 1] local only"), "{}", local.output);
        assert_eq!(local.structured["branches"][0]["upstream"], "origin/main");
        assert_eq!(local.structured["branches"][0]["tracking"], "ahead 1");
        assert_eq!(local.structured["branches"].as_array().unwrap().len(), 1);

        let all = GitBranch.execute(json!({"all": true}), &context).await.unwrap();
        let names = all.structured["branches"]
            .as_array()
            .unwrap()
            .iter()
            .map(|branch| (branch["name"].as_str().unwrap().to_owned(), branch["remote"] == true))
            .collect::<Vec<_>>();
        assert_eq!(names, [("main".to_owned(), false), ("origin/main".to_owned(), true)]);
    }

    #[tokio::test]
    async fn branch_fails_clearly_outside_a_repository_and_rejects_unknown_arguments() {
        let plain = tempfile::tempdir().unwrap();
        let context = context(&plain);
        let error = GitBranch.execute(json!({}), &context).await.unwrap_err();
        assert!(error.to_string().contains("not a git repository"), "{error}");
        invalid(&GitBranch.execute(json!({"delete": "main"}), &context).await.unwrap_err());
    }

    fn commit_count(repository: &std::path::Path) -> usize {
        git(repository, &["rev-list", "--count", "HEAD"]).parse().unwrap()
    }

    #[tokio::test]
    async fn commit_includes_only_the_listed_paths() {
        let repository = repository();
        commit(repository.path(), "tracked.txt", "base\n", "base");
        commit(repository.path(), "other.txt", "base\n", "other");
        write(repository.path(), "tracked.txt", "changed\n");
        write(repository.path(), "other.txt", "also changed\n");
        write(repository.path(), "staged.txt", "staged elsewhere\n");
        git(repository.path(), &["add", "--", "staged.txt"]);
        write(repository.path(), "new/file.txt", "brand new\n");

        let output = GitCommit
            .execute(
                json!({"message": "Update tracked and add new", "paths": ["tracked.txt", "new/file.txt", "./tracked.txt"]}),
                &context(&repository),
            )
            .await
            .unwrap();
        let head = git(repository.path(), &["rev-parse", "HEAD"]);
        assert_eq!(output.structured["commit"], head);
        assert_eq!(output.structured["short_commit"], head[..7]);
        assert_eq!(output.structured["branch"], "main");
        assert_eq!(output.structured["paths"], json!(["tracked.txt", "new/file.txt"]));
        assert!(output.output.contains("Update tracked and add new"));
        assert!(output.output.contains("2 files changed"));

        let committed = git(repository.path(), &["show", "--name-only", "--format=", "HEAD"]);
        assert_eq!(committed.lines().collect::<Vec<_>>(), ["new/file.txt", "tracked.txt"]);
        // Everything else is exactly as it was: one staged file, one unstaged change.
        let status = git(repository.path(), &["status", "--porcelain"]);
        assert_eq!(status.lines().collect::<Vec<_>>(), ["M other.txt", "A  staged.txt"]);
        assert_eq!(commit_count(repository.path()), 3);
    }

    #[tokio::test]
    async fn commit_records_deletions_and_whole_directories() {
        let repository = repository();
        commit(repository.path(), "gone.txt", "bye\n", "add gone");
        commit(repository.path(), "dir/a.txt", "a\n", "add a");
        std::fs::remove_file(repository.path().join("gone.txt")).unwrap();
        write(repository.path(), "dir/a.txt", "a2\n");
        write(repository.path(), "dir/sub/b.txt", "b\n");
        let context = context(&repository);

        GitCommit
            .execute(json!({"message": "Remove gone", "paths": ["gone.txt"]}), &context)
            .await
            .unwrap();
        assert_eq!(
            git(repository.path(), &["show", "--name-status", "--format=", "HEAD"]),
            "D\tgone.txt"
        );

        GitCommit
            .execute(json!({"message": "Update dir", "paths": ["dir"]}), &context)
            .await
            .unwrap();
        let committed = git(repository.path(), &["show", "--name-only", "--format=", "HEAD"]);
        assert_eq!(committed.lines().collect::<Vec<_>>(), ["dir/a.txt", "dir/sub/b.txt"]);
        assert_eq!(git(repository.path(), &["status", "--porcelain"]), "");
    }

    #[tokio::test]
    async fn commit_message_is_stored_verbatim_and_cannot_inject_options() {
        let repository = repository();
        commit(repository.path(), "a.txt", "1\n", "base");
        let context = context(&repository);
        let message = "--amend \"quoted\" $HOME `id`\n\n-a --no-verify\n# not a comment";
        write(repository.path(), "a.txt", "2\n");
        GitCommit.execute(json!({"message": message, "paths": ["a.txt"]}), &context).await.unwrap();
        assert_eq!(git(repository.path(), &["log", "-1", "--format=%B"]), message);
        assert_eq!(commit_count(repository.path()), 2);
        assert_eq!(git(repository.path(), &["log", "-1", "--format=%s", "HEAD~1"]), "base");

        // Files whose names look like options are still just files.
        for name in ["--amend", "-a", "--no-verify"] {
            write(repository.path(), name, "content\n");
        }
        let output = GitCommit
            .execute(
                json!({"message": "odd names", "paths": ["--amend", "-a", "--no-verify"]}),
                &context,
            )
            .await
            .unwrap();
        assert!(output.output.contains("3 files changed"));
        assert_eq!(commit_count(repository.path()), 3);
        assert_eq!(
            git(repository.path(), &["log", "-1", "--format=%s", "HEAD~1"]),
            message.lines().next().unwrap()
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn commit_runs_hooks_and_reports_their_rejection() {
        use std::os::unix::fs::PermissionsExt;

        let repository = repository();
        commit(repository.path(), "a.txt", "1\n", "base");
        let hook = repository.path().join(".git/hooks/pre-commit");
        std::fs::create_dir_all(hook.parent().unwrap()).unwrap();
        std::fs::write(&hook, "#!/bin/sh\necho 'lint failed: trailing whitespace' >&2\nexit 1\n")
            .unwrap();
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
        write(repository.path(), "a.txt", "2\n");

        let error = GitCommit
            .execute(
                json!({"message": "should be rejected", "paths": ["a.txt"]}),
                &context(&repository),
            )
            .await
            .unwrap_err();
        let message = error.to_string();
        assert!(message.contains("git commit failed"), "{message}");
        assert!(message.contains("lint failed: trailing whitespace"), "{message}");
        assert!(message.contains("no commit was created"), "{message}");
        assert_eq!(commit_count(repository.path()), 1);
        assert_eq!(git(repository.path(), &["status", "--porcelain"]), "M  a.txt");
    }

    #[tokio::test]
    async fn commit_fails_clearly_when_there_is_nothing_to_commit() {
        let repository = repository();
        commit(repository.path(), "a.txt", "1\n", "base");
        let context = context(&repository);
        let error = GitCommit
            .execute(json!({"message": "no-op", "paths": ["a.txt"]}), &context)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("git commit failed"), "{error}");
        assert_eq!(commit_count(repository.path()), 1);

        let error = GitCommit
            .execute(json!({"message": "missing", "paths": ["does-not-exist.txt"]}), &context)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("git add failed"), "{error}");
        assert!(error.to_string().contains("did not match any files"), "{error}");

        let plain = tempfile::tempdir().unwrap();
        std::fs::write(plain.path().join("a.txt"), "x").unwrap();
        let error = GitCommit
            .execute(
                json!({"message": "m", "paths": ["a.txt"]}),
                &super::test_support::context(&plain),
            )
            .await
            .unwrap_err();
        assert!(error.to_string().contains("not a git repository"), "{error}");
    }

    #[tokio::test]
    async fn commit_validates_its_arguments_before_touching_the_index() {
        let repository = repository();
        commit(repository.path(), "a.txt", "1\n", "base");
        write(repository.path(), "a.txt", "2\n");
        let context = context(&repository);
        let many = (0..=MAX_COMMIT_PATHS).map(|index| format!("f{index}")).collect::<Vec<_>>();
        for (arguments, expected) in [
            (json!({"message": "  \n", "paths": ["a.txt"]}), "message must not be empty"),
            (json!({"message": "a\u{0}b", "paths": ["a.txt"]}), "NUL"),
            (
                json!({"message": "x".repeat(MAX_COMMIT_MESSAGE_BYTES + 1), "paths": ["a.txt"]}),
                "longer than",
            ),
            (json!({"message": "m", "paths": []}), "at least one"),
            (json!({"message": "m", "paths": many}), "at most 200 paths"),
            (json!({"message": "m", "paths": ["."]}), "workspace root"),
            (json!({"message": "m", "paths": ["a.txt", ""]}), "workspace root"),
            (json!({"message": "m"}), "missing field"),
            (json!({"paths": ["a.txt"]}), "missing field"),
            (json!({"message": "m", "paths": ["a.txt"], "amend": true}), "unknown field"),
            (json!({"message": "m", "paths": ["a.txt"], "all": true}), "unknown field"),
            (json!({"message": "m", "paths": ["a.txt"], "no_verify": true}), "unknown field"),
        ] {
            let message = invalid(&GitCommit.execute(arguments, &context).await.unwrap_err());
            assert!(message.contains(expected), "{message}");
        }
        for path in ["../outside.txt", "/etc/passwd"] {
            let error = GitCommit
                .execute(json!({"message": "m", "paths": ["a.txt", path]}), &context)
                .await
                .unwrap_err();
            assert!(matches!(error, ToolError::OutsideWorkspace(_)), "{error}");
        }
        // Nothing was staged or committed by any of the rejected calls.
        assert_eq!(git(repository.path(), &["status", "--porcelain"]), "M a.txt");
        assert_eq!(commit_count(repository.path()), 1);
    }

    #[tokio::test]
    async fn commit_works_on_an_unborn_branch() {
        let repository = repository();
        write(repository.path(), "first.txt", "hello\n");
        let output = GitCommit
            .execute(
                json!({"message": "Initial commit", "paths": ["first.txt"]}),
                &context(&repository),
            )
            .await
            .unwrap();
        assert_eq!(output.structured["branch"], "main");
        assert_eq!(commit_count(repository.path()), 1);
    }

    #[test]
    fn every_git_tool_has_a_strict_schema() {
        let specs =
            [GitLog.spec(), GitShow.spec(), GitBlame.spec(), GitBranch.spec(), GitCommit.spec()];
        let names = specs.iter().map(|spec| spec.name.as_str()).collect::<Vec<_>>();
        assert_eq!(names, ["git_log", "git_show", "git_blame", "git_branch", "git_commit"]);
        for spec in specs {
            assert_eq!(spec.input_schema["type"], "object", "{}", spec.name);
            assert_eq!(spec.input_schema["additionalProperties"], false, "{}", spec.name);
        }
    }
}
