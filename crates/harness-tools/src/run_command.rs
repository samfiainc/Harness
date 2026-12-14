use async_trait::async_trait;
use harness_core::ToolSpec;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    process::Command,
};

use crate::{Tool, ToolContext, ToolError, ToolOutput, fs::truncate_utf8, tool::arguments};

pub struct RunCommand;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Args {
    command: String,
    #[serde(default)]
    args: Vec<String>,
    cwd: Option<String>,
}

#[derive(Debug)]
struct Captured {
    bytes: Vec<u8>,
    truncated: bool,
}

#[async_trait]
impl Tool for RunCommand {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "run_command".into(),
            description: "Run an executable directly in the workspace with bounded captured output. No shell is implied; invoke a shell explicitly only when needed.".into(),
            input_schema: json!({
                "type": "object",
                "additionalProperties": false,
                "required": ["command"],
                "properties": {
                    "command": { "type": "string", "minLength": 1, "description": "Executable name or path" },
                    "args": { "type": "array", "items": { "type": "string" }, "default": [] },
                    "cwd": { "type": "string", "description": "Optional workspace-relative working directory" }
                }
            }),
        }
    }

    async fn execute(&self, value: Value, context: &ToolContext) -> Result<ToolOutput, ToolError> {
        let args: Args = arguments(value, "run_command")?;
        if args.command.trim().is_empty() {
            return Err(ToolError::invalid("run_command", "command must not be empty"));
        }
        let cwd = context.workspace.resolve(args.cwd.as_deref().unwrap_or(""))?;
        let mut command = Command::new(&args.command);
        command
            .args(&args.args)
            .current_dir(&cwd)
            .env("HARNESS", "1")
            .env("HARNESS_WORKSPACE", context.workspace.root())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .stdin(std::process::Stdio::null())
            .kill_on_drop(true);
        let mut child = command.spawn().map_err(|error| ToolError::io(&args.command, error))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| ToolError::Denied("failed to capture stdout".into()))?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| ToolError::Denied("failed to capture stderr".into()))?;
        let limit = context.max_output_bytes / 2;
        let stdout_task = tokio::spawn(capture_limited(stdout, limit));
        let stderr_task = tokio::spawn(capture_limited(stderr, limit));

        let status = tokio::select! {
            biased;
            () = context.cancellation.cancelled() => {
                child.kill().await.map_err(|error| ToolError::io(&args.command, error))?;
                let _ = child.wait().await;
                return Err(ToolError::Cancelled);
            }
            status = child.wait() => status.map_err(|error| ToolError::io(&args.command, error))?,
        };
        let stdout = stdout_task
            .await
            .map_err(|error| ToolError::Denied(format!("stdout capture failed: {error}")))?;
        let stderr = stderr_task
            .await
            .map_err(|error| ToolError::Denied(format!("stderr capture failed: {error}")))?;
        let stdout_text = String::from_utf8_lossy(&stdout.bytes);
        let stderr_text = String::from_utf8_lossy(&stderr.bytes);
        let text = format!(
            "exit code: {}\n--- stdout ---\n{}\n--- stderr ---\n{}",
            status.code().map_or_else(|| "signal".into(), |code| code.to_string()),
            stdout_text.trim_end(),
            stderr_text.trim_end(),
        );
        let (output, output_truncated) = truncate_utf8(&text, context.max_output_bytes);
        Ok(ToolOutput::text(output)
            .with_structured(json!({
                "command": args.command,
                "args": args.args,
                "cwd": context.workspace.display_path(&cwd),
                "exit_code": status.code(),
                "success": status.success(),
                "stdout_truncated": stdout.truncated,
                "stderr_truncated": stderr.truncated,
            }))
            .truncated(stdout.truncated || stderr.truncated || output_truncated))
    }
}

async fn capture_limited<R>(mut reader: R, limit: usize) -> Captured
where
    R: AsyncRead + Unpin,
{
    let mut retained = Vec::with_capacity(limit.min(8192));
    let mut truncated = false;
    let mut buffer = [0_u8; 8192];
    loop {
        match reader.read(&mut buffer).await {
            Ok(0) | Err(_) => break,
            Ok(read) => {
                let remaining = limit.saturating_sub(retained.len());
                retained.extend_from_slice(&buffer[..read.min(remaining)]);
                truncated |= read > remaining;
            }
        }
    }
    Captured { bytes: retained, truncated }
}

#[cfg(test)]
mod tests {
    use tempfile::tempdir;

    use super::*;
    use crate::Workspace;

    #[cfg(unix)]
    #[tokio::test]
    async fn captures_exit_code_and_both_streams() {
        let temp = tempdir().unwrap();
        let context = ToolContext::new(Workspace::new(temp.path()).unwrap());
        let output = RunCommand
            .execute(
                json!({"command":"sh","args":["-c","printf out; printf err >&2; exit 7"]}),
                &context,
            )
            .await
            .unwrap();
        assert!(output.output.contains("exit code: 7"));
        assert!(output.output.contains("out"));
        assert!(output.output.contains("err"));
        assert_eq!(output.structured["success"], false);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn drains_large_output_without_unbounded_retention() {
        let temp = tempdir().unwrap();
        let mut context = ToolContext::new(Workspace::new(temp.path()).unwrap());
        context.max_output_bytes = 128;
        let output = RunCommand
            .execute(json!({"command":"sh","args":["-c","yes 123456789 | head -n 1000"]}), &context)
            .await
            .unwrap();
        assert!(output.truncated);
        assert!(output.output.len() < 256);
    }
}
