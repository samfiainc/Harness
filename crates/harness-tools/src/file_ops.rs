use std::{
    fs::Metadata,
    path::{Path, PathBuf},
};

use async_trait::async_trait;
use harness_core::ToolSpec;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::fs;

use crate::{
    Tool, ToolContext, ToolError, ToolOutput, Workspace, checkpoint::BeforeChange,
    fs::truncate_utf8, tool::arguments,
};

const MAX_RESULT_PATH_BYTES: usize = 4096;

pub struct DeleteFile;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct DeleteArgs {
    path: String,
}

#[async_trait]
impl Tool for DeleteFile {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "delete_file".into(),
            description:
                "Delete one workspace file or symbolic link. Directories are never deleted.".into(),
            input_schema: json!({
                "type": "object",
                "additionalProperties": false,
                "required": ["path"],
                "properties": {
                    "path": { "type": "string", "description": "Workspace-relative file path" }
                }
            }),
        }
    }

    async fn execute(&self, value: Value, context: &ToolContext) -> Result<ToolOutput, ToolError> {
        let args: DeleteArgs = arguments(value, "delete_file")?;
        let path = context.workspace.resolve(&args.path)?;
        let metadata = removable_metadata(&path, "target").await?;
        // Record the contents first, so undoing the run brings the file back.
        let recorded = record_before(context, &[(&path, &metadata)]).await?;
        fs::remove_file(&path).await.map_err(|error| ToolError::io(&path, error))?;
        commit_all(recorded).await?;

        let (display_path, truncated) =
            result_path(&context.workspace, &path, context.max_output_bytes);
        Ok(ToolOutput::text(format!("Deleted {display_path}"))
            .with_structured(json!({
                "path": display_path,
                "bytes": metadata.len(),
            }))
            .truncated(truncated))
    }
}

pub struct MoveFile;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct MoveArgs {
    source: String,
    destination: String,
    #[serde(default)]
    overwrite: bool,
}

#[async_trait]
impl Tool for MoveFile {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "move_file".into(),
            description: "Atomically rename one workspace file or symbolic link. Existing destinations require explicit overwrite; directories are never moved or replaced.".into(),
            input_schema: json!({
                "type": "object",
                "additionalProperties": false,
                "required": ["source", "destination"],
                "properties": {
                    "source": { "type": "string", "description": "Workspace-relative source file path" },
                    "destination": { "type": "string", "description": "Workspace-relative destination file path" },
                    "overwrite": { "type": "boolean", "default": false, "description": "Replace an existing destination file or symbolic link" }
                }
            }),
        }
    }

    async fn execute(&self, value: Value, context: &ToolContext) -> Result<ToolOutput, ToolError> {
        let args: MoveArgs = arguments(value, "move_file")?;
        let source = context.workspace.resolve(&args.source)?;
        let destination = context.workspace.resolve(&args.destination)?;
        if source == destination {
            return Err(ToolError::Denied("source and destination must be different".into()));
        }

        let source_metadata = removable_metadata(&source, "source").await?;
        let destination_metadata = optional_removable_metadata(&destination, "destination").await?;
        if destination_metadata.is_some() && !args.overwrite {
            return Err(ToolError::Denied(
                "destination already exists; set overwrite=true to replace it".into(),
            ));
        }

        // Both ends change: the source disappears and the destination is
        // created or replaced. Record each so the move can be undone.
        let mut touched = vec![(&source, &source_metadata)];
        if let Some(metadata) = &destination_metadata {
            touched.push((&destination, metadata));
        }
        let mut recorded = record_before(context, &touched).await?;
        if destination_metadata.is_none()
            && let Some(checkpoint) = &context.checkpoint
        {
            recorded.push(checkpoint.before_change(&context.workspace, &destination).await?);
        }

        // A single rename replaces an existing file atomically on supported filesystems. In
        // particular, do not remove the destination first: that would create a data-loss window.
        fs::rename(&source, &destination)
            .await
            .map_err(|error| ToolError::io(&destination, error))?;
        commit_all(recorded).await?;

        let path_budget = context.max_output_bytes / 2;
        let (source_path, source_truncated) = result_path(&context.workspace, &source, path_budget);
        let (destination_path, destination_truncated) =
            result_path(&context.workspace, &destination, path_budget);
        let truncated = source_truncated || destination_truncated;
        Ok(ToolOutput::text(format!("Moved {source_path} to {destination_path}"))
            .with_structured(json!({
                "source": source_path,
                "destination": destination_path,
                "bytes": source_metadata.len(),
                "overwritten": destination_metadata.is_some(),
            }))
            .truncated(truncated))
    }
}

/// Capture the pre-change state of regular files in the run's checkpoint.
///
/// Symbolic links are not recorded: a checkpoint stores file contents, and
/// reading through a link would capture its target instead of the link.
async fn record_before(
    context: &ToolContext,
    files: &[(&PathBuf, &Metadata)],
) -> Result<Vec<BeforeChange>, ToolError> {
    let Some(checkpoint) = &context.checkpoint else { return Ok(Vec::new()) };
    let mut recorded = Vec::with_capacity(files.len());
    for (path, metadata) in files {
        if metadata.file_type().is_file() {
            recorded.push(checkpoint.before_change(&context.workspace, path.as_path()).await?);
        }
    }
    Ok(recorded)
}

async fn commit_all(recorded: Vec<BeforeChange>) -> Result<(), ToolError> {
    for change in recorded {
        change.commit().await?;
    }
    Ok(())
}

async fn removable_metadata(path: &Path, role: &str) -> Result<Metadata, ToolError> {
    let metadata = fs::symlink_metadata(path).await.map_err(|error| ToolError::io(path, error))?;
    validate_file_type(path, role, &metadata)?;
    Ok(metadata)
}

async fn optional_removable_metadata(
    path: &Path,
    role: &str,
) -> Result<Option<Metadata>, ToolError> {
    match fs::symlink_metadata(path).await {
        Ok(metadata) => {
            validate_file_type(path, role, &metadata)?;
            Ok(Some(metadata))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(ToolError::io(path, error)),
    }
}

fn validate_file_type(path: &Path, role: &str, metadata: &Metadata) -> Result<(), ToolError> {
    let file_type = metadata.file_type();
    if file_type.is_dir() {
        return Err(ToolError::Denied(format!("{role} is a directory: {}", path.display())));
    }
    if !file_type.is_file() && !file_type.is_symlink() {
        return Err(ToolError::Denied(format!(
            "{role} is not a regular file or symbolic link: {}",
            path.display()
        )));
    }
    Ok(())
}

fn result_path(workspace: &Workspace, path: &Path, max_bytes: usize) -> (String, bool) {
    truncate_utf8(&workspace.display_path(path), max_bytes.min(MAX_RESULT_PATH_BYTES))
}

#[cfg(test)]
mod tests {
    use tempfile::tempdir;

    use super::*;

    fn context(workspace: &Workspace) -> ToolContext {
        ToolContext::new(workspace.clone())
    }

    #[tokio::test]
    async fn delete_removes_a_file_and_reports_metadata() {
        let temp = tempdir().unwrap();
        let workspace = Workspace::new(temp.path()).unwrap();
        fs::write(workspace.root().join("obsolete.txt"), "obsolete").await.unwrap();

        let output = DeleteFile
            .execute(json!({"path": "obsolete.txt"}), &context(&workspace))
            .await
            .unwrap();

        assert_eq!(output.output, "Deleted obsolete.txt");
        assert_eq!(output.structured, json!({"path": "obsolete.txt", "bytes": 8}));
        assert!(fs::symlink_metadata(workspace.root().join("obsolete.txt")).await.is_err());
    }

    #[tokio::test]
    async fn delete_rejects_directories_and_missing_files() {
        let temp = tempdir().unwrap();
        let workspace = Workspace::new(temp.path()).unwrap();
        fs::create_dir(workspace.root().join("directory")).await.unwrap();
        fs::write(workspace.root().join("directory/keep.txt"), "keep").await.unwrap();

        let directory_error = DeleteFile
            .execute(json!({"path": "directory"}), &context(&workspace))
            .await
            .unwrap_err();
        let missing_error = DeleteFile
            .execute(json!({"path": "missing.txt"}), &context(&workspace))
            .await
            .unwrap_err();

        assert!(directory_error.to_string().contains("directory"));
        assert_eq!(
            fs::read_to_string(workspace.root().join("directory/keep.txt")).await.unwrap(),
            "keep"
        );
        assert!(matches!(missing_error, ToolError::Io { .. }));
    }

    #[tokio::test]
    async fn move_renames_a_file() {
        let temp = tempdir().unwrap();
        let workspace = Workspace::new(temp.path()).unwrap();
        fs::write(workspace.root().join("old.txt"), "contents").await.unwrap();

        let output = MoveFile
            .execute(json!({"source": "old.txt", "destination": "new.txt"}), &context(&workspace))
            .await
            .unwrap();

        assert_eq!(fs::read_to_string(workspace.root().join("new.txt")).await.unwrap(), "contents");
        assert!(fs::symlink_metadata(workspace.root().join("old.txt")).await.is_err());
        assert_eq!(
            output.structured,
            json!({"source": "old.txt", "destination": "new.txt", "bytes": 8, "overwritten": false})
        );
    }

    #[tokio::test]
    async fn move_requires_explicit_overwrite() {
        let temp = tempdir().unwrap();
        let workspace = Workspace::new(temp.path()).unwrap();
        fs::write(workspace.root().join("source.txt"), "source").await.unwrap();
        fs::write(workspace.root().join("destination.txt"), "destination").await.unwrap();

        let error = MoveFile
            .execute(
                json!({"source": "source.txt", "destination": "destination.txt"}),
                &context(&workspace),
            )
            .await
            .unwrap_err();

        assert!(error.to_string().contains("overwrite=true"));
        assert_eq!(
            fs::read_to_string(workspace.root().join("source.txt")).await.unwrap(),
            "source"
        );
        assert_eq!(
            fs::read_to_string(workspace.root().join("destination.txt")).await.unwrap(),
            "destination"
        );
    }

    #[tokio::test]
    async fn move_overwrites_with_one_rename() {
        let temp = tempdir().unwrap();
        let workspace = Workspace::new(temp.path()).unwrap();
        fs::write(workspace.root().join("source.txt"), "source").await.unwrap();
        fs::write(workspace.root().join("destination.txt"), "destination").await.unwrap();

        let output = MoveFile
            .execute(
                json!({"source": "source.txt", "destination": "destination.txt", "overwrite": true}),
                &context(&workspace),
            )
            .await
            .unwrap();

        assert_eq!(output.structured["overwritten"], true);
        assert_eq!(
            fs::read_to_string(workspace.root().join("destination.txt")).await.unwrap(),
            "source"
        );
        assert!(fs::symlink_metadata(workspace.root().join("source.txt")).await.is_err());
    }

    #[tokio::test]
    async fn move_protects_directories_and_identical_paths() {
        let temp = tempdir().unwrap();
        let workspace = Workspace::new(temp.path()).unwrap();
        fs::create_dir(workspace.root().join("source-dir")).await.unwrap();
        fs::create_dir(workspace.root().join("destination-dir")).await.unwrap();
        fs::write(workspace.root().join("source-dir/keep.txt"), "keep").await.unwrap();
        fs::write(workspace.root().join("file.txt"), "file").await.unwrap();

        let source_directory = MoveFile
            .execute(
                json!({"source": "source-dir", "destination": "new.txt"}),
                &context(&workspace),
            )
            .await
            .unwrap_err();
        let destination_directory = MoveFile
            .execute(
                json!({"source": "file.txt", "destination": "destination-dir", "overwrite": true}),
                &context(&workspace),
            )
            .await
            .unwrap_err();
        let identical = MoveFile
            .execute(
                json!({"source": "file.txt", "destination": "./file.txt", "overwrite": true}),
                &context(&workspace),
            )
            .await
            .unwrap_err();

        assert!(source_directory.to_string().contains("directory"));
        assert!(destination_directory.to_string().contains("directory"));
        assert!(identical.to_string().contains("must be different"));
        assert_eq!(
            fs::read_to_string(workspace.root().join("source-dir/keep.txt")).await.unwrap(),
            "keep"
        );
        assert_eq!(fs::read_to_string(workspace.root().join("file.txt")).await.unwrap(), "file");
    }

    #[tokio::test]
    async fn file_operations_reject_workspace_escapes() {
        let temp = tempdir().unwrap();
        let workspace = Workspace::new(temp.path()).unwrap();
        fs::write(workspace.root().join("file.txt"), "file").await.unwrap();

        assert!(
            DeleteFile
                .execute(json!({"path": "../outside.txt"}), &context(&workspace))
                .await
                .is_err()
        );
        assert!(
            MoveFile
                .execute(
                    json!({"source": "file.txt", "destination": "../outside.txt"}),
                    &context(&workspace),
                )
                .await
                .is_err()
        );
        assert_eq!(fs::read_to_string(workspace.root().join("file.txt")).await.unwrap(), "file");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn file_operations_reject_symlink_escapes() {
        use std::os::unix::fs::symlink;

        let temp = tempdir().unwrap();
        let outside = tempdir().unwrap();
        let workspace = Workspace::new(temp.path()).unwrap();
        fs::write(outside.path().join("outside.txt"), "outside").await.unwrap();
        fs::write(workspace.root().join("file.txt"), "file").await.unwrap();
        symlink(outside.path(), workspace.root().join("escape")).unwrap();

        assert!(
            DeleteFile
                .execute(json!({"path": "escape/outside.txt"}), &context(&workspace))
                .await
                .is_err()
        );
        assert!(
            MoveFile
                .execute(
                    json!({"source": "escape/outside.txt", "destination": "copy.txt"}),
                    &context(&workspace),
                )
                .await
                .is_err()
        );
        assert!(MoveFile
            .execute(
                json!({"source": "file.txt", "destination": "escape/outside.txt", "overwrite": true}),
                &context(&workspace),
            )
            .await
            .is_err());
        assert_eq!(
            fs::read_to_string(outside.path().join("outside.txt")).await.unwrap(),
            "outside"
        );
        assert_eq!(fs::read_to_string(workspace.root().join("file.txt")).await.unwrap(), "file");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn operations_remove_links_without_touching_their_targets() {
        use std::os::unix::fs::symlink;

        let temp = tempdir().unwrap();
        let workspace = Workspace::new(temp.path()).unwrap();
        fs::write(workspace.root().join("target.txt"), "target").await.unwrap();
        symlink("target.txt", workspace.root().join("delete-link")).unwrap();
        symlink("target.txt", workspace.root().join("move-link")).unwrap();

        DeleteFile.execute(json!({"path": "delete-link"}), &context(&workspace)).await.unwrap();
        MoveFile
            .execute(
                json!({"source": "move-link", "destination": "moved-link"}),
                &context(&workspace),
            )
            .await
            .unwrap();

        assert_eq!(
            fs::read_to_string(workspace.root().join("target.txt")).await.unwrap(),
            "target"
        );
        assert_eq!(
            fs::read_to_string(workspace.root().join("moved-link")).await.unwrap(),
            "target"
        );
        assert!(fs::symlink_metadata(workspace.root().join("move-link")).await.is_err());
    }

    #[tokio::test]
    async fn structured_paths_are_bounded_and_marked_truncated() {
        let temp = tempdir().unwrap();
        let workspace = Workspace::new(temp.path()).unwrap();
        let nested = (0..8)
            .map(|index| format!("segment-{index}-{}", "x".repeat(32)))
            .collect::<Vec<_>>()
            .join("/");
        let path = format!("{nested}/file.txt");
        fs::create_dir_all(workspace.root().join(&nested)).await.unwrap();
        fs::write(workspace.root().join(&path), "file").await.unwrap();
        let mut context = context(&workspace);
        context.max_output_bytes = 32;

        let output = DeleteFile.execute(json!({"path": path}), &context).await.unwrap();

        assert!(output.truncated);
        assert!(output.structured["path"].as_str().unwrap().len() <= 64);
        assert!(output.output.len() <= 96);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn direct_symlinks_cannot_escape_the_workspace() {
        use std::os::unix::fs::symlink;

        let temp = tempdir().unwrap();
        let outside = tempdir().unwrap();
        let workspace = Workspace::new(temp.path()).unwrap();
        fs::write(outside.path().join("outside.txt"), "outside").await.unwrap();
        symlink(outside.path().join("outside.txt"), workspace.root().join("escape")).unwrap();

        let delete_error =
            DeleteFile.execute(json!({"path": "escape"}), &context(&workspace)).await.unwrap_err();
        let move_error = MoveFile
            .execute(json!({"source": "escape", "destination": "copy.txt"}), &context(&workspace))
            .await
            .unwrap_err();

        assert!(matches!(delete_error, ToolError::OutsideWorkspace(_)));
        assert!(matches!(move_error, ToolError::OutsideWorkspace(_)));
        assert_eq!(
            fs::read_to_string(outside.path().join("outside.txt")).await.unwrap(),
            "outside"
        );
        assert!(fs::symlink_metadata(workspace.root().join("escape")).await.is_ok());
    }

    #[test]
    fn file_operations_are_in_the_standard_registry() {
        let registry = crate::standard_registry();
        assert!(registry.contains("delete_file"));
        assert!(registry.contains("move_file"));
    }

    #[tokio::test]
    async fn deletes_and_moves_are_undone_by_restoring_the_checkpoint() {
        use crate::Checkpoint;
        use harness_core::RunId;

        let temp = tempdir().unwrap();
        let checkpoints = tempdir().unwrap();
        let workspace = Workspace::new(temp.path()).unwrap();
        std::fs::write(temp.path().join("keep.txt"), "keep").unwrap();
        std::fs::write(temp.path().join("a.txt"), "a").unwrap();
        std::fs::write(temp.path().join("old.txt"), "old").unwrap();
        std::fs::write(temp.path().join("replaced.txt"), "original").unwrap();
        let id = RunId::new();
        let checkpoint =
            Checkpoint::create(checkpoints.path(), workspace.clone(), id).await.unwrap();
        let mut context = context(&workspace);
        context.checkpoint = Some(checkpoint);

        DeleteFile.execute(json!({"path": "keep.txt"}), &context).await.unwrap();
        MoveFile
            .execute(json!({"source": "a.txt", "destination": "b.txt"}), &context)
            .await
            .unwrap();
        MoveFile
            .execute(
                json!({"source": "old.txt", "destination": "replaced.txt", "overwrite": true}),
                &context,
            )
            .await
            .unwrap();
        assert!(!temp.path().join("keep.txt").exists());
        assert!(!temp.path().join("a.txt").exists());

        let report = Checkpoint::restore(checkpoints.path(), &workspace, id, false).await.unwrap();
        assert_eq!(report.restored.len(), 5, "{:?}", report.restored);
        let read = |name: &str| std::fs::read_to_string(temp.path().join(name)).unwrap();
        assert_eq!(read("keep.txt"), "keep");
        assert_eq!(read("a.txt"), "a");
        assert_eq!(read("old.txt"), "old");
        assert_eq!(read("replaced.txt"), "original");
        assert!(!temp.path().join("b.txt").exists(), "the moved copy is removed again");
    }
}
