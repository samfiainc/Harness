use std::{ffi::OsStr, path::Path};

use async_trait::async_trait;
use harness_core::ToolSpec;
use ignore::WalkBuilder;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use crate::{Tool, ToolContext, ToolError, ToolOutput, fs::truncate_utf8, tool::arguments};

const DEFAULT_MAX_DEPTH: usize = 4;
const DEFAULT_MAX_FILES: usize = 500;
const MAX_DEPTH: usize = 20;
const MAX_FILES: usize = 5000;

pub struct DirectoryTree;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Args {
    path: Option<String>,
    max_depth: Option<usize>,
    max_files: Option<usize>,
    #[serde(default)]
    hidden: bool,
}

#[derive(Debug)]
struct Tree {
    text: String,
    files: usize,
    directories: usize,
    file_limit_hit: bool,
    cancelled: bool,
}

#[async_trait]
impl Tool for DirectoryTree {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "directory_tree".into(),
            description: "Show a compact, deterministic directory tree while respecting ignore files. Directories end in / and symlinks end in @; symlinks are never followed.".into(),
            input_schema: json!({
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "path": { "type": "string", "description": "Optional workspace-relative directory" },
                    "max_depth": { "type": "integer", "minimum": 1, "maximum": MAX_DEPTH, "default": DEFAULT_MAX_DEPTH },
                    "max_files": { "type": "integer", "minimum": 1, "maximum": MAX_FILES, "default": DEFAULT_MAX_FILES },
                    "hidden": { "type": "boolean", "default": false }
                }
            }),
        }
    }

    async fn execute(&self, value: Value, context: &ToolContext) -> Result<ToolOutput, ToolError> {
        let args: Args = arguments(value, "directory_tree")?;
        let start = context.workspace.resolve(args.path.as_deref().unwrap_or(""))?;
        let metadata = tokio::fs::symlink_metadata(&start)
            .await
            .map_err(|error| ToolError::io(&start, error))?;
        if !metadata.file_type().is_dir() {
            return Err(ToolError::invalid("directory_tree", "path must be a directory"));
        }

        let max_depth = args.max_depth.unwrap_or(DEFAULT_MAX_DEPTH).clamp(1, MAX_DEPTH);
        let max_files = args.max_files.unwrap_or(DEFAULT_MAX_FILES).clamp(1, MAX_FILES);
        let root = if start == context.workspace.root() {
            ".".into()
        } else {
            format!("{}/", context.workspace.display_path(&start))
        };
        let cancellation = context.cancellation.clone();
        let tree = tokio::task::spawn_blocking(move || {
            scan_tree(&start, &root, max_depth, max_files, args.hidden, &cancellation)
        })
        .await
        .map_err(|error| ToolError::Denied(format!("directory tree task failed: {error}")))?;
        if tree.cancelled {
            return Err(ToolError::Cancelled);
        }

        let (output, output_truncated) = truncate_utf8(&tree.text, context.max_output_bytes);
        let truncated = tree.file_limit_hit || output_truncated;
        Ok(ToolOutput::text(output)
            .with_structured(json!({
                "files": tree.files,
                "directories": tree.directories,
                "depth": max_depth,
                "file_limit": max_files,
                "truncated": truncated,
            }))
            .truncated(truncated))
    }
}

fn scan_tree(
    start: &Path,
    root: &str,
    max_depth: usize,
    max_files: usize,
    hidden: bool,
    cancellation: &CancellationToken,
) -> Tree {
    let mut tree = Tree {
        text: root.to_owned(),
        files: 0,
        directories: 0,
        file_limit_hit: false,
        cancelled: false,
    };
    let walker = WalkBuilder::new(start)
        .max_depth(Some(max_depth))
        .hidden(!hidden)
        .git_ignore(true)
        .git_global(true)
        .git_exclude(true)
        .follow_links(false)
        .sort_by_file_name(OsStr::cmp)
        .build();

    for entry in walker {
        if cancellation.is_cancelled() {
            tree.cancelled = true;
            break;
        }
        let Ok(entry) = entry else { continue };
        if entry.depth() == 0 {
            continue;
        }
        let Some(kind) = entry.file_type() else { continue };
        let is_file = kind.is_file() || kind.is_symlink();
        if is_file && tree.files == max_files {
            tree.file_limit_hit = true;
            break;
        }
        if !kind.is_dir() && !is_file {
            continue;
        }

        tree.text.push('\n');
        for _ in 0..entry.depth() {
            tree.text.push_str("  ");
        }
        tree.text.push_str(&entry.file_name().to_string_lossy());
        if kind.is_dir() {
            tree.text.push('/');
            tree.directories += 1;
        } else {
            if kind.is_symlink() {
                tree.text.push('@');
            }
            tree.files += 1;
        }
    }
    tree
}

#[cfg(test)]
mod tests {
    use tempfile::tempdir;
    use tokio::fs;

    use super::*;
    use crate::Workspace;

    #[test]
    fn is_registered_as_a_standard_tool() {
        let registry = crate::standard_registry();
        assert!(registry.contains("directory_tree"));
        let spec = registry.specs().into_iter().find(|spec| spec.name == "directory_tree").unwrap();
        assert_eq!(spec.input_schema["properties"]["max_depth"]["maximum"], MAX_DEPTH);
        assert_eq!(spec.input_schema["properties"]["max_files"]["maximum"], MAX_FILES);
    }

    fn context(path: &Path) -> ToolContext {
        ToolContext::new(Workspace::new(path).unwrap())
    }

    #[tokio::test]
    async fn respects_ignore_files_and_formats_a_deterministic_tree() {
        let temp = tempdir().unwrap();
        fs::create_dir(temp.path().join(".git")).await.unwrap();
        fs::create_dir(temp.path().join("src")).await.unwrap();
        fs::create_dir(temp.path().join("ignored")).await.unwrap();
        fs::write(temp.path().join(".gitignore"), "ignored/\n*.log\n").await.unwrap();
        fs::write(temp.path().join(".hidden"), "").await.unwrap();
        fs::write(temp.path().join("z.txt"), "").await.unwrap();
        fs::write(temp.path().join("a.txt"), "").await.unwrap();
        fs::write(temp.path().join("debug.log"), "").await.unwrap();
        fs::write(temp.path().join("src/main.rs"), "").await.unwrap();
        fs::write(temp.path().join("ignored/secret.txt"), "").await.unwrap();

        let output = DirectoryTree.execute(json!({}), &context(temp.path())).await.unwrap();
        assert_eq!(output.output, ".\n  a.txt\n  src/\n    main.rs\n  z.txt");
        assert_eq!(output.structured["files"], 3);
        assert_eq!(output.structured["directories"], 1);
        assert!(!output.truncated);

        let hidden =
            DirectoryTree.execute(json!({"hidden": true}), &context(temp.path())).await.unwrap();
        assert!(hidden.output.contains("  .gitignore"));
        assert!(hidden.output.contains("  .hidden"));
        assert!(!hidden.output.contains("secret.txt"));
    }

    #[tokio::test]
    async fn enforces_depth_and_file_bounds() {
        let temp = tempdir().unwrap();
        fs::create_dir_all(temp.path().join("src/nested")).await.unwrap();
        fs::write(temp.path().join("a.txt"), "").await.unwrap();
        fs::write(temp.path().join("b.txt"), "").await.unwrap();
        fs::write(temp.path().join("src/nested/deep.rs"), "").await.unwrap();

        let shallow =
            DirectoryTree.execute(json!({"max_depth": 1}), &context(temp.path())).await.unwrap();
        assert_eq!(shallow.output, ".\n  a.txt\n  b.txt\n  src/");

        let bounded =
            DirectoryTree.execute(json!({"max_files": 1}), &context(temp.path())).await.unwrap();
        assert_eq!(bounded.output, ".\n  a.txt");
        assert_eq!(bounded.structured["files"], 1);
        assert!(bounded.truncated);
    }

    #[tokio::test]
    async fn supports_subdirectories_and_bounds_output_bytes() {
        let temp = tempdir().unwrap();
        fs::create_dir(temp.path().join("src")).await.unwrap();
        fs::write(temp.path().join("src/main.rs"), "").await.unwrap();
        fs::write(temp.path().join("src/other.rs"), "").await.unwrap();
        fs::write(temp.path().join("src/third.rs"), "").await.unwrap();
        fs::write(temp.path().join("src/zfourth.rs"), "").await.unwrap();
        let mut context = context(temp.path());
        context.max_output_bytes = 38;

        let output = DirectoryTree.execute(json!({"path": "src"}), &context).await.unwrap();
        assert!(output.output.starts_with("src/\n  main.rs"), "output: {:?}", output.output);
        assert!(output.truncated, "output: {:?}", output.output);

        let error =
            DirectoryTree.execute(json!({"path": "src/main.rs"}), &context).await.unwrap_err();
        assert!(error.to_string().contains("path must be a directory"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn displays_symlinks_without_following_them() {
        use std::os::unix::fs::symlink;

        let temp = tempdir().unwrap();
        let outside = tempdir().unwrap();
        fs::write(outside.path().join("secret.txt"), "").await.unwrap();
        symlink(outside.path(), temp.path().join("escape")).unwrap();
        symlink("target.txt", temp.path().join("link")).unwrap();
        fs::write(temp.path().join("target.txt"), "").await.unwrap();

        let output = DirectoryTree.execute(json!({}), &context(temp.path())).await.unwrap();
        assert_eq!(output.output, ".\n  escape@\n  link@\n  target.txt");
        assert!(!output.output.contains("secret.txt"));
    }
}
