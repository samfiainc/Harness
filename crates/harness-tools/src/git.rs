use std::ffi::OsStr;

use async_trait::async_trait;
use harness_core::ToolSpec;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::process::Command;

use crate::{
    Tool, ToolContext, ToolError, ToolOutput,
    fs::truncate_utf8,
    shell::{Capture, DEFAULT_KILL_GRACE, EnvPolicy, ProcessLimits, plan_timeout, run_process},
    tool::arguments,
};

pub struct GitStatus;
pub struct GitDiff;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct StatusArgs {
    path: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct DiffArgs {
    path: Option<String>,
    #[serde(default)]
    staged: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum DiffMode {
    Staged,
    Unstaged,
}

impl DiffMode {
    fn as_str(self) -> &'static str {
        match self {
            Self::Staged => "staged",
            Self::Unstaged => "unstaged",
        }
    }
}

#[async_trait]
impl Tool for GitStatus {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "git_status".into(),
            description: "Show the repository branch and staged, unstaged, and untracked changes without modifying the repository.".into(),
            input_schema: json!({
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "path": { "type": "string", "description": "Optional workspace-relative file or subtree" }
                }
            }),
        }
    }

    async fn execute(&self, value: Value, context: &ToolContext) -> Result<ToolOutput, ToolError> {
        let args: StatusArgs = arguments(value, "git_status")?;
        let path = workspace_path(context, args.path.as_deref())?;
        let output = run_git(
            context,
            &["status", "--porcelain=v1", "--branch", "--untracked-files=all"],
            path.as_deref(),
        )
        .await?;
        let truncated = output.truncated;
        Ok(output.with_structured(json!({
            "path": path.as_deref().unwrap_or(""),
            "truncated": truncated,
        })))
    }
}

#[async_trait]
impl Tool for GitDiff {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "git_diff".into(),
            description: "Show a read-only patch for unstaged changes (index to working tree) or staged changes (HEAD to index).".into(),
            input_schema: json!({
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "path": { "type": "string", "description": "Optional workspace-relative file or subtree" },
                    "staged": {
                        "type": "boolean",
                        "default": false,
                        "description": "Select staged changes; false explicitly selects unstaged changes"
                    }
                }
            }),
        }
    }

    async fn execute(&self, value: Value, context: &ToolContext) -> Result<ToolOutput, ToolError> {
        let args: DiffArgs = arguments(value, "git_diff")?;
        let path = workspace_path(context, args.path.as_deref())?;
        let mode = if args.staged { DiffMode::Staged } else { DiffMode::Unstaged };
        let mut git_args =
            vec!["diff", "--no-color", "--no-ext-diff", "--no-textconv", "--relative"];
        if mode == DiffMode::Staged {
            git_args.push("--cached");
        }
        let output = run_git(context, &git_args, path.as_deref()).await?;
        let truncated = output.truncated;
        Ok(output.with_structured(json!({
            "path": path.as_deref().unwrap_or(""),
            "mode": mode.as_str(),
            "staged": args.staged,
            "truncated": truncated,
        })))
    }
}

/// Resolve an optional model-supplied path to a workspace-relative pathspec.
///
/// `None` means the workspace root.
pub(crate) fn workspace_path(
    context: &ToolContext,
    path: Option<&str>,
) -> Result<Option<String>, ToolError> {
    let resolved = context.workspace.resolve(path.unwrap_or(""))?;
    let path = context.workspace.display_path(&resolved);
    Ok((!path.is_empty()).then_some(path))
}

/// How much of a failed command's standard error is retained.
const STDERR_BUDGET: usize = 8 * 1024;

/// The result of one Git invocation.
#[derive(Debug)]
pub(crate) struct GitCapture {
    pub(crate) success: bool,
    /// Standard output up to the capture limit, never containing an elision marker.
    pub(crate) stdout: String,
    /// Whether standard output exceeded the capture limit.
    pub(crate) truncated: bool,
    pub(crate) stderr: String,
}

impl GitCapture {
    /// The most useful explanation of a failure: standard error, else standard output.
    pub(crate) fn failure_detail(&self) -> String {
        let stderr = self.stderr.trim();
        let detail = if stderr.is_empty() { self.stdout.trim() } else { stderr };
        if detail.is_empty() { "git exited with an error".to_owned() } else { detail.to_owned() }
    }
}

/// Run Git in the workspace root with a hardened configuration and bounded capture.
///
/// Never prompts, pages or colourizes; ignores repository-location overrides from the
/// environment; credentials are scrubbed from the environment as for every other process.
/// A non-zero exit is reported through [`GitCapture::success`], not as an error.
pub(crate) async fn git_capture<S: AsRef<OsStr>>(
    context: &ToolContext,
    args: &[S],
    capture_limit: usize,
) -> Result<GitCapture, ToolError> {
    let mut command = Command::new("git");
    command
        .args([
            "--no-pager",
            "--no-optional-locks",
            "--literal-pathspecs",
            "-c",
            "color.ui=false",
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.pager=cat",
            "-c",
            "log.showSignature=false",
        ])
        .args(args)
        .current_dir(context.workspace.root());
    EnvPolicy::default().apply(&mut command, context.workspace.root());
    command
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_EDITOR", "true")
        .env("LC_ALL", "C")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_COMMON_DIR")
        .env_remove("GIT_OBJECT_DIRECTORY")
        .env_remove("GIT_ALTERNATE_OBJECT_DIRECTORIES");

    let (timeout, kill_grace) = plan_timeout(None, context.timeout, DEFAULT_KILL_GRACE);
    let limits = ProcessLimits {
        timeout,
        kill_grace,
        stdout: (capture_limit, 0),
        stderr: (STDERR_BUDGET / 2, STDERR_BUDGET / 2),
    };
    let outcome =
        run_process(command, "git", Capture::Separate, limits, &context.cancellation).await?;
    if outcome.timed_out {
        return Err(ToolError::Timeout(timeout.as_secs()));
    }
    Ok(GitCapture {
        success: outcome.status.success(),
        stdout: outcome.stdout.head().to_owned(),
        truncated: outcome.stdout.truncated(),
        stderr: outcome.stderr.text,
    })
}

/// Like [`git_capture`], but a non-zero exit becomes an error naming the subcommand.
pub(crate) async fn git_checked<S: AsRef<OsStr>>(
    context: &ToolContext,
    args: &[S],
    capture_limit: usize,
) -> Result<GitCapture, ToolError> {
    let capture = git_capture(context, args, capture_limit).await?;
    if capture.success {
        return Ok(capture);
    }
    let subcommand =
        args.first().map_or_else(String::new, |arg| arg.as_ref().to_string_lossy().into_owned());
    let (detail, _) = truncate_utf8(&capture.failure_detail(), context.max_output_bytes);
    Err(ToolError::Denied(format!("git {subcommand} failed: {detail}")))
}

async fn run_git(
    context: &ToolContext,
    args: &[&str],
    path: Option<&str>,
) -> Result<ToolOutput, ToolError> {
    // Always confine discovery to the selected workspace subtree, including when the
    // workspace itself is a subdirectory of a larger repository.
    let mut full = args.to_vec();
    full.extend(["--", path.unwrap_or(".")]);
    let capture = git_checked(context, &full, context.max_output_bytes.saturating_add(1)).await?;
    let (output, output_truncated) =
        truncate_utf8(capture.stdout.trim_end(), context.max_output_bytes);
    Ok(ToolOutput::text(output).truncated(capture.truncated || output_truncated))
}

#[cfg(test)]
mod tests {
    use std::{fs, path::Path, process::Command};

    use tempfile::{TempDir, tempdir};

    use super::*;
    use crate::Workspace;

    fn git(repository: &Path, args: &[&str]) {
        let output = Command::new("git")
            .args(args)
            .current_dir(repository)
            .output()
            .expect("git should be available for repository tests");
        assert!(
            output.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn repository() -> TempDir {
        let temp = tempdir().unwrap();
        git(temp.path(), &["init", "--quiet"]);
        git(temp.path(), &["config", "user.name", "Harness Tests"]);
        git(temp.path(), &["config", "user.email", "harness@example.invalid"]);
        temp
    }

    fn commit_file(repository: &Path, path: &str, contents: &str) {
        let path = repository.join(path);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(&path, contents).unwrap();
        git(repository, &["add", "--", path.strip_prefix(repository).unwrap().to_str().unwrap()]);
        git(repository, &["commit", "--quiet", "-m", "test fixture"]);
    }

    fn context(repository: &TempDir) -> ToolContext {
        ToolContext::new(Workspace::new(repository.path()).unwrap())
    }

    #[tokio::test]
    async fn status_reports_staged_unstaged_and_untracked_changes() {
        let repository = repository();
        commit_file(repository.path(), "tracked.txt", "base\n");
        fs::write(repository.path().join("tracked.txt"), "working\n").unwrap();
        fs::write(repository.path().join("staged.txt"), "staged\n").unwrap();
        git(repository.path(), &["add", "--", "staged.txt"]);
        fs::write(repository.path().join("untracked.txt"), "untracked\n").unwrap();

        let output = GitStatus.execute(json!({}), &context(&repository)).await.unwrap();
        assert!(output.output.starts_with("## "));
        assert!(output.output.lines().any(|line| line == " M tracked.txt"));
        assert!(output.output.lines().any(|line| line == "A  staged.txt"));
        assert!(output.output.lines().any(|line| line == "?? untracked.txt"));
        assert!(!output.truncated);
    }

    #[tokio::test]
    async fn diff_distinguishes_staged_and_unstaged_modes() {
        let repository = repository();
        commit_file(repository.path(), "indexed.txt", "staged base\n");
        commit_file(repository.path(), "unstaged.txt", "unstaged base\n");
        fs::write(repository.path().join("indexed.txt"), "staged change\n").unwrap();
        git(repository.path(), &["add", "--", "indexed.txt"]);
        fs::write(repository.path().join("unstaged.txt"), "unstaged change\n").unwrap();

        let context = context(&repository);
        let unstaged = GitDiff.execute(json!({}), &context).await.unwrap();
        assert!(unstaged.output.contains("unstaged.txt"));
        assert!(unstaged.output.contains("+unstaged change"));
        assert!(!unstaged.output.contains("indexed.txt"));
        assert_eq!(unstaged.structured["mode"], "unstaged");

        let staged = GitDiff.execute(json!({"staged":true}), &context).await.unwrap();
        assert!(staged.output.contains("indexed.txt"));
        assert!(staged.output.contains("+staged change"));
        assert!(!staged.output.contains("unstaged.txt"));
        assert_eq!(staged.structured["mode"], "staged");
    }

    #[tokio::test]
    async fn paths_are_scoped_validated_and_never_interpreted_as_git_options() {
        let repository = repository();
        commit_file(repository.path(), "nested/file.txt", "nested base\n");
        commit_file(repository.path(), "outside.txt", "outside base\n");
        fs::write(repository.path().join("nested/file.txt"), "nested change\n").unwrap();
        fs::write(repository.path().join("outside.txt"), "outside change\n").unwrap();

        let context = context(&repository);
        let output = GitDiff.execute(json!({"path":"nested"}), &context).await.unwrap();
        assert!(output.output.contains("nested change"));
        assert!(!output.output.contains("outside change"));

        let output = GitDiff.execute(json!({"path":":(top)outside.txt"}), &context).await.unwrap();
        assert!(output.output.is_empty());
        let output =
            GitDiff.execute(json!({"path":"--output=injected.patch"}), &context).await.unwrap();
        assert!(output.output.is_empty());
        assert!(!repository.path().join("injected.patch").exists());
        assert!(GitDiff.execute(json!({"path":"../outside.txt"}), &context).await.is_err());
        assert!(GitStatus.execute(json!({"path":"/etc"}), &context).await.is_err());
    }

    #[tokio::test]
    async fn subdirectory_workspace_does_not_report_outer_repository_changes() {
        let repository = repository();
        commit_file(repository.path(), "nested/file.txt", "nested base\n");
        commit_file(repository.path(), "outside.txt", "outside base\n");
        fs::write(repository.path().join("nested/file.txt"), "nested change\n").unwrap();
        fs::write(repository.path().join("outside.txt"), "outside change\n").unwrap();
        let workspace = Workspace::new(repository.path().join("nested")).unwrap();
        let context = ToolContext::new(workspace);

        let output = GitDiff.execute(json!({}), &context).await.unwrap();
        assert!(output.output.contains("nested change"));
        assert!(output.output.contains("diff --git a/file.txt b/file.txt"));
        assert!(!output.output.contains("outside change"));
    }

    #[tokio::test]
    async fn large_diffs_are_drained_and_bounded() {
        let repository = repository();
        let original = (0..2_000).map(|line| format!("original {line}\n")).collect::<String>();
        commit_file(repository.path(), "large.txt", &original);
        let changed = (0..2_000).map(|line| format!("changed {line}\n")).collect::<String>();
        fs::write(repository.path().join("large.txt"), changed).unwrap();

        let mut context = context(&repository);
        context.max_output_bytes = 256;
        let output = GitDiff.execute(json!({}), &context).await.unwrap();
        assert!(output.truncated);
        assert_eq!(output.structured["truncated"], true);
        assert!(output.output.len() < 512);
        assert!(output.output.contains("output truncated"));
    }

    #[tokio::test]
    async fn pre_cancelled_execution_does_not_run_git() {
        let repository = repository();
        let context = context(&repository);
        context.cancellation.cancel();
        let error = GitStatus.execute(json!({}), &context).await.unwrap_err();
        assert!(matches!(error, ToolError::Cancelled));
    }

    #[tokio::test]
    async fn non_repository_errors_are_actionable() {
        let temp = tempdir().unwrap();
        let error = GitStatus.execute(json!({}), &context(&temp)).await.unwrap_err();
        assert!(error.to_string().contains("git status failed"));
    }

    #[test]
    fn standard_registry_contains_both_git_tools() {
        let registry = crate::standard_registry();
        assert!(registry.contains("git_status"));
        assert!(registry.contains("git_diff"));
    }
}
