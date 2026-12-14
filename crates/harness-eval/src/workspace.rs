//! Isolated per-attempt workspaces and the diff an attempt leaves behind.
//!
//! Every attempt gets a fresh directory materialised from the task's
//! [`WorkspaceSource`]. Its starting state is recorded in a *snapshot
//! repository* that lives outside the workspace, so the agent can neither see
//! nor alter the baseline, and the workspace's own `.git` (if the task has
//! one) is left exactly as the task defined it. The final diff and the list
//! of changed files are computed against that snapshot.

use std::{
    path::{Path, PathBuf},
    time::Duration,
};

use serde::{Deserialize, Serialize};
use tokio::process::Command;
use tokio_util::sync::CancellationToken;

use crate::{
    EvalError,
    manifest::validate_relative_path,
    process::{self, DEFAULT_OUTPUT_LIMIT_BYTES},
};

/// Deadline for each setup or snapshot command.
const SETUP_TIMEOUT: Duration = Duration::from_secs(300);
/// The changed-file list is refused beyond this size instead of being read.
const MAX_NAME_STATUS_BYTES: u64 = 4 * 1024 * 1024;
/// Default cap on the stored final diff.
pub const DEFAULT_MAX_DIFF_BYTES: u64 = 8 * 1024 * 1024;

/// Where an attempt's starting files come from.
///
/// Relative paths are resolved against the task directory. Nothing is ever
/// fetched from a network: a `git` source must be a local repository.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum WorkspaceSource {
    /// An empty directory.
    #[default]
    Empty,
    /// A copy of a directory tree.
    Fixture {
        path: PathBuf,
        /// Also make the copy a Git repository with one baseline commit, for
        /// tasks that exercise Git itself.
        #[serde(default)]
        init_git: bool,
    },
    /// The contents of a tar archive (anything `tar -xf` reads), extracted
    /// into a new Git repository with one baseline commit.
    Tarball { path: PathBuf },
    /// A new Git repository with the patch applied and committed as the
    /// baseline. The patch must create every file it mentions.
    Patch { path: PathBuf },
    /// A local Git repository cloned and checked out at `commit`.
    Git { repository: PathBuf, commit: String },
}

/// How one file differs from the attempt's starting state.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChangeKind {
    Added,
    Modified,
    Deleted,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChangedFile {
    /// Workspace-relative path with `/` separators.
    pub path: String,
    pub change: ChangeKind,
}

/// What an attempt changed, as recorded next to its result.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DiffSummary {
    pub changed_files: Vec<ChangedFile>,
    /// Size of the full diff, before any truncation of the stored file.
    pub diff_bytes: u64,
    /// Whether the stored diff file was cut at the configured limit.
    pub truncated: bool,
}

impl WorkspaceSource {
    /// Check the source's structure. With `require_relative`, every path must
    /// be a normalized relative path (the rule for manifests on disk).
    pub fn validate(&self, require_relative: bool) -> Result<(), EvalError> {
        let check = |path: &Path, field: &str| {
            if require_relative {
                validate_relative_path(path, field)
            } else if path.as_os_str().is_empty() {
                Err(EvalError::invalid("workspace source", format!("{field} must not be empty")))
            } else {
                Ok(())
            }
        };
        match self {
            Self::Empty => Ok(()),
            Self::Fixture { path, .. } => check(path, "fixture path"),
            Self::Tarball { path } => check(path, "tarball path"),
            Self::Patch { path } => check(path, "patch path"),
            Self::Git { repository, commit } => {
                if repository.as_os_str().is_empty() {
                    return Err(EvalError::invalid("workspace source", "repository is empty"));
                }
                let valid = !commit.is_empty()
                    && !commit.starts_with('-')
                    && commit.bytes().all(|byte| {
                        byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-' | b'/')
                    });
                if valid {
                    Ok(())
                } else {
                    Err(EvalError::invalid(
                        "workspace source",
                        format!("commit {commit:?} is not a plain revision name"),
                    ))
                }
            }
        }
    }

    /// Programs that must be on `PATH` to materialise this source.
    #[must_use]
    pub fn required_programs(&self) -> &'static [&'static str] {
        match self {
            Self::Empty | Self::Fixture { init_git: false, .. } => &[],
            Self::Fixture { init_git: true, .. } | Self::Patch { .. } | Self::Git { .. } => {
                &["git"]
            }
            Self::Tarball { .. } => &["git", "tar"],
        }
    }

    /// The local path this source reads, resolved against `task_dir`.
    #[must_use]
    pub fn resolved_path(&self, task_dir: &Path) -> Option<PathBuf> {
        match self {
            Self::Empty => None,
            Self::Fixture { path, .. } | Self::Tarball { path } | Self::Patch { path } => {
                Some(task_dir.join(path))
            }
            Self::Git { repository, .. } => Some(task_dir.join(repository)),
        }
    }
}

/// A materialised workspace and the snapshot of its starting state.
#[derive(Clone, Debug)]
pub struct PreparedWorkspace {
    path: PathBuf,
    snapshot_git_dir: PathBuf,
}

/// Insulate a command from the user's Git configuration, identity and hooks.
fn insulate(command: &mut Command) {
    command
        .env("GIT_CONFIG_GLOBAL", null_device())
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_AUTHOR_NAME", "Harness Eval")
        .env("GIT_AUTHOR_EMAIL", "eval@harness.invalid")
        .env("GIT_COMMITTER_NAME", "Harness Eval")
        .env("GIT_COMMITTER_EMAIL", "eval@harness.invalid")
        .env("GIT_AUTHOR_DATE", "2000-01-01T00:00:00Z")
        .env("GIT_COMMITTER_DATE", "2000-01-01T00:00:00Z")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE");
}

/// A `git` invocation insulated from the user's configuration and hooks.
fn git(directory: &Path) -> Command {
    let mut command = Command::new("git");
    insulate(&mut command);
    command.current_dir(directory);
    for setting in [
        "core.autocrlf=false",
        "commit.gpgsign=false",
        "core.fsmonitor=false",
        "gc.auto=0",
        "init.defaultBranch=main",
        "advice.addEmbeddedRepo=false",
    ] {
        command.args(["-c", setting]);
    }
    command.arg("-c").arg(format!("core.hooksPath={}", null_device()));
    command
}

const fn null_device() -> &'static str {
    if cfg!(windows) { "NUL" } else { "/dev/null" }
}

async fn run(
    command: Command,
    what: &str,
    cancellation: &CancellationToken,
) -> Result<(), EvalError> {
    let run =
        process::run_bounded(command, SETUP_TIMEOUT, cancellation, DEFAULT_OUTPUT_LIMIT_BYTES)
            .await;
    if run.succeeded() { Ok(()) } else { Err(failed(format!("{what} {}", run.failure_summary()))) }
}

impl PreparedWorkspace {
    /// Create `workspace` from `source` and snapshot its starting state under
    /// `snapshot`. Both directories must not exist yet.
    pub async fn prepare(
        source: &WorkspaceSource,
        task_dir: &Path,
        workspace: &Path,
        snapshot: &Path,
        cancellation: &CancellationToken,
    ) -> Result<Self, EvalError> {
        for directory in [workspace, snapshot] {
            tokio::fs::create_dir_all(directory)
                .await
                .map_err(|error| EvalError::io(directory, error))?;
        }
        // Resolve links (for example /tmp on macOS) so tools that canonicalise
        // paths agree with the runner about where the workspace is.
        let workspace = tokio::fs::canonicalize(workspace)
            .await
            .map_err(|error| EvalError::io(workspace, error))?;

        match source {
            WorkspaceSource::Empty => {}
            WorkspaceSource::Fixture { path, init_git } => {
                let from = task_dir.join(path);
                let to = workspace.clone();
                let shown = from.display().to_string();
                tokio::task::spawn_blocking(move || copy_tree(&from, &to))
                    .await
                    .map_err(|error| failed(format!("copying the fixture panicked: {error}")))?
                    .map_err(|error| failed(format!("cannot copy fixture {shown}: {error}")))?;
                if *init_git {
                    commit_baseline(&workspace, cancellation).await?;
                }
            }
            WorkspaceSource::Tarball { path } => {
                let archive = absolute(&task_dir.join(path))?;
                let mut tar = Command::new("tar");
                tar.arg("-xf").arg(&archive).arg("-C").arg(&workspace);
                run(tar, "extracting the tarball", cancellation).await?;
                commit_baseline(&workspace, cancellation).await?;
            }
            WorkspaceSource::Patch { path } => {
                let patch = absolute(&task_dir.join(path))?;
                let mut init = git(&workspace);
                init.args(["init", "--quiet"]);
                run(init, "git init", cancellation).await?;
                let mut apply = git(&workspace);
                apply.args(["apply", "--whitespace=nowarn"]).arg(&patch);
                run(apply, "applying the patch", cancellation).await?;
                commit_baseline(&workspace, cancellation).await?;
            }
            WorkspaceSource::Git { repository, commit } => {
                let repository = task_dir.join(repository);
                if !repository.is_dir() {
                    return Err(failed(format!(
                        "{} is not a local directory; the runner never clones from a network",
                        repository.display()
                    )));
                }
                let repository = absolute(&repository)?;
                let parent = workspace.parent().unwrap_or(&workspace).to_path_buf();
                let mut clone = git(&parent);
                // The directory already exists and is empty, which clone accepts.
                clone
                    .args(["clone", "--quiet", "--no-hardlinks", "--no-checkout"])
                    .arg(&repository)
                    .arg(&workspace);
                run(clone, "git clone", cancellation).await?;
                let mut checkout = git(&workspace);
                checkout.args(["checkout", "--quiet", "--detach", commit.as_str()]);
                run(checkout, "git checkout", cancellation).await?;
            }
        }

        let mut init = git(snapshot);
        init.args(["init", "--quiet"]);
        run(init, "creating the snapshot repository", cancellation).await?;
        let prepared = Self { path: workspace, snapshot_git_dir: snapshot.join(".git") };
        prepared.stage(cancellation).await?;
        let mut commit = prepared.snapshot_git();
        commit.args(["commit", "--quiet", "--allow-empty", "--no-verify", "-m", "baseline"]);
        run(commit, "recording the baseline", cancellation).await?;
        Ok(prepared)
    }

    /// The workspace directory, with symbolic links resolved.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }
}

/// Make `workspace` a Git repository whose first commit is its current state.
async fn commit_baseline(
    workspace: &Path,
    cancellation: &CancellationToken,
) -> Result<(), EvalError> {
    if !workspace.join(".git").exists() {
        let mut init = git(workspace);
        init.args(["init", "--quiet"]);
        run(init, "git init", cancellation).await?;
    }
    let mut add = git(workspace);
    add.args(["add", "--all"]);
    run(add, "git add", cancellation).await?;
    let mut commit = git(workspace);
    commit.args(["commit", "--quiet", "--allow-empty", "--no-verify", "-m", "baseline"]);
    run(commit, "git commit", cancellation).await
}

impl PreparedWorkspace {
    fn snapshot_git(&self) -> Command {
        let mut command = git(&self.path);
        command.arg("--git-dir").arg(&self.snapshot_git_dir).arg("--work-tree").arg(&self.path);
        command
    }

    async fn stage(&self, cancellation: &CancellationToken) -> Result<(), EvalError> {
        let mut add = self.snapshot_git();
        add.args(["add", "--all"]);
        run(add, "staging the workspace", cancellation).await
    }

    /// Write the attempt's full diff to `diff_path` and list what changed.
    ///
    /// Files ignored by the workspace's `.gitignore` are not part of the
    /// diff unless they existed at the start. The stored diff is cut at
    /// `max_diff_bytes`; the changed-file list is never truncated.
    pub async fn diff(
        &self,
        diff_path: &Path,
        max_diff_bytes: u64,
        cancellation: &CancellationToken,
    ) -> Result<DiffSummary, EvalError> {
        self.stage(cancellation).await?;
        let names_path = diff_path.with_extension("names.tmp");
        let common = ["diff", "--cached", "--no-color", "--no-ext-diff", "--no-renames"];

        let mut names = self.snapshot_git();
        names.args(common).args(["--name-status", "-z"]).arg(output_flag(&names_path)).arg("HEAD");
        run(names, "listing changed files", cancellation).await?;
        let listed = read_capped(&names_path, MAX_NAME_STATUS_BYTES).await;
        let _ = tokio::fs::remove_file(&names_path).await;
        let changed_files = parse_name_status(&listed?)?;

        let mut diff = self.snapshot_git();
        diff.args(common).arg("--binary").arg(output_flag(diff_path)).arg("HEAD");
        run(diff, "writing the diff", cancellation).await?;
        let io = |error: std::io::Error| EvalError::io(diff_path, error);
        let diff_bytes = tokio::fs::metadata(diff_path).await.map_err(io)?.len();
        let truncated = diff_bytes > max_diff_bytes;
        if truncated {
            let file =
                tokio::fs::OpenOptions::new().write(true).open(diff_path).await.map_err(io)?;
            file.set_len(max_diff_bytes).await.map_err(io)?;
            file.sync_all().await.map_err(io)?;
        }
        Ok(DiffSummary { changed_files, diff_bytes, truncated })
    }
}

fn output_flag(path: &Path) -> std::ffi::OsString {
    let mut flag = std::ffi::OsString::from("--output=");
    flag.push(path);
    flag
}

async fn read_capped(path: &Path, limit: u64) -> Result<Vec<u8>, EvalError> {
    let size = tokio::fs::metadata(path).await.map_err(|error| EvalError::io(path, error))?.len();
    if size > limit {
        return Err(failed(format!(
            "the list of changed files is {size} bytes, above the {limit} byte limit"
        )));
    }
    tokio::fs::read(path).await.map_err(|error| EvalError::io(path, error))
}

/// Parse `git diff --name-status -z --no-renames`: `STATUS NUL PATH NUL ...`.
fn parse_name_status(bytes: &[u8]) -> Result<Vec<ChangedFile>, EvalError> {
    let mut fields = bytes.split(|byte| *byte == 0).filter(|field| !field.is_empty());
    let mut changed = Vec::new();
    while let Some(status) = fields.next() {
        let path =
            fields.next().ok_or_else(|| failed("the changed-file list ended inside an entry"))?;
        let change = match status.first() {
            Some(b'A') => ChangeKind::Added,
            Some(b'D') => ChangeKind::Deleted,
            // Modified, type-changed, and anything Git may add later.
            Some(_) => ChangeKind::Modified,
            None => return Err(failed("the changed-file list has an empty status")),
        };
        changed.push(ChangedFile { path: String::from_utf8_lossy(path).into_owned(), change });
    }
    changed.sort_by(|left, right| left.path.cmp(&right.path));
    Ok(changed)
}

fn absolute(path: &Path) -> Result<PathBuf, EvalError> {
    std::path::absolute(path).map_err(|error| EvalError::io(path, error))
}

fn failed(message: impl Into<String>) -> EvalError {
    EvalError::Workspace(message.into())
}

/// Copy a directory tree. Symbolic links are recreated, never followed, so a
/// fixture cannot pull files from outside itself into a workspace.
fn copy_tree(from: &Path, to: &Path) -> std::io::Result<()> {
    let metadata = std::fs::symlink_metadata(from)?;
    if !metadata.is_dir() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::NotADirectory,
            "the fixture is not a directory",
        ));
    }
    std::fs::create_dir_all(to)?;
    let mut pending = vec![(from.to_path_buf(), to.to_path_buf())];
    while let Some((source, destination)) = pending.pop() {
        for entry in std::fs::read_dir(&source)? {
            let entry = entry?;
            let target = destination.join(entry.file_name());
            let file_type = entry.file_type()?;
            if file_type.is_dir() {
                std::fs::create_dir(&target)?;
                pending.push((entry.path(), target));
            } else if file_type.is_symlink() {
                copy_link(&entry.path(), &target)?;
            } else {
                std::fs::copy(entry.path(), &target)?;
            }
        }
    }
    Ok(())
}

#[cfg(unix)]
fn copy_link(from: &Path, to: &Path) -> std::io::Result<()> {
    std::os::unix::fs::symlink(std::fs::read_link(from)?, to)
}

#[cfg(not(unix))]
fn copy_link(from: &Path, _to: &Path) -> std::io::Result<()> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        format!("symbolic link {} cannot be copied on this platform", from.display()),
    ))
}

#[cfg(all(test, unix))]
mod tests {
    use tempfile::{TempDir, tempdir};

    use super::*;

    struct Scratch {
        root: TempDir,
        cancellation: CancellationToken,
    }

    impl Scratch {
        fn new() -> Self {
            Self { root: tempdir().unwrap(), cancellation: CancellationToken::new() }
        }

        fn task_dir(&self) -> PathBuf {
            let path = self.root.path().join("task");
            std::fs::create_dir_all(&path).unwrap();
            path
        }

        fn write(&self, relative: &str, contents: &str) {
            let path = self.task_dir().join(relative);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, contents).unwrap();
        }

        async fn prepare(&self, source: &WorkspaceSource) -> Result<PreparedWorkspace, String> {
            PreparedWorkspace::prepare(
                source,
                &self.task_dir(),
                &self.root.path().join("workspace"),
                &self.root.path().join("snapshot"),
                &self.cancellation,
            )
            .await
            .map_err(|error| error.to_string())
        }

        async fn diff(&self, prepared: &PreparedWorkspace) -> (DiffSummary, String) {
            let path = self.root.path().join("final.diff");
            let summary = prepared.diff(&path, DEFAULT_MAX_DIFF_BYTES, &self.cancellation).await;
            (summary.unwrap(), std::fs::read_to_string(path).unwrap())
        }

        async fn sh(&self, directory: &Path, script: &str) {
            let mut shell = Command::new("sh");
            insulate(&mut shell);
            shell.current_dir(directory).args(["-c", script]);
            run(shell, "test helper", &self.cancellation).await.unwrap();
        }
    }

    fn fixture() -> WorkspaceSource {
        WorkspaceSource::Fixture { path: "fixture".into(), init_git: false }
    }

    #[tokio::test]
    async fn fixture_copies_are_isolated_and_diffed_against_the_baseline() {
        let scratch = Scratch::new();
        scratch.write("fixture/src/lib.rs", "fn a() {}\n");
        scratch.write("fixture/keep.txt", "keep\n");
        scratch.write("fixture/remove.txt", "remove\n");
        let prepared = scratch.prepare(&fixture()).await.unwrap();
        assert!(!prepared.path.join(".git").exists(), "the snapshot lives outside the workspace");

        let (summary, diff) = scratch.diff(&prepared).await;
        assert_eq!(summary, DiffSummary::default());
        assert!(diff.is_empty());

        std::fs::write(prepared.path.join("src/lib.rs"), "fn b() {}\n").unwrap();
        std::fs::write(prepared.path.join("new.txt"), "new\n").unwrap();
        std::fs::remove_file(prepared.path.join("remove.txt")).unwrap();
        let (summary, diff) = scratch.diff(&prepared).await;
        assert_eq!(
            summary.changed_files,
            vec![
                ChangedFile { path: "new.txt".into(), change: ChangeKind::Added },
                ChangedFile { path: "remove.txt".into(), change: ChangeKind::Deleted },
                ChangedFile { path: "src/lib.rs".into(), change: ChangeKind::Modified },
            ]
        );
        assert!(diff.contains("-fn a() {}"));
        assert!(diff.contains("+fn b() {}"));
        assert_eq!(summary.diff_bytes, diff.len() as u64);
        assert!(!summary.truncated);
        // The source fixture is untouched.
        assert_eq!(
            std::fs::read_to_string(scratch.task_dir().join("fixture/src/lib.rs")).unwrap(),
            "fn a() {}\n"
        );
    }

    #[tokio::test]
    async fn ignored_files_are_not_changes_and_odd_names_survive() {
        let scratch = Scratch::new();
        scratch.write("fixture/.gitignore", "target/\n");
        scratch.write("fixture/a.txt", "a\n");
        let prepared = scratch.prepare(&fixture()).await.unwrap();
        std::fs::create_dir(prepared.path.join("target")).unwrap();
        std::fs::write(prepared.path.join("target/build.o"), "binary").unwrap();
        std::fs::write(prepared.path.join("with space é.txt"), "x").unwrap();
        let (summary, _) = scratch.diff(&prepared).await;
        assert_eq!(
            summary.changed_files,
            vec![ChangedFile { path: "with space é.txt".into(), change: ChangeKind::Added }]
        );
    }

    #[tokio::test]
    async fn stored_diffs_are_truncated_at_the_limit() {
        let scratch = Scratch::new();
        scratch.write("fixture/a.txt", "a\n");
        let prepared = scratch.prepare(&fixture()).await.unwrap();
        std::fs::write(prepared.path.join("big.txt"), "line\n".repeat(2_000)).unwrap();
        let path = scratch.root.path().join("final.diff");
        let summary = prepared.diff(&path, 256, &scratch.cancellation).await.unwrap();
        assert!(summary.truncated);
        assert!(summary.diff_bytes > 256);
        assert_eq!(std::fs::metadata(&path).unwrap().len(), 256);
        assert_eq!(summary.changed_files.len(), 1);
    }

    #[tokio::test]
    async fn git_initialised_fixtures_keep_their_own_repository() {
        let scratch = Scratch::new();
        scratch.write("fixture/a.txt", "a\n");
        let source = WorkspaceSource::Fixture { path: "fixture".into(), init_git: true };
        let prepared = scratch.prepare(&source).await.unwrap();
        assert!(prepared.path.join(".git").is_dir());
        // A commit made by the agent does not hide the change from the diff.
        scratch
            .sh(&prepared.path, "echo b > a.txt && git add a.txt && git commit -qm change")
            .await;
        let (summary, diff) = scratch.diff(&prepared).await;
        assert_eq!(
            summary.changed_files,
            vec![ChangedFile { path: "a.txt".into(), change: ChangeKind::Modified }]
        );
        assert!(diff.contains("+b"));
    }

    #[tokio::test]
    async fn patch_and_tarball_sources_become_committed_repositories() {
        let scratch = Scratch::new();
        scratch.write(
            "seed.patch",
            "diff --git a/hello.txt b/hello.txt\nnew file mode 100644\n--- /dev/null\n+++ \
             b/hello.txt\n@@ -0,0 +1 @@\n+hello\n",
        );
        let prepared =
            scratch.prepare(&WorkspaceSource::Patch { path: "seed.patch".into() }).await.unwrap();
        assert_eq!(std::fs::read_to_string(prepared.path.join("hello.txt")).unwrap(), "hello\n");
        assert!(prepared.path.join(".git").is_dir());
        let (summary, _) = scratch.diff(&prepared).await;
        assert!(summary.changed_files.is_empty());

        let scratch = Scratch::new();
        scratch.write("content/dir/file.txt", "packed\n");
        scratch.sh(&scratch.task_dir(), "tar -cf seed.tar -C content .").await;
        let prepared =
            scratch.prepare(&WorkspaceSource::Tarball { path: "seed.tar".into() }).await.unwrap();
        assert_eq!(
            std::fs::read_to_string(prepared.path.join("dir/file.txt")).unwrap(),
            "packed\n"
        );
        assert!(prepared.path.join(".git").is_dir());
    }

    #[tokio::test]
    async fn git_sources_check_out_a_local_commit_and_refuse_remote_ones() {
        let scratch = Scratch::new();
        scratch.write("origin/file.txt", "one\n");
        let origin = scratch.task_dir().join("origin");
        scratch
            .sh(
                &origin,
                "git init -q && git add -A && git commit -qm one && git tag first \
                 && echo two > file.txt && git commit -qam two",
            )
            .await;
        let source = WorkspaceSource::Git { repository: "origin".into(), commit: "first".into() };
        let prepared = scratch.prepare(&source).await.unwrap();
        assert_eq!(std::fs::read_to_string(prepared.path.join("file.txt")).unwrap(), "one\n");

        let scratch = Scratch::new();
        let remote = WorkspaceSource::Git {
            repository: "https://example.invalid/repo.git".into(),
            commit: "main".into(),
        };
        let error = scratch.prepare(&remote).await.unwrap_err();
        assert!(error.contains("never clones from a network"), "{error}");
    }

    #[tokio::test]
    async fn setup_failures_are_actionable() {
        let scratch = Scratch::new();
        let error = scratch.prepare(&fixture()).await.unwrap_err();
        assert!(error.contains("cannot copy fixture"), "{error}");

        let scratch = Scratch::new();
        scratch.write("bad.patch", "this is not a patch\n");
        let error = scratch
            .prepare(&WorkspaceSource::Patch { path: "bad.patch".into() })
            .await
            .unwrap_err();
        assert!(error.contains("applying the patch"), "{error}");
    }

    #[test]
    fn sources_validate_paths_and_revisions() {
        assert!(fixture().validate(true).is_ok());
        let escaping = WorkspaceSource::Fixture { path: "../other".into(), init_git: false };
        assert!(escaping.validate(true).is_err());
        assert!(escaping.validate(false).is_ok());
        let option = WorkspaceSource::Git { repository: "/repo".into(), commit: "--upload".into() };
        assert!(option.validate(false).is_err());
        let sha = WorkspaceSource::Git {
            repository: "/repo".into(),
            commit: "0123456789abcdef0123456789abcdef01234567".into(),
        };
        assert!(sha.validate(false).is_ok());
        assert_eq!(sha.required_programs(), ["git"]);
        assert!(WorkspaceSource::Empty.required_programs().is_empty());
    }

    #[test]
    fn name_status_parsing_rejects_truncated_input() {
        assert!(parse_name_status(b"").unwrap().is_empty());
        assert!(parse_name_status(b"M\0").is_err());
        let parsed = parse_name_status(b"T\0b\0A\0a\0").unwrap();
        assert_eq!(parsed[0].path, "a");
        assert_eq!(parsed[1].change, ChangeKind::Modified);
    }

    #[test]
    fn copy_tree_recreates_links_without_following_them() {
        let root = tempdir().unwrap();
        let outside = root.path().join("outside.txt");
        std::fs::write(&outside, "outside").unwrap();
        let from = root.path().join("from");
        std::fs::create_dir(&from).unwrap();
        std::os::unix::fs::symlink(&outside, from.join("link")).unwrap();
        let to = root.path().join("to");
        copy_tree(&from, &to).unwrap();
        assert!(std::fs::symlink_metadata(to.join("link")).unwrap().file_type().is_symlink());
        assert!(copy_tree(&outside, &root.path().join("x")).is_err());
    }
}
