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
    git::{git_checked, workspace_path},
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
}
