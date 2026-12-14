use async_trait::async_trait;
use harness_core::ToolSpec;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{Tool, ToolContext, ToolError, ToolOutput, fs::atomic_write, tool::arguments};

pub struct WriteFile;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Args {
    path: String,
    content: String,
}

#[async_trait]
impl Tool for WriteFile {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "write_file".into(),
            description: "Create or replace a text file atomically. Prefer edit_file for targeted changes to existing files.".into(),
            input_schema: json!({
                "type": "object",
                "additionalProperties": false,
                "required": ["path", "content"],
                "properties": {
                    "path": { "type": "string", "description": "Workspace-relative file path" },
                    "content": { "type": "string", "description": "Complete replacement file contents" }
                }
            }),
        }
    }

    async fn execute(&self, value: Value, context: &ToolContext) -> Result<ToolOutput, ToolError> {
        let args: Args = arguments(value, "write_file")?;
        let path = context.workspace.resolve(&args.path)?;
        let pending = match &context.checkpoint {
            Some(checkpoint) => Some(checkpoint.before_change(&context.workspace, &path).await?),
            None => None,
        };
        atomic_write(&path, args.content.as_bytes()).await?;
        if let Some(pending) = pending {
            pending.commit().await?;
        }
        Ok(ToolOutput::text(format!(
            "Wrote {} bytes to {}",
            args.content.len(),
            context.workspace.display_path(&path)
        ))
        .with_structured(json!({
            "path": context.workspace.display_path(&path),
            "bytes": args.content.len(),
        })))
    }
}

#[cfg(test)]
mod tests {
    use tempfile::tempdir;
    use tokio::fs;

    use super::*;
    use crate::Workspace;

    #[tokio::test]
    async fn creates_nested_files() {
        let temp = tempdir().unwrap();
        let context = ToolContext::new(Workspace::new(temp.path()).unwrap());
        WriteFile.execute(json!({"path":"src/new.txt","content":"hello"}), &context).await.unwrap();
        assert_eq!(fs::read_to_string(temp.path().join("src/new.txt")).await.unwrap(), "hello");
    }
}
