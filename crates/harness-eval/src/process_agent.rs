//! An [`EvalAgent`] that runs an external program once per attempt.
//!
//! This is how a suite is run against a built `harness` binary without
//! linking the agent runtime: the program is started in the attempt's
//! workspace, and its standard output is read as the JSON report that
//! `harness --json run` prints. Any other program works too; output that is
//! not a JSON object is taken as the response text.

use std::{collections::BTreeMap, path::Path, time::Duration};

use async_trait::async_trait;
use serde_json::Value;
use tokio::process::Command;

use crate::{
    AgentError, AgentFactory, AgentOutcome, AgentRequest, AgentStatus, EvalAgent, TaskSpec,
    TokenUsage, json,
    process::{self, ProcessEnd},
};

/// Bytes of the program's standard output that are read. The report must fit.
const MAX_REPORT_BYTES: usize = 2 * 1024 * 1024;
/// Extra time the process gets beyond the runner's own deadline, so that the
/// runner's timeout (which is the one recorded) always fires first.
const DEADLINE_MARGIN: Duration = Duration::from_secs(30);

/// A program to run for every attempt.
///
/// In arguments and environment values these placeholders are replaced:
///
/// | Placeholder | Value |
/// | --- | --- |
/// | `{prompt}` | the task prompt |
/// | `{workspace}` | the attempt's workspace (also the working directory) |
/// | `{attempt_dir}` | the attempt's durable artifact directory |
/// | `{task_id}` | the task id |
/// | `{reference_script}` | the task's reference script; an error if it has none |
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProcessAgent {
    program: String,
    args: Vec<String>,
    env: BTreeMap<String, String>,
    env_remove: Vec<String>,
    incomplete_exit_codes: Vec<i32>,
}

impl ProcessAgent {
    #[must_use]
    pub fn new(program: impl Into<String>) -> Self {
        Self {
            program: program.into(),
            args: Vec::new(),
            env: BTreeMap::new(),
            env_remove: Vec::new(),
            incomplete_exit_codes: Vec::new(),
        }
    }

    #[must_use]
    pub fn arg(mut self, argument: impl Into<String>) -> Self {
        self.args.push(argument.into());
        self
    }

    #[must_use]
    pub fn args(mut self, arguments: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.args.extend(arguments.into_iter().map(Into::into));
        self
    }

    #[must_use]
    pub fn env(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.env.insert(key.into(), value.into());
        self
    }

    /// Remove an inherited environment variable.
    #[must_use]
    pub fn env_remove(mut self, key: impl Into<String>) -> Self {
        self.env_remove.push(key.into());
        self
    }

    /// Treat this exit status as "ran, but stopped early" rather than as an
    /// error. The workspace is still verified.
    #[must_use]
    pub fn incomplete_exit_code(mut self, code: i32) -> Self {
        self.incomplete_exit_codes.push(code);
        self
    }

    /// `harness --json run` with every tool call pre-approved, session data
    /// kept in the attempt directory, and whatever provider the environment
    /// configures. Append model flags with [`Self::args`], after which the
    /// prompt is passed last.
    ///
    /// Exit status 2 (stopped at a limit) is reported as incomplete.
    #[must_use]
    pub fn harness(binary: impl Into<String>, extra_args: &[&str]) -> Self {
        Self::new(binary)
            .args(["--workspace", "{workspace}", "--data-dir", "{attempt_dir}/harness-data"])
            .args(["--json", "run", "--mode", "auto", "--no-subagents"])
            .args(extra_args.iter().copied())
            .args(["--", "{prompt}"])
            .env("NO_COLOR", "1")
            .incomplete_exit_code(3)
    }

    /// [`Self::harness`] with the offline `mock` provider replaying each
    /// task's reference script: a deterministic end-to-end run of the real
    /// tools and agent loop, with no network and no model.
    ///
    /// Context compaction is turned off. Compaction asks the model for a
    /// summary, and with a scripted model that request would silently consume
    /// the next scripted turn.
    #[must_use]
    pub fn harness_reference(binary: impl Into<String>) -> Self {
        let mut agent = Self::harness(binary, &["--provider", "mock", "--no-compaction"])
            .env("HARNESS_MOCK_SCRIPT", "{reference_script}");
        for variable in ["HARNESS_MODEL", "HARNESS_PROVIDER", "HARNESS_MODE", "HARNESS_DATA_DIR"] {
            agent = agent.env_remove(variable);
        }
        agent
    }

    fn expand(&self, template: &str, request: &AgentRequest<'_>) -> Result<String, AgentError> {
        let mut expanded = template
            .replace("{workspace}", &request.workspace.to_string_lossy())
            .replace("{attempt_dir}", &request.attempt_dir.to_string_lossy())
            .replace("{task_id}", &request.task.id);
        if expanded.contains("{reference_script}") {
            let script = request.task.reference_script_path().ok_or_else(|| {
                AgentError::new(format!(
                    "task {:?} has no reference_script to replay",
                    request.task.id
                ))
            })?;
            expanded = expanded.replace("{reference_script}", &script.to_string_lossy());
        }
        // Last, so that text inside the prompt is never treated as a placeholder.
        Ok(expanded.replace("{prompt}", request.prompt))
    }
}

#[async_trait]
impl AgentFactory for ProcessAgent {
    async fn create(
        &self,
        _task: &TaskSpec,
        _workspace: &Path,
    ) -> Result<Box<dyn EvalAgent>, AgentError> {
        Ok(Box::new(self.clone()))
    }
}

#[async_trait]
impl EvalAgent for ProcessAgent {
    async fn run(&self, request: AgentRequest<'_>) -> Result<AgentOutcome, AgentError> {
        let mut command = Command::new(self.expand(&self.program, &request)?);
        command.current_dir(request.workspace);
        for argument in &self.args {
            command.arg(self.expand(argument, &request)?);
        }
        for key in &self.env_remove {
            command.env_remove(key);
        }
        for (key, value) in &self.env {
            command.env(key, self.expand(value, &request)?);
        }
        let run = process::run_bounded(
            command,
            request.timeout.saturating_add(DEADLINE_MARGIN),
            &request.cancellation,
            MAX_REPORT_BYTES,
        )
        .await;

        // Keep the raw streams next to the result: they are the transcript
        // of last resort when the program fails.
        for (name, stream) in [("agent.stdout.txt", &run.stdout), ("agent.stderr.txt", &run.stderr)]
        {
            let _ = json::write_text(&request.attempt_dir.join(name), stream.text.as_bytes()).await;
        }

        let status = match run.end {
            ProcessEnd::Exited(Some(0)) => AgentStatus::Completed,
            ProcessEnd::Exited(Some(code)) if self.incomplete_exit_codes.contains(&code) => {
                AgentStatus::Incomplete
            }
            _ => {
                return Err(AgentError::new(format!("{} {}", self.program, run.failure_summary())));
            }
        };
        Ok(parse_report(&run.stdout.text, run.stdout.truncated, status))
    }
}

/// Read the program's output as a `harness --json run` report when it is one.
fn parse_report(stdout: &str, truncated: bool, status: AgentStatus) -> AgentOutcome {
    let report = (!truncated)
        .then(|| serde_json::from_str::<Value>(stdout.trim()).ok())
        .flatten()
        .filter(Value::is_object);
    let Some(report) = report else {
        return AgentOutcome { status, ..AgentOutcome::completed(stdout.trim()) };
    };
    let text = |key: &str| report.get(key).and_then(Value::as_str).map(str::to_owned);
    let number = |value: &Value, key: &str| value.get(key).and_then(Value::as_u64).unwrap_or(0);
    let usage = report.get("usage").map_or_else(TokenUsage::default, |usage| TokenUsage {
        input_tokens: number(usage, "input_tokens"),
        output_tokens: number(usage, "output_tokens"),
        cache_read_tokens: number(usage, "cache_read_tokens"),
        cache_write_tokens: number(usage, "cache_write_tokens"),
    });
    let finish_reason = text("finish_reason");
    let finished = finish_reason.as_deref().is_none_or(|reason| reason == "completed");
    AgentOutcome {
        status: if finished { status } else { AgentStatus::Incomplete },
        response: text("response").unwrap_or_default(),
        usage,
        cost_usd: report
            .get("cost_usd")
            .and_then(Value::as_f64)
            .filter(|cost| cost.is_finite() && *cost >= 0.0),
        steps: report.get("steps").and_then(Value::as_u64),
        transcript: text("session_id").map(|session| format!("session {session}")),
        detail: finish_reason
            .filter(|_| !finished)
            .map(|reason| format!("finish_reason: {reason}")),
    }
}

#[cfg(all(test, unix))]
mod tests {
    use tempfile::{TempDir, tempdir};
    use tokio_util::sync::CancellationToken;

    use super::*;
    use crate::{TASK_SCHEMA_VERSION, Verifier, WorkspaceSource};

    struct Scratch {
        root: TempDir,
        task: TaskSpec,
    }

    impl Scratch {
        fn new(reference_script: Option<&str>) -> Self {
            let root = tempdir().unwrap();
            for directory in ["workspace", "attempt", "task"] {
                std::fs::create_dir(root.path().join(directory)).unwrap();
            }
            let task = TaskSpec {
                schema_version: TASK_SCHEMA_VERSION,
                id: "demo".into(),
                title: String::new(),
                category: String::new(),
                tags: Vec::new(),
                prompt: "Say {workspace} & 'quote' \"it\"".into(),
                workspace: WorkspaceSource::Empty,
                requires: Vec::new(),
                timeout_ms: None,
                verifier: Verifier::Path { path: "x".into(), exists: true },
                reference_script: reference_script.map(Into::into),
                root: root.path().join("task"),
            };
            Self { root, task }
        }

        async fn run(&self, agent: &ProcessAgent) -> Result<AgentOutcome, AgentError> {
            self.run_with(agent, CancellationToken::new()).await
        }

        async fn run_with(
            &self,
            agent: &ProcessAgent,
            cancellation: CancellationToken,
        ) -> Result<AgentOutcome, AgentError> {
            agent
                .run(AgentRequest {
                    task: &self.task,
                    prompt: &self.task.prompt,
                    workspace: &self.root.path().join("workspace"),
                    attempt_dir: &self.root.path().join("attempt"),
                    attempt: 1,
                    timeout: Duration::from_secs(20),
                    cancellation,
                })
                .await
        }
    }

    fn shell(script: &str) -> ProcessAgent {
        ProcessAgent::new("sh").args(["-c", script, "sh"])
    }

    #[tokio::test]
    async fn placeholders_reach_the_program_verbatim() {
        let scratch = Scratch::new(Some("reference.json"));
        let agent = shell(
            "printf '%s\\n' \"$1\" > prompt.txt; printf '%s' \"$2|$3|$SCRIPT\" > \"$4/seen.txt\"; pwd",
        )
        .args(["{prompt}", "{task_id}", "{workspace}", "{attempt_dir}"])
        .env("SCRIPT", "{reference_script}");
        let outcome = scratch.run(&agent).await.unwrap();
        assert_eq!(outcome.status, AgentStatus::Completed);
        let workspace = scratch.root.path().join("workspace");
        // The prompt is one argument: no shell splitting, and placeholders
        // inside the prompt text are not expanded.
        assert_eq!(
            std::fs::read_to_string(workspace.join("prompt.txt")).unwrap(),
            "Say {workspace} & 'quote' \"it\"\n"
        );
        let seen = std::fs::read_to_string(scratch.root.path().join("attempt/seen.txt")).unwrap();
        assert_eq!(
            seen,
            format!(
                "demo|{}|{}",
                workspace.display(),
                scratch.root.path().join("task/reference.json").display()
            )
        );
        assert!(Path::new(&outcome.response).ends_with("workspace"), "cwd is the workspace");
        assert!(scratch.root.path().join("attempt/agent.stdout.txt").is_file());
    }

    #[tokio::test]
    async fn harness_json_reports_are_parsed() {
        let scratch = Scratch::new(None);
        let report = r#"{"session_id":"abc123","finish_reason":"completed","steps":4,
            "response":"All done.","usage":{"input_tokens":120,"output_tokens":30,
            "cache_read_tokens":7},"cost_usd":0.0125}"#;
        let outcome = scratch.run(&shell(&format!("cat <<'EOF'\n{report}\nEOF"))).await.unwrap();
        assert_eq!(outcome.status, AgentStatus::Completed);
        assert_eq!(outcome.response, "All done.");
        assert_eq!(outcome.steps, Some(4));
        assert_eq!(outcome.usage.input_tokens, 120);
        assert_eq!(outcome.usage.cache_read_tokens, 7);
        assert_eq!(outcome.usage.cache_write_tokens, 0);
        assert_eq!(outcome.cost_usd, Some(0.0125));
        assert_eq!(outcome.transcript.as_deref(), Some("session abc123"));
    }

    #[tokio::test]
    async fn early_stops_are_incomplete_and_failures_are_errors() {
        let scratch = Scratch::new(None);
        let limited = shell(r#"echo '{"finish_reason":"max_steps","response":"partial"}'; exit 2"#)
            .incomplete_exit_code(2);
        let outcome = scratch.run(&limited).await.unwrap();
        assert_eq!(outcome.status, AgentStatus::Incomplete);
        assert_eq!(outcome.response, "partial");
        assert_eq!(outcome.detail.as_deref(), Some("finish_reason: max_steps"));

        let error = scratch.run(&shell("echo 'no API key' >&2; exit 2")).await.unwrap_err();
        assert!(error.to_string().contains("status 2"), "{error}");
        assert!(error.to_string().contains("no API key"), "{error}");
        let stderr = scratch.root.path().join("attempt/agent.stderr.txt");
        assert_eq!(std::fs::read_to_string(stderr).unwrap(), "no API key\n");

        let missing = ProcessAgent::new("harness-eval-no-such-agent-binary");
        assert!(scratch.run(&missing).await.unwrap_err().to_string().contains("could not run"));

        let needs_script = shell("true").env("SCRIPT", "{reference_script}");
        let error = scratch.run(&needs_script).await.unwrap_err();
        assert!(error.to_string().contains("no reference_script"), "{error}");
    }

    #[tokio::test]
    async fn plain_output_is_the_response_and_cancellation_stops_the_program() {
        let scratch = Scratch::new(None);
        let outcome = scratch.run(&shell("echo 'not json'")).await.unwrap();
        assert_eq!(outcome.response, "not json");
        assert_eq!(outcome.cost_usd, None);

        let cancellation = CancellationToken::new();
        let trigger = cancellation.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            trigger.cancel();
        });
        let started = std::time::Instant::now();
        let error = scratch.run_with(&shell("sleep 30"), cancellation).await.unwrap_err();
        assert!(error.to_string().contains("cancelled"), "{error}");
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn harness_presets_put_the_prompt_last_and_isolate_the_mock_provider() {
        let live = ProcessAgent::harness("harness", &["-m", "anthropic/some-model"]);
        assert_eq!(live.args.last().map(String::as_str), Some("{prompt}"));
        assert_eq!(live.args[live.args.len() - 2], "--");
        assert!(live.args.iter().any(|argument| argument == "anthropic/some-model"));
        assert_eq!(live.incomplete_exit_codes, [3]);
        assert!(live.env_remove.is_empty(), "a live run keeps the configured provider");

        let reference = ProcessAgent::harness_reference("harness");
        assert_eq!(reference.env["HARNESS_MOCK_SCRIPT"], "{reference_script}");
        assert!(reference.env_remove.iter().any(|key| key == "HARNESS_MODEL"));
        let position = |flag: &str| reference.args.iter().position(|a| a == flag).unwrap();
        assert_eq!(reference.args[position("--provider") + 1], "mock");
        assert!(position("--provider") < position("--"));
        assert!(position("--no-compaction") < position("--"));
        assert!(!live.args.iter().any(|argument| argument == "--no-compaction"));
    }
}
