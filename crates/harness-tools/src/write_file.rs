//! `write_file`: create or fully replace a text file.

use async_trait::async_trait;
use harness_core::ToolSpec;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::fs;

use crate::{
    Tool, ToolContext, ToolError, ToolOutput,
    diff::diff_stats,
    edit_file::{LineEnding, MAX_EDIT_FILE_BYTES, commit_change, lock_path, write_target},
    tool::arguments,
    truncate::{format_bytes, pluralize, truncate_middle},
};

const UTF8_BOM: &str = "\u{feff}";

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
            description: "Create a file, or replace the entire contents of an existing one, atomically. \
Parent directories are created as needed. `content` must be the complete file: nothing from the old file is kept. \
To change part of an existing file use edit_file or multi_edit instead; they are cheaper and cannot drop unrelated content. \
When overwriting, the existing file's CRLF line endings, BOM and permissions are preserved.".into(),
            input_schema: json!({
                "type": "object",
                "additionalProperties": false,
                "required": ["path", "content"],
                "properties": {
                    "path": { "type": "string", "description": "Workspace-relative file path" },
                    "content": { "type": "string", "description": "Complete new file contents" }
                }
            }),
        }
    }

    async fn execute(&self, value: Value, context: &ToolContext) -> Result<ToolOutput, ToolError> {
        let args: Args = arguments(value, "write_file")?;
        let requested = context.workspace.resolve(&args.path)?;
        let display_path = context.workspace.display_path(&requested);
        if display_path.is_empty() {
            return Err(ToolError::invalid(
                "write_file",
                "path must name a file, not the workspace root",
            ));
        }
        let path = write_target(requested).await;
        let _lock = lock_path(&path).await;

        let existing = match fs::metadata(&path).await {
            Ok(metadata) if metadata.is_dir() => {
                return Err(ToolError::Edit(format!(
                    "{display_path} is a directory; choose a file path inside it"
                )));
            }
            Ok(_) => {
                Some(fs::read(&path).await.map_err(|error| ToolError::io(&display_path, error))?)
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(ToolError::io(&display_path, error)),
        };
        // Text that can be compared with the new content; absent for binary or huge files.
        let previous = existing
            .as_deref()
            .filter(|bytes| bytes.len() as u64 <= MAX_EDIT_FILE_BYTES && !bytes.contains(&0))
            .and_then(|bytes| std::str::from_utf8(bytes).ok());

        let mut content = args.content;
        let mut notes = Vec::new();
        if let Some(previous) = previous {
            let body = previous.strip_prefix(UTF8_BOM).unwrap_or(previous);
            if LineEnding::detect(body) == LineEnding::Crlf
                && LineEnding::detect(&content) == LineEnding::Lf
            {
                content = LineEnding::Crlf.apply(&content).into_owned();
                notes.push("kept the file's CRLF line endings");
            }
            if previous.starts_with(UTF8_BOM) && !content.starts_with(UTF8_BOM) {
                content.insert_str(0, UTF8_BOM);
                notes.push("kept the file's byte-order mark");
            }
        }

        let created = existing.is_none();
        let lines = content.lines().count();
        let size = format_bytes(content.len());
        let unchanged = existing.as_deref() == Some(content.as_bytes());
        let stats = previous.map(|previous| diff_stats(previous, &content));
        if !unchanged {
            commit_change(context, &path, &display_path, existing.as_deref(), content.as_bytes())
                .await?;
        }

        let shape = format!("{}, {size}", pluralize(lines, "line"));
        let mut output = if unchanged {
            format!("{display_path} already has exactly this content; nothing was written")
        } else if created {
            format!("Created {display_path} ({shape})")
        } else if let Some(stats) = stats {
            format!("Overwrote {display_path} ({stats}; now {shape})")
        } else {
            format!("Overwrote {display_path} (now {shape})")
        };
        for note in &notes {
            output.push_str("\nNote: ");
            output.push_str(note);
        }
        Ok(ToolOutput::text(truncate_middle(&output, context.max_output_bytes).text)
            .with_structured(json!({
                "path": display_path,
                "bytes": content.len(),
                "lines": lines,
                "created": created,
                "changed": !unchanged,
                "added": stats.map(|stats| stats.added),
                "removed": stats.map(|stats| stats.removed),
            })))
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use tempfile::tempdir;
    use tokio::fs;

    use super::*;
    use crate::Workspace;

    async fn write(root: &Path, path: &str, content: &str) -> Result<ToolOutput, ToolError> {
        WriteFile
            .execute(
                json!({"path": path, "content": content}),
                &ToolContext::new(Workspace::new(root).unwrap()),
            )
            .await
    }

    #[tokio::test]
    async fn creates_nested_files() {
        let temp = tempdir().unwrap();
        let output = write(temp.path(), "src/new.txt", "hello\nworld\n").await.unwrap();
        assert_eq!(
            fs::read_to_string(temp.path().join("src/new.txt")).await.unwrap(),
            "hello\nworld\n"
        );
        assert_eq!(output.output, "Created src/new.txt (2 lines, 12 B)");
        assert_eq!(
            output.structured,
            json!({"path":"src/new.txt","bytes":12,"lines":2,"created":true,"changed":true,"added":null,"removed":null})
        );
    }

    #[tokio::test]
    async fn overwriting_reports_line_stats() {
        let temp = tempdir().unwrap();
        fs::write(temp.path().join("a.txt"), "one\ntwo\nthree\n").await.unwrap();
        let output = write(temp.path(), "a.txt", "one\n2\nthree\nfour\n").await.unwrap();
        assert_eq!(output.output, "Overwrote a.txt (+2 -1; now 4 lines, 17 B)");
        assert_eq!(output.structured["created"], false);
        assert_eq!(output.structured["added"], 2);
        assert_eq!(output.structured["removed"], 1);
    }

    #[tokio::test]
    async fn identical_content_is_not_rewritten() {
        let temp = tempdir().unwrap();
        let path = temp.path().join("a.txt");
        fs::write(&path, "same\n").await.unwrap();
        let before = fs::metadata(&path).await.unwrap().modified().unwrap();
        let output = write(temp.path(), "a.txt", "same\n").await.unwrap();
        assert!(output.output.contains("nothing was written"), "{}", output.output);
        assert_eq!(output.structured["changed"], false);
        assert_eq!(fs::metadata(&path).await.unwrap().modified().unwrap(), before);
    }

    #[tokio::test]
    async fn overwriting_keeps_crlf_and_bom() {
        let temp = tempdir().unwrap();
        let path = temp.path().join("win.txt");
        fs::write(&path, b"\xEF\xBB\xBFold\r\ntext\r\n").await.unwrap();
        let output = write(temp.path(), "win.txt", "new\ntext\nmore\n").await.unwrap();
        assert_eq!(fs::read(&path).await.unwrap(), b"\xEF\xBB\xBFnew\r\ntext\r\nmore\r\n");
        assert!(output.output.contains("Note: kept the file's CRLF line endings"));
        assert!(output.output.contains("Note: kept the file's byte-order mark"));
    }

    #[tokio::test]
    async fn binary_files_can_be_replaced_without_text_stats() {
        let temp = tempdir().unwrap();
        fs::write(temp.path().join("blob"), b"\0\xff\0").await.unwrap();
        let output = write(temp.path(), "blob", "text now\n").await.unwrap();
        assert_eq!(output.output, "Overwrote blob (now 1 line, 9 B)");
        assert_eq!(output.structured["added"], Value::Null);
    }

    #[tokio::test]
    async fn directories_and_the_root_are_rejected() {
        let temp = tempdir().unwrap();
        fs::create_dir(temp.path().join("dir")).await.unwrap();
        let directory = write(temp.path(), "dir", "x").await.unwrap_err();
        assert!(directory.to_string().contains("dir is a directory"), "{directory}");
        let root = write(temp.path(), ".", "x").await.unwrap_err();
        assert!(root.to_string().contains("must name a file"), "{root}");
        assert!(temp.path().join("dir").is_dir());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn preserves_permissions_and_symlinks() {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempdir().unwrap();
        let target = temp.path().join("run.sh");
        fs::write(&target, "old").await.unwrap();
        fs::set_permissions(&target, std::fs::Permissions::from_mode(0o755)).await.unwrap();
        fs::symlink("run.sh", temp.path().join("alias.sh")).await.unwrap();
        write(temp.path(), "alias.sh", "new").await.unwrap();
        assert_eq!(fs::read_to_string(&target).await.unwrap(), "new");
        assert_eq!(fs::metadata(&target).await.unwrap().permissions().mode() & 0o777, 0o755);
        assert!(fs::symlink_metadata(temp.path().join("alias.sh")).await.unwrap().is_symlink());
    }

    #[tokio::test]
    async fn unicode_content_round_trips() {
        let temp = tempdir().unwrap();
        let content = "héllo 🦀 界\n\u{200b}zero-width\n";
        write(temp.path(), "ünï/ço∂é.txt", content).await.unwrap();
        assert_eq!(fs::read_to_string(temp.path().join("ünï/ço∂é.txt")).await.unwrap(), content);
    }
}
