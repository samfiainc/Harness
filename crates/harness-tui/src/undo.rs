//! A [`CommandHandler`] that implements `/undo` with the runtime's file checkpoints.

use std::{collections::HashSet, path::PathBuf, sync::Mutex};

use async_trait::async_trait;
use harness_core::{RunId, Session};
use harness_tools::{Checkpoint, Workspace};

use crate::{Command, CommandHandler, CommandOutcome};

/// Files named individually in the confirmation before the rest are counted.
const MAX_LISTED_FILES: usize = 6;

/// Rolls the workspace back run by run using checkpoints stored under `root` — the same
/// directory given to [`Agent::with_checkpoint_root`](harness_runtime::Agent::with_checkpoint_root).
///
/// Each `/undo` restores the newest checkpoint that has not been undone yet, so repeated
/// use walks backwards through earlier runs. A checkpoint is never forced: if a file was
/// edited after the run, the rollback is refused and nothing is changed. All other
/// runtime commands report as not available.
#[derive(Debug)]
pub struct CheckpointCommands {
    root: PathBuf,
    undone: Mutex<HashSet<RunId>>,
}

impl CheckpointCommands {
    #[must_use]
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into(), undone: Mutex::new(HashSet::new()) }
    }

    fn is_undone(&self, id: RunId) -> bool {
        self.undone.lock().is_ok_and(|undone| undone.contains(&id))
    }

    async fn undo(&self, session: &Session) -> CommandOutcome {
        let workspace = match Workspace::new(&session.workspace) {
            Ok(workspace) => workspace,
            Err(error) => return CommandOutcome::Failed(error.to_string()),
        };
        let checkpoints = match Checkpoint::list(&self.root, &workspace).await {
            Ok(checkpoints) => checkpoints,
            Err(error) => return CommandOutcome::Failed(error.to_string()),
        };
        // Newest first; runs that changed no files have nothing to restore.
        let Some(target) = checkpoints
            .into_iter()
            .find(|checkpoint| checkpoint.file_count > 0 && !self.is_undone(checkpoint.id))
        else {
            return CommandOutcome::Failed("there is no checkpoint left to roll back to".into());
        };
        match Checkpoint::restore(&self.root, &workspace, target.id, false).await {
            Ok(report) => {
                if let Ok(mut undone) = self.undone.lock() {
                    undone.insert(target.id);
                }
                let mut files = report
                    .restored
                    .iter()
                    .take(MAX_LISTED_FILES)
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(", ");
                if report.restored.len() > MAX_LISTED_FILES {
                    files.push_str(&format!(
                        " and {} more",
                        report.restored.len() - MAX_LISTED_FILES
                    ));
                }
                CommandOutcome::Completed {
                    message: Some(format!(
                        "rolled back {} file{}: {files}",
                        report.restored.len(),
                        if report.restored.len() == 1 { "" } else { "s" }
                    )),
                    reload: false,
                }
            }
            Err(error) => CommandOutcome::Failed(error.to_string()),
        }
    }
}

#[async_trait]
impl CommandHandler for CheckpointCommands {
    async fn execute(&self, command: &Command, session: &mut Session) -> CommandOutcome {
        match command {
            Command::Undo => self.undo(session).await,
            _ => CommandOutcome::NotAvailable,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use crate::test_support::unique_temp_dir;

    /// Records one "run" that rewrites `name` to `contents`.
    async fn run_that_writes(
        root: &std::path::Path,
        workspace: &Workspace,
        name: &str,
        contents: &str,
    ) {
        let checkpoint = Checkpoint::create(root, workspace.clone(), RunId::new()).await.unwrap();
        let path = workspace.root().join(name);
        let pending = checkpoint.before_change(workspace, &path).await.unwrap();
        fs::write(&path, contents).unwrap();
        pending.commit().await.unwrap();
        // Checkpoints are ordered by modification time.
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }

    #[tokio::test]
    async fn undo_walks_back_through_runs_and_refuses_conflicts() {
        let directory = unique_temp_dir("undo-workspace");
        let root = unique_temp_dir("undo-checkpoints");
        let workspace = Workspace::new(&directory).unwrap();
        let mut session = Session::new(workspace.root().to_path_buf(), "mock");
        let handler = CheckpointCommands::new(&root);

        let outcome = handler.execute(&Command::Undo, &mut session).await;
        assert_eq!(
            outcome,
            CommandOutcome::Failed("there is no checkpoint left to roll back to".into())
        );

        fs::write(directory.join("a.txt"), "original").unwrap();
        run_that_writes(&root, &workspace, "a.txt", "first run").await;
        run_that_writes(&root, &workspace, "b.txt", "created by second run").await;
        // A run that touched nothing leaves an empty checkpoint, which is skipped.
        Checkpoint::create(&root, workspace.clone(), RunId::new()).await.unwrap();

        let outcome = handler.execute(&Command::Undo, &mut session).await;
        assert_eq!(
            outcome,
            CommandOutcome::Completed {
                message: Some("rolled back 1 file: b.txt".into()),
                reload: false
            }
        );
        assert!(!directory.join("b.txt").exists(), "a file the run created is removed");
        assert_eq!(fs::read_to_string(directory.join("a.txt")).unwrap(), "first run");

        // The user edits the file after the first run: undo must not clobber that.
        fs::write(directory.join("a.txt"), "edited by hand").unwrap();
        let CommandOutcome::Failed(error) = handler.execute(&Command::Undo, &mut session).await
        else {
            panic!("a conflicting rollback must be refused");
        };
        assert!(error.contains("a.txt"), "{error}");
        assert_eq!(fs::read_to_string(directory.join("a.txt")).unwrap(), "edited by hand");

        fs::write(directory.join("a.txt"), "first run").unwrap();
        assert!(matches!(
            handler.execute(&Command::Undo, &mut session).await,
            CommandOutcome::Completed { .. }
        ));
        assert_eq!(fs::read_to_string(directory.join("a.txt")).unwrap(), "original");
        assert!(matches!(
            handler.execute(&Command::Undo, &mut session).await,
            CommandOutcome::Failed(_)
        ));

        fs::remove_dir_all(directory).unwrap();
        fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn other_commands_and_bad_workspaces_are_reported() {
        let root = unique_temp_dir("undo-other");
        let handler = CheckpointCommands::new(&root);
        let mut session = Session::new(root.join("does-not-exist"), "mock");
        assert_eq!(
            handler.execute(&Command::Compact(None), &mut session).await,
            CommandOutcome::NotAvailable
        );
        assert_eq!(
            handler.execute(&Command::Model(Some("m".into())), &mut session).await,
            CommandOutcome::NotAvailable
        );
        assert!(matches!(
            handler.execute(&Command::Undo, &mut session).await,
            CommandOutcome::Failed(_)
        ));
        fs::remove_dir_all(root).unwrap();
    }
}
