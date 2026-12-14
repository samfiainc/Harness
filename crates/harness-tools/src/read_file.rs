use async_trait::async_trait;
use harness_core::ToolSpec;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::{fs, io::AsyncReadExt};

use crate::{Tool, ToolContext, ToolError, ToolOutput, fs::truncate_utf8, tool::arguments};

pub struct ReadFile;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Args {
    path: String,
    offset: Option<usize>,
    limit: Option<usize>,
}

#[async_trait]
impl Tool for ReadFile {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "read_file".into(),
            description: "Read a UTF-8 text file with one-based line numbers. Use offset and limit for large files.".into(),
            input_schema: json!({
                "type": "object",
                "additionalProperties": false,
                "required": ["path"],
                "properties": {
                    "path": { "type": "string", "description": "Workspace-relative file path" },
                    "offset": { "type": "integer", "minimum": 1, "default": 1 },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 2000, "default": 400 }
                }
            }),
        }
    }

    async fn execute(&self, value: Value, context: &ToolContext) -> Result<ToolOutput, ToolError> {
        let args: Args = arguments(value, "read_file")?;
        let path = context.workspace.resolve(&args.path)?;
        let offset = args.offset.unwrap_or(1);
        let limit = args.limit.unwrap_or(400).min(2000);
        if offset == 0 || limit == 0 {
            return Err(ToolError::invalid("read_file", "offset and limit must be at least 1"));
        }
        let read_limit = context.max_output_bytes.saturating_mul(16).max(1024) as u64;
        let file = fs::File::open(&path).await.map_err(|error| ToolError::io(&path, error))?;
        let mut bytes = Vec::new();
        file.take(read_limit + 1)
            .read_to_end(&mut bytes)
            .await
            .map_err(|error| ToolError::io(&path, error))?;
        let input_truncated = bytes.len() as u64 > read_limit;
        bytes.truncate(read_limit as usize);
        let decoded = String::from_utf8_lossy(&bytes);
        let lines = decoded.lines().collect::<Vec<_>>();
        let total_lines = lines.len();
        let selected = lines
            .iter()
            .skip(offset.saturating_sub(1))
            .take(limit)
            .enumerate()
            .map(|(index, line)| format!("{:>6}\t{}", offset + index, line))
            .collect::<Vec<_>>()
            .join("\n");
        let (output, output_truncated) = truncate_utf8(&selected, context.max_output_bytes);
        let truncated =
            input_truncated || output_truncated || offset.saturating_add(limit) <= total_lines;
        Ok(ToolOutput::text(output)
            .with_structured(json!({
                "path": context.workspace.display_path(&path),
                "offset": offset,
                "returned_lines": selected.lines().count(),
                "total_lines_in_read_window": total_lines,
                "truncated": truncated,
            }))
            .truncated(truncated))
    }
}

#[cfg(test)]
mod tests {
    use tempfile::tempdir;

    use super::*;
    use crate::Workspace;

    #[tokio::test]
    async fn reads_a_bounded_line_window() {
        let temp = tempdir().unwrap();
        fs::write(temp.path().join("test.txt"), "one\ntwo\nthree\nfour").await.unwrap();
        let context = ToolContext::new(Workspace::new(temp.path()).unwrap());
        let output = ReadFile
            .execute(json!({"path":"test.txt","offset":2,"limit":2}), &context)
            .await
            .unwrap();
        assert_eq!(output.output, "     2\ttwo\n     3\tthree");
        assert!(output.truncated);
    }
}
