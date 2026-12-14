use async_trait::async_trait;
use harness_core::ToolSpec;
use ignore::WalkBuilder;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{Tool, ToolContext, ToolError, ToolOutput, fs::truncate_utf8, tool::arguments};

pub struct ListFiles;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Args {
    path: Option<String>,
    limit: Option<usize>,
    #[serde(default)]
    hidden: bool,
}

#[async_trait]
impl Tool for ListFiles {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "list_files".into(),
            description:
                "List repository files while respecting .gitignore. Results are sorted and bounded."
                    .into(),
            input_schema: json!({
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "path": { "type": "string", "description": "Optional workspace-relative directory" },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 5000, "default": 500 },
                    "hidden": { "type": "boolean", "default": false }
                }
            }),
        }
    }

    async fn execute(&self, value: Value, context: &ToolContext) -> Result<ToolOutput, ToolError> {
        let args: Args = arguments(value, "list_files")?;
        let start = context.workspace.resolve(args.path.as_deref().unwrap_or(""))?;
        let root = context.workspace.root().to_path_buf();
        let limit = args.limit.unwrap_or(500).clamp(1, 5000);
        let paths = tokio::task::spawn_blocking(move || {
            let mut paths = WalkBuilder::new(start)
                .hidden(!args.hidden)
                .git_ignore(true)
                .git_global(true)
                .git_exclude(true)
                .follow_links(false)
                .build()
                .filter_map(Result::ok)
                .filter(|entry| entry.file_type().is_some_and(|kind| kind.is_file()))
                .filter_map(|entry| {
                    entry.path().strip_prefix(&root).ok().map(|path| path.display().to_string())
                })
                .collect::<Vec<_>>();
            paths.sort_unstable();
            paths
        })
        .await
        .map_err(|error| ToolError::Denied(format!("file listing task failed: {error}")))?;
        let limit_truncated = paths.len() > limit;
        let selected = paths.into_iter().take(limit).collect::<Vec<_>>();
        let (output, output_truncated) =
            truncate_utf8(&selected.join("\n"), context.max_output_bytes);
        let truncated = limit_truncated || output_truncated;
        Ok(ToolOutput::text(output)
            .with_structured(json!({
                "count": selected.len(),
                "truncated": truncated,
            }))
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
        fs::write(temp.path().join(".gitignore"), "ignored.txt\n").await.unwrap();
        fs::write(temp.path().join("z.txt"), "").await.unwrap();
        fs::write(temp.path().join("a.txt"), "").await.unwrap();
        fs::write(temp.path().join("ignored.txt"), "").await.unwrap();
        let context = ToolContext::new(Workspace::new(temp.path()).unwrap());
        let output = ListFiles.execute(json!({"hidden":true}), &context).await.unwrap();
        let lines = output.output.lines().collect::<Vec<_>>();
        assert!(lines.contains(&".gitignore"));
        assert!(lines.contains(&"a.txt"));
        assert!(lines.contains(&"z.txt"));
        assert!(!lines.contains(&"ignored.txt"));
        assert!(lines.windows(2).all(|pair| pair[0] <= pair[1]));
    }
}
