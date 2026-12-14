use async_trait::async_trait;
use harness_core::ToolSpec;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::fs;

use crate::{Tool, ToolContext, ToolError, ToolOutput, fs::atomic_write, tool::arguments};

pub struct EditFile;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Args {
    path: String,
    old_string: String,
    new_string: String,
    #[serde(default)]
    replace_all: bool,
}

#[async_trait]
impl Tool for EditFile {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "edit_file".into(),
            description: "Replace exact text atomically. A non-global edit must match exactly once; no fuzzy changes are made.".into(),
            input_schema: json!({
                "type": "object",
                "additionalProperties": false,
                "required": ["path", "old_string", "new_string"],
                "properties": {
                    "path": { "type": "string" },
                    "old_string": { "type": "string", "minLength": 1 },
                    "new_string": { "type": "string" },
                    "replace_all": { "type": "boolean", "default": false }
                }
            }),
        }
    }

    async fn execute(&self, value: Value, context: &ToolContext) -> Result<ToolOutput, ToolError> {
        let args: Args = arguments(value, "edit_file")?;
        if args.old_string.is_empty() {
            return Err(ToolError::Edit("old_string must not be empty".into()));
        }
        if args.old_string == args.new_string {
            return Err(ToolError::Edit("old_string and new_string are identical".into()));
        }
        let path = context.workspace.resolve(&args.path)?;
        let bytes = fs::read(&path).await.map_err(|error| ToolError::io(&path, error))?;
        let original = String::from_utf8(bytes)
            .map_err(|_| ToolError::Edit("target is not valid UTF-8".into()))?;
        let matches = original.matches(&args.old_string).count();
        if matches == 0 {
            return Err(ToolError::Edit("old_string did not match; file was not changed".into()));
        }
        if matches != 1 && !args.replace_all {
            return Err(ToolError::Edit(format!(
                "old_string matched {matches} times; provide more context or set replace_all=true"
            )));
        }
        let replacements = if args.replace_all { matches } else { 1 };
        let updated = if args.replace_all {
            original.replace(&args.old_string, &args.new_string)
        } else {
            original.replacen(&args.old_string, &args.new_string, 1)
        };
        let pending = match &context.checkpoint {
            Some(checkpoint) => Some(checkpoint.before_change(&context.workspace, &path).await?),
            None => None,
        };
        atomic_write(&path, updated.as_bytes()).await?;
        if let Some(pending) = pending {
            pending.commit().await?;
        }
        Ok(ToolOutput::text(format!(
            "Applied {replacements} replacement(s) to {}",
            context.workspace.display_path(&path)
        ))
        .with_structured(json!({
            "path": context.workspace.display_path(&path),
            "replacements": replacements,
            "old_bytes": original.len(),
            "new_bytes": updated.len(),
        })))
    }
}

#[cfg(test)]
mod tests {
    use tempfile::tempdir;

    use super::*;
    use crate::Workspace;

    #[tokio::test]
    async fn ambiguous_edit_leaves_file_untouched() {
        let temp = tempdir().unwrap();
        let path = temp.path().join("test.txt");
        fs::write(&path, "same same").await.unwrap();
        let context = ToolContext::new(Workspace::new(temp.path()).unwrap());
        let error = EditFile
            .execute(json!({"path":"test.txt","old_string":"same","new_string":"new"}), &context)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("matched 2 times"));
        assert_eq!(fs::read_to_string(&path).await.unwrap(), "same same");
    }

    #[tokio::test]
    async fn global_edit_is_explicit() {
        let temp = tempdir().unwrap();
        let path = temp.path().join("test.txt");
        fs::write(&path, "same same").await.unwrap();
        let context = ToolContext::new(Workspace::new(temp.path()).unwrap());
        EditFile
            .execute(json!({"path":"test.txt","old_string":"same","new_string":"new","replace_all":true}), &context)
            .await
            .unwrap();
        assert_eq!(fs::read_to_string(&path).await.unwrap(), "new new");
    }
}
