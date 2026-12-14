//! `list_files`: a sorted, bounded listing of the files under a directory.

use async_trait::async_trait;
use harness_core::ToolSpec;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{
    Tool, ToolContext, ToolError, ToolOutput,
    glob::{FileFilter, MAX_WALK_FILES, WalkOptions, render_lines, walk_files_async},
    tool::arguments,
    truncate::{format_count, truncate_head},
};

const DEFAULT_LIMIT: usize = 500;
const MAX_LIMIT: usize = 5000;

pub struct ListFiles;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Args {
    path: Option<String>,
    limit: Option<usize>,
    #[serde(default)]
    hidden: bool,
    max_depth: Option<usize>,
}

#[async_trait]
impl Tool for ListFiles {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "list_files".into(),
            description: "List files under a directory as workspace-relative paths, sorted alphabetically. \
Respects .gitignore and skips dot-files unless hidden=true. \
Use max_depth=1 to see just one directory level, glob to find files by name pattern, and directory_tree for an overview of structure.".into(),
            input_schema: json!({
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "path": { "type": "string", "description": "Workspace-relative directory; defaults to the workspace root" },
                    "limit": { "type": "integer", "minimum": 1, "maximum": MAX_LIMIT, "default": DEFAULT_LIMIT, "description": "Maximum number of paths to return" },
                    "hidden": { "type": "boolean", "default": false, "description": "Include dot-files and dot-directories (never .git)" },
                    "max_depth": { "type": "integer", "minimum": 1, "description": "Only list files at most this many levels below `path`" }
                }
            }),
        }
    }

    async fn execute(&self, value: Value, context: &ToolContext) -> Result<ToolOutput, ToolError> {
        let args: Args = arguments(value, "list_files")?;
        if args.limit == Some(0) || args.max_depth == Some(0) {
            return Err(ToolError::invalid("list_files", "limit and max_depth must be at least 1"));
        }
        let start = context.workspace.resolve(args.path.as_deref().unwrap_or(""))?;
        let display_start = context.workspace.display_path(&start);
        if let Err(error) = tokio::fs::metadata(&start).await {
            return Err(ToolError::io(
                if display_start.is_empty() { "." } else { &display_start },
                error,
            ));
        }
        let limit = args.limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT);
        let filter = FileFilter::new(&start, &[], &[], None, "list_files")?;
        let options = WalkOptions {
            start,
            root: context.workspace.root().to_path_buf(),
            hidden: args.hidden,
            max_depth: args.max_depth,
            max_files: MAX_WALK_FILES,
            modified: false,
        };
        let walked = walk_files_async(options, filter, &context.cancellation).await?;
        let capped = walked.capped;
        let mut paths: Vec<String> = walked.files.into_iter().map(|file| file.relative).collect();
        paths.sort_unstable();
        let total = paths.len();
        if total == 0 {
            let location = if display_start.is_empty() { "the workspace" } else { &display_start };
            let message = format!(
                "No files under {location} (ignored and hidden files are not listed; pass hidden=true to include dot-files)."
            );
            return Ok(ToolOutput::text(truncate_head(&message, context.max_output_bytes).text)
                .with_structured(json!({"count": 0, "total": 0, "truncated": false})));
        }
        paths.truncate(limit);
        let (output, shown, cut) = render_lines(&paths, context.max_output_bytes, |shown| {
            (shown < total || capped).then(|| {
                format!(
                    "[showing {} of {}{} files; pass a narrower path, use glob, or raise limit]",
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
    use tempfile::tempdir;
    use tokio::fs;

    use super::*;
    use crate::Workspace;

    #[tokio::test]
    async fn respects_gitignore_and_sorts_results() {
        let temp = tempdir().unwrap();
        fs::create_dir(temp.path().join(".git")).await.unwrap();
        fs::write(temp.path().join(".git/HEAD"), "").await.unwrap();
        fs::write(temp.path().join(".gitignore"), "ignored.txt\n").await.unwrap();
        fs::write(temp.path().join("z.txt"), "").await.unwrap();
        fs::write(temp.path().join("a.txt"), "").await.unwrap();
        fs::write(temp.path().join("ignored.txt"), "").await.unwrap();
        let context = ToolContext::new(Workspace::new(temp.path()).unwrap());
        let output = ListFiles.execute(json!({"hidden":true}), &context).await.unwrap();
        assert_eq!(output.output, ".gitignore\na.txt\nz.txt");
        assert_eq!(output.structured, json!({"count":3,"total":3,"truncated":false}));

        let visible = ListFiles.execute(json!({}), &context).await.unwrap();
        assert_eq!(visible.output, "a.txt\nz.txt");
    }

    #[tokio::test]
    async fn limits_depth_and_count_with_a_notice() {
        let temp = tempdir().unwrap();
        fs::create_dir_all(temp.path().join("src/deep")).await.unwrap();
        for file in ["top.txt", "src/a.rs", "src/b.rs", "src/deep/c.rs"] {
            fs::write(temp.path().join(file), "").await.unwrap();
        }
        let context = ToolContext::new(Workspace::new(temp.path()).unwrap());
        let shallow = ListFiles.execute(json!({"max_depth":1}), &context).await.unwrap();
        assert_eq!(shallow.output, "top.txt");
        let subtree =
            ListFiles.execute(json!({"path":"src","max_depth":1}), &context).await.unwrap();
        assert_eq!(subtree.output, "src/a.rs\nsrc/b.rs");

        let limited = ListFiles.execute(json!({"limit":2}), &context).await.unwrap();
        assert_eq!(
            limited.output,
            "src/a.rs\nsrc/b.rs\n[showing 2 of 4 files; pass a narrower path, use glob, or raise limit]"
        );
        assert!(limited.truncated);
        assert_eq!(limited.structured, json!({"count":2,"total":4,"truncated":true}));
    }

    #[tokio::test]
    async fn empty_and_missing_directories_are_explained() {
        let temp = tempdir().unwrap();
        fs::create_dir(temp.path().join("empty")).await.unwrap();
        let context = ToolContext::new(Workspace::new(temp.path()).unwrap());
        let empty = ListFiles.execute(json!({"path":"empty"}), &context).await.unwrap();
        assert!(empty.output.starts_with("No files under empty"), "{}", empty.output);
        assert!(!empty.truncated);
        let missing = ListFiles.execute(json!({"path":"absent"}), &context).await.unwrap_err();
        assert!(missing.to_string().starts_with("I/O failed for absent:"), "{missing}");
        let zero = ListFiles.execute(json!({"limit":0}), &context).await.unwrap_err();
        assert!(zero.to_string().contains("must be at least 1"));
    }
}
