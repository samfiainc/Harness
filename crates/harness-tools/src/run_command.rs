use async_trait::async_trait;
use harness_core::ToolSpec;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::process::Command;

use crate::{
    Tool, ToolContext, ToolError, ToolOutput,
    fs::truncate_utf8,
    process_policy::validate_working_directory,
    shell::{Capture, DEFAULT_KILL_GRACE, EnvPolicy, ProcessLimits, plan_timeout, run_process},
    tool::arguments,
};

/// Runs one executable directly, without a shell, with the same hardening as `bash`.
pub struct RunCommand;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Args {
    command: String,
    #[serde(default)]
    args: Vec<String>,
    cwd: Option<String>,
    timeout_ms: Option<u64>,
}

#[async_trait]
impl Tool for RunCommand {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "run_command".into(),
            description: "Run one executable with an exact argument list in the workspace; no shell, so nothing is expanded or interpreted. Returns the exit code with stdout and stderr separately (long output keeps its first and last part). Stdin is closed, credentials are removed from the environment, and the process tree is killed on timeout. Use bash for pipes and redirects.".into(),
            input_schema: json!({
                "type": "object",
                "additionalProperties": false,
                "required": ["command"],
                "properties": {
                    "command": { "type": "string", "minLength": 1, "description": "Executable name or path" },
                    "args": { "type": "array", "items": { "type": "string" }, "default": [], "description": "Arguments passed verbatim" },
                    "cwd": { "type": "string", "description": "Workspace-relative working directory; defaults to the workspace root" },
                    "timeout_ms": { "type": "integer", "minimum": 1, "description": "Kill the command after this many milliseconds; capped by the session's tool timeout" }
                }
            }),
        }
    }

    async fn execute(&self, value: Value, context: &ToolContext) -> Result<ToolOutput, ToolError> {
        let args: Args = arguments(value, "run_command")?;
        if args.command.trim().is_empty() {
            return Err(ToolError::invalid("run_command", "command must not be empty"));
        }
        if args.command.contains('\0') || args.args.iter().any(|arg| arg.contains('\0')) {
            return Err(ToolError::invalid("run_command", "arguments must not contain NUL bytes"));
        }
        if args.timeout_ms == Some(0) {
            return Err(ToolError::invalid("run_command", "timeout_ms must be at least 1"));
        }
        let cwd =
            validate_working_directory(&context.workspace, args.cwd.as_deref().unwrap_or(""))?;
        let (timeout, kill_grace) =
            plan_timeout(args.timeout_ms, context.timeout, DEFAULT_KILL_GRACE);
        let mut command = Command::new(crate::resolve_program(args.command.as_ref()));
        command.args(&args.args).current_dir(&cwd);
        EnvPolicy::default().apply(&mut command, context.workspace.root());

        // Each stream gets half of the budget, split between its head and its tail.
        let stream = context.max_output_bytes / 2;
        let split = (stream / 2, stream - stream / 2);
        let limits = ProcessLimits { timeout, kill_grace, stdout: split, stderr: split };
        let outcome =
            run_process(command, &args.command, Capture::Separate, limits, &context.cancellation)
                .await?;

        let status = if outcome.timed_out {
            format!("timed out after {} ms", timeout.as_millis())
        } else if let Some(signal) = outcome.signal() {
            format!("signal {signal}")
        } else {
            outcome.status.code().map_or_else(|| "unknown".into(), |code| code.to_string())
        };
        let text = format!(
            "exit code: {status}\n--- stdout ---\n{}\n--- stderr ---\n{}",
            outcome.stdout.text.trim_end(),
            outcome.stderr.text.trim_end(),
        );
        let (output, output_truncated) = truncate_utf8(&text, context.max_output_bytes);
        let truncated =
            outcome.stdout.truncated() || outcome.stderr.truncated() || output_truncated;
        Ok(ToolOutput::text(output)
            .with_structured(json!({
                "command": args.command,
                "args": args.args,
                "cwd": context.workspace.display_path(&cwd),
                "exit_code": outcome.status.code(),
                "signal": outcome.signal(),
                "success": outcome.status.success() && !outcome.timed_out,
                "timed_out": outcome.timed_out,
                "timeout_ms": u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX),
                "duration_ms": u64::try_from(outcome.duration.as_millis()).unwrap_or(u64::MAX),
                "stdout_truncated": outcome.stdout.truncated(),
                "stderr_truncated": outcome.stderr.truncated(),
            }))
            .truncated(truncated))
    }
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

    #[cfg(unix)]
    #[tokio::test]
    async fn timeout_kills_the_command_and_reports_partial_output() {
        let temp = tempdir().unwrap();
        let context = ToolContext::new(Workspace::new(temp.path()).unwrap());
        let output = RunCommand
            .execute(
                json!({"command":"sh","args":["-c","echo before; sleep 300"],"timeout_ms":200}),
                &context,
            )
            .await
            .unwrap();
        assert!(output.output.starts_with("exit code: timed out after 200 ms"));
        assert!(output.output.contains("before"));
        assert_eq!(output.structured["timed_out"], true);
        assert_eq!(output.structured["success"], false);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn arguments_are_passed_verbatim_without_a_shell() {
        let temp = tempdir().unwrap();
        let context = ToolContext::new(Workspace::new(temp.path()).unwrap());
        let output = RunCommand
            .execute(json!({"command":"printf","args":["%s","$HOME; echo * | cat"]}), &context)
            .await
            .unwrap();
        assert!(output.output.contains("$HOME; echo * | cat"));
        assert_eq!(output.structured["exit_code"], 0);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn environment_is_scrubbed_and_non_interactive() {
        let temp = tempdir().unwrap();
        let context = ToolContext::new(Workspace::new(temp.path()).unwrap());
        let output = RunCommand
            .execute(json!({"command":"sh","args":["-c","echo $CI-$TERM-$PAGER; cat"]}), &context)
            .await
            .unwrap();
        assert!(output.output.contains("1-dumb-cat"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn long_output_keeps_head_and_tail_of_each_stream() {
        let temp = tempdir().unwrap();
        let mut context = ToolContext::new(Workspace::new(temp.path()).unwrap());
        context.max_output_bytes = 4096;
        let output = RunCommand
            .execute(json!({"command":"sh","args":["-c","seq 1 100000"]}), &context)
            .await
            .unwrap();
        assert!(output.truncated);
        assert_eq!(output.structured["stdout_truncated"], true);
        assert_eq!(output.structured["stderr_truncated"], false);
        assert!(output.output.contains("--- stdout ---\n1\n2\n"));
        assert!(output.output.contains("100000\n--- stderr ---"));
    }

    #[tokio::test]
    async fn rejects_invalid_arguments_and_directories() {
        let temp = tempdir().unwrap();
        let context = ToolContext::new(Workspace::new(temp.path()).unwrap());
        for arguments in [
            json!({"command": ""}),
            json!({"command": "true", "timeout_ms": 0}),
            json!({"command": "true", "args": ["a\u{0}b"]}),
        ] {
            let error = RunCommand.execute(arguments, &context).await.unwrap_err();
            assert!(matches!(error, ToolError::InvalidArguments { .. }), "{error}");
        }
        let error = RunCommand
            .execute(json!({"command": "true", "cwd": ".."}), &context)
            .await
            .unwrap_err();
        assert!(matches!(error, ToolError::OutsideWorkspace(_)), "{error}");
        let error = RunCommand
            .execute(json!({"command": "definitely-not-a-real-program-xyz"}), &context)
            .await
            .unwrap_err();
        assert!(matches!(error, ToolError::Io { .. }), "{error}");
    }
}
