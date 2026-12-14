use std::process::Stdio;

use async_trait::async_trait;
use harness_core::ToolSpec;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    process::Command,
};

use crate::{Tool, ToolContext, ToolError, ToolOutput, fs::truncate_utf8, tool::arguments};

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

#[derive(Debug)]
struct Captured {
    bytes: Vec<u8>,
    truncated: bool,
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

fn workspace_path(context: &ToolContext, path: Option<&str>) -> Result<Option<String>, ToolError> {
    let resolved = context.workspace.resolve(path.unwrap_or(""))?;
    let path = context.workspace.display_path(&resolved);
    Ok((!path.is_empty()).then_some(path))
}

async fn run_git(
    context: &ToolContext,
    args: &[&str],
    path: Option<&str>,
) -> Result<ToolOutput, ToolError> {
    if context.cancellation.is_cancelled() {
        return Err(ToolError::Cancelled);
    }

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
        ])
        .args(args)
        // Always confine discovery to the selected workspace subtree, including
        // when the workspace itself is a subdirectory of a larger repository.
        .arg("--")
        .arg(path.unwrap_or("."))
        .current_dir(context.workspace.root())
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("LC_ALL", "C")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_COMMON_DIR")
        .env_remove("GIT_OBJECT_DIRECTORY")
        .env_remove("GIT_ALTERNATE_OBJECT_DIRECTORIES")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let mut child = command.spawn().map_err(|error| ToolError::io("git", error))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| ToolError::Denied("failed to capture git stdout".into()))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| ToolError::Denied("failed to capture git stderr".into()))?;
    let capture_limit = context.max_output_bytes.saturating_add(1);
    let stdout_task = tokio::spawn(capture_limited(stdout, capture_limit));
    let stderr_task = tokio::spawn(capture_limited(stderr, capture_limit));

    let status = tokio::select! {
        biased;
        () = context.cancellation.cancelled() => {
            child.kill().await.map_err(|error| ToolError::io("git", error))?;
            return Err(ToolError::Cancelled);
        }
        status = child.wait() => status.map_err(|error| ToolError::io("git", error))?,
    };
    let stdout = stdout_task
        .await
        .map_err(|error| ToolError::Denied(format!("git stdout capture failed: {error}")))?
        .map_err(|error| ToolError::io("git stdout", error))?;
    let stderr = stderr_task
        .await
        .map_err(|error| ToolError::Denied(format!("git stderr capture failed: {error}")))?
        .map_err(|error| ToolError::io("git stderr", error))?;

    if !status.success() {
        let detail = String::from_utf8_lossy(&stderr.bytes);
        let detail = detail.trim();
        let detail =
            if detail.is_empty() { format!("git exited with {status}") } else { detail.to_owned() };
        let (detail, _) = truncate_utf8(&detail, context.max_output_bytes);
        return Err(ToolError::Denied(format!("git {} failed: {detail}", args[0])));
    }

    let text = String::from_utf8_lossy(&stdout.bytes);
    let (output, output_truncated) = truncate_utf8(text.trim_end(), context.max_output_bytes);
    Ok(ToolOutput::text(output).truncated(stdout.truncated || output_truncated))
}

async fn capture_limited<R>(mut reader: R, limit: usize) -> std::io::Result<Captured>
where
    R: AsyncRead + Unpin,
{
    let mut retained = Vec::with_capacity(limit.min(8192));
    let mut truncated = false;
    let mut buffer = [0_u8; 8192];
    loop {
        let read = reader.read(&mut buffer).await?;
        if read == 0 {
            break;
        }
        let remaining = limit.saturating_sub(retained.len());
        retained.extend_from_slice(&buffer[..read.min(remaining)]);
        truncated |= read > remaining;
    }
    Ok(Captured { bytes: retained, truncated })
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
