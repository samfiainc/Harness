//! Model-facing tools over [`BackgroundProcessRegistry`], plus the per-session tool state.

use std::time::Duration;

use async_trait::async_trait;
use harness_core::ToolSpec;
use regex::{Regex, RegexBuilder};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::time;
use tokio_util::sync::CancellationToken;

use crate::{
    BackgroundOutputChunk, BackgroundProcessError, BackgroundProcessId, BackgroundProcessInfo,
    BackgroundProcessRegistry, BackgroundProcessStatus, SharedTool, Tool, ToolContext, ToolError,
    ToolOutput,
    fs::truncate_utf8,
    process_policy::validate_working_directory,
    shell::{ShellConfig, validate_command_line},
    todo::{TodoList, TodoRead, TodoWrite},
    tool::arguments,
};

/// Longest `bash_output` may wait for new output in one call.
const MAX_WAIT: Duration = Duration::from_secs(30);
const WAIT_POLL_INTERVAL: Duration = Duration::from_millis(25);
/// Upper bound on a compiled output filter, so a pattern cannot exhaust memory.
const FILTER_SIZE_LIMIT: usize = 1 << 20;
const MAX_FILTER_PATTERN_BYTES: usize = 1024;

/// State that tools of one session share and that must outlive individual tool calls.
///
/// Clones refer to the same state. Dropping the last clone terminates every background
/// process the session started.
#[derive(Clone, Default)]
pub struct SessionToolState {
    /// Processes started with `bash_background`.
    pub background: BackgroundProcessRegistry,
    /// The list maintained with `todo_write`.
    pub todos: TodoList,
    /// How `bash_background` hands command lines to the shell.
    pub shell: ShellConfig,
}

impl SessionToolState {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

/// Build the tools that need per-session state: `bash_background`, `bash_output`,
/// `bash_kill`, `bash_list`, `todo_write` and `todo_read`.
#[must_use]
pub fn session_tools(state: SessionToolState) -> Vec<SharedTool> {
    let SessionToolState { background, todos, shell } = state;
    vec![
        std::sync::Arc::new(BashBackground::new(background.clone(), shell)),
        std::sync::Arc::new(BashOutput::new(background.clone())),
        std::sync::Arc::new(BashKill::new(background.clone())),
        std::sync::Arc::new(BashList::new(background)),
        std::sync::Arc::new(TodoWrite::new(todos.clone())),
        std::sync::Arc::new(TodoRead::new(todos)),
    ]
}

/// Starts a shell command that keeps running after the tool call returns.
#[derive(Clone)]
pub struct BashBackground {
    registry: BackgroundProcessRegistry,
    shell: ShellConfig,
}

/// Returns output a background process produced since the previous read.
#[derive(Clone)]
pub struct BashOutput {
    registry: BackgroundProcessRegistry,
}

/// Terminates a background process and everything it started.
#[derive(Clone)]
pub struct BashKill {
    registry: BackgroundProcessRegistry,
}

/// Lists the session's background processes.
#[derive(Clone)]
pub struct BashList {
    registry: BackgroundProcessRegistry,
}

impl BashBackground {
    #[must_use]
    pub fn new(registry: BackgroundProcessRegistry, shell: ShellConfig) -> Self {
        Self { registry, shell }
    }
}

impl BashOutput {
    #[must_use]
    pub fn new(registry: BackgroundProcessRegistry) -> Self {
        Self { registry }
    }
}

impl BashKill {
    #[must_use]
    pub fn new(registry: BackgroundProcessRegistry) -> Self {
        Self { registry }
    }
}

impl BashList {
    #[must_use]
    pub fn new(registry: BackgroundProcessRegistry) -> Self {
        Self { registry }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct StartArgs {
    command: String,
    cwd: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct OutputArgs {
    id: String,
    filter: Option<String>,
    wait_ms: Option<u64>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct KillArgs {
    id: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ListArgs {}

fn parse_id(tool: &str, id: &str) -> Result<BackgroundProcessId, ToolError> {
    id.trim().parse().map_err(|_| {
        ToolError::invalid(
            tool,
            format!("{id:?} is not a background process id; use the id returned by bash_background or bash_list"),
        )
    })
}

fn registry_error(tool: &str, error: BackgroundProcessError) -> ToolError {
    match error {
        BackgroundProcessError::UnknownProcess(id) => ToolError::invalid(
            tool,
            format!(
                "no background process {id}; it may have been forgotten after finishing (see bash_list)"
            ),
        ),
        BackgroundProcessError::Spawn { program, source } => ToolError::io(program, source),
        other => ToolError::Denied(other.to_string()),
    }
}

/// A status word plus the exit code and signal it is derived from.
struct StatusSummary {
    word: &'static str,
    exit_code: Option<i32>,
    signal: Option<i32>,
}

fn summarize(status: BackgroundProcessStatus, cancelled: bool) -> StatusSummary {
    match status {
        BackgroundProcessStatus::Running => {
            StatusSummary { word: "running", exit_code: None, signal: None }
        }
        BackgroundProcessStatus::Failed => {
            StatusSummary { word: "failed", exit_code: None, signal: None }
        }
        BackgroundProcessStatus::Exited(exit) => StatusSummary {
            word: if cancelled { "killed" } else { "exited" },
            exit_code: exit.code(),
            signal: exit_signal(exit),
        },
    }
}

#[cfg(unix)]
fn exit_signal(status: std::process::ExitStatus) -> Option<i32> {
    std::os::unix::process::ExitStatusExt::signal(&status)
}

#[cfg(not(unix))]
fn exit_signal(_status: std::process::ExitStatus) -> Option<i32> {
    None
}

fn describe(summary: &StatusSummary) -> String {
    match (summary.word, summary.exit_code, summary.signal) {
        ("exited", Some(code), _) => format!("exited with code {code}"),
        (word, _, Some(signal)) => format!("{word} by signal {signal}"),
        (word, Some(code), None) => format!("{word}, exit code {code}"),
        (word, None, None) => word.to_owned(),
    }
}

fn format_runtime(runtime: Duration) -> String {
    let seconds = runtime.as_secs();
    match seconds {
        0..60 => format!("{seconds}s"),
        60..3600 => format!("{}m{:02}s", seconds / 60, seconds % 60),
        _ => format!("{}h{:02}m", seconds / 3600, seconds % 3600 / 60),
    }
}

fn compile_filter(tool: &str, pattern: &str) -> Result<Regex, ToolError> {
    if pattern.len() > MAX_FILTER_PATTERN_BYTES {
        return Err(ToolError::invalid(
            tool,
            format!("filter is longer than {MAX_FILTER_PATTERN_BYTES} bytes"),
        ));
    }
    RegexBuilder::new(pattern)
        .size_limit(FILTER_SIZE_LIMIT)
        .build()
        .map_err(|error| ToolError::invalid(tool, format!("invalid filter regex: {error}")))
}

/// Render a chunk of output with a status line, optionally keeping only matching lines.
fn chunk_output(
    chunk: &BackgroundOutputChunk,
    filter: Option<&Regex>,
    max_output_bytes: usize,
) -> ToolOutput {
    let summary = summarize(chunk.status, chunk.cancelled);
    let mut filtered_out = 0_usize;
    let body = match filter {
        Some(filter) => chunk
            .text
            .lines()
            .filter(|line| {
                let keep = filter.is_match(line);
                filtered_out += usize::from(!keep);
                keep
            })
            .collect::<Vec<_>>()
            .join("\n"),
        None => chunk.text.trim_end_matches('\n').to_owned(),
    };
    let (mut text, clipped) = truncate_utf8(&body, max_output_bytes);
    if chunk.dropped_bytes > 0 {
        text = format!(
            "[{} earlier bytes were overwritten before being read]\n{text}",
            chunk.dropped_bytes
        );
    }
    if !text.is_empty() {
        text.push('\n');
    }
    text.push_str(&format!("[{}", describe(&summary)));
    if chunk.remaining_bytes > 0 {
        text.push_str(&format!(
            "; {} more bytes buffered, call bash_output again",
            chunk.remaining_bytes
        ));
    } else if body.is_empty() {
        text.push_str("; no new output");
    }
    text.push(']');
    if let Some(error) = &chunk.error {
        text.push_str(&format!("\n[{error}]"));
    }
    ToolOutput::text(text)
        .with_structured(json!({
            "id": chunk.id.to_string(),
            "status": summary.word,
            "exit_code": summary.exit_code,
            "signal": summary.signal,
            "dropped_bytes": chunk.dropped_bytes,
            "remaining_bytes": chunk.remaining_bytes,
            "filtered_out_lines": filtered_out,
            "error": chunk.error,
        }))
        .truncated(clipped || chunk.dropped_bytes > 0)
}

fn info_json(info: &BackgroundProcessInfo) -> Value {
    let summary = summarize(info.status, info.cancelled);
    json!({
        "id": info.id.to_string(),
        "command": info.label,
        "pid": info.pid,
        "status": summary.word,
        "exit_code": summary.exit_code,
        "signal": summary.signal,
        "started_at": info.started_at.to_rfc3339(),
        "runtime_ms": u64::try_from(info.runtime.as_millis()).unwrap_or(u64::MAX),
        "unread_bytes": info.unread_bytes,
    })
}

/// Wait until the process has unread output or has finished, up to `wait`.
async fn wait_for_news(
    registry: &BackgroundProcessRegistry,
    id: BackgroundProcessId,
    wait: Duration,
    cancellation: &CancellationToken,
) -> Result<(), BackgroundProcessError> {
    let deadline = time::Instant::now() + wait;
    loop {
        let info = registry.info(id)?;
        if info.unread_bytes > 0 || !info.status.is_running() {
            return Ok(());
        }
        tokio::select! {
            biased;
            () = cancellation.cancelled() => return Ok(()),
            () = time::sleep_until(deadline) => return Ok(()),
            () = time::sleep(WAIT_POLL_INTERVAL) => {}
        }
    }
}

#[async_trait]
impl Tool for BashBackground {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "bash_background".into(),
            description: "Start a long-running shell command (dev server, watcher, slow build) without waiting for it, and return its process id. Read its output with bash_output and stop it with bash_kill. Stdin is closed and credentials are removed from the environment. Processes are killed when the session ends.".into(),
            input_schema: json!({
                "type": "object",
                "additionalProperties": false,
                "required": ["command"],
                "properties": {
                    "command": { "type": "string", "minLength": 1, "description": "Shell command line to run" },
                    "cwd": { "type": "string", "description": "Workspace-relative working directory; defaults to the workspace root" }
                }
            }),
        }
    }

    async fn execute(&self, value: Value, context: &ToolContext) -> Result<ToolOutput, ToolError> {
        let args: StartArgs = arguments(value, "bash_background")?;
        validate_command_line("bash_background", &args.command)?;
        let cwd =
            validate_working_directory(&context.workspace, args.cwd.as_deref().unwrap_or(""))?;
        let prepared = self.shell.command(&args.command, &cwd, context.workspace.root())?;
        // Deliberately not tied to this call's cancellation: the process outlives the call
        // and ends with the registry.
        let id = self
            .registry
            .spawn_command(prepared.command, args.command.clone(), CancellationToken::new())
            .map_err(|error| registry_error("bash_background", error))?;
        if let Some(guard) = prepared.guard {
            // The sandbox's temporary directory must outlive the process.
            let registry = self.registry.clone();
            tokio::spawn(async move {
                let _ = registry.wait(id).await;
                drop(guard);
            });
        }
        let pid = self.registry.info(id).ok().and_then(|info| info.pid);
        let pid_note = pid.map_or_else(String::new, |pid| format!(" (pid {pid})"));
        Ok(ToolOutput::text(format!(
            "Started {id}{pid_note}. Use bash_output with this id to read its output and bash_kill to stop it."
        ))
        .with_structured(json!({
            "id": id.to_string(),
            "pid": pid,
            "command": args.command,
            "cwd": context.workspace.display_path(&cwd),
            "status": "running",
        })))
    }
}

#[async_trait]
impl Tool for BashOutput {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "bash_output".into(),
            description: "Return the output (stdout+stderr interleaved) a background process has produced since the last bash_output call for it, plus whether it is still running or how it exited. Each byte is returned once. Optionally wait for new output and keep only lines matching a regex.".into(),
            input_schema: json!({
                "type": "object",
                "additionalProperties": false,
                "required": ["id"],
                "properties": {
                    "id": { "type": "string", "description": "Process id returned by bash_background" },
                    "filter": { "type": "string", "description": "Regex; only matching lines are returned, the others are discarded" },
                    "wait_ms": { "type": "integer", "minimum": 0, "maximum": 30000, "default": 0, "description": "Wait up to this long for new output or exit before returning" }
                }
            }),
        }
    }

    async fn execute(&self, value: Value, context: &ToolContext) -> Result<ToolOutput, ToolError> {
        let args: OutputArgs = arguments(value, "bash_output")?;
        let id = parse_id("bash_output", &args.id)?;
        let filter = args
            .filter
            .as_deref()
            .map(|pattern| compile_filter("bash_output", pattern))
            .transpose()?;
        let failed = |error| registry_error("bash_output", error);
        if let Some(wait_ms) = args.wait_ms.filter(|wait_ms| *wait_ms > 0) {
            // Stay well inside the registry's own deadline so the read still happens.
            let wait = Duration::from_millis(wait_ms).min(MAX_WAIT).min(context.timeout / 2);
            wait_for_news(&self.registry, id, wait, &context.cancellation).await.map_err(failed)?;
            if context.cancellation.is_cancelled() {
                return Err(ToolError::Cancelled);
            }
        }
        let chunk = self.registry.read_new_output(id, context.max_output_bytes).map_err(failed)?;
        Ok(chunk_output(&chunk, filter.as_ref(), context.max_output_bytes))
    }
}

#[async_trait]
impl Tool for BashKill {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "bash_kill".into(),
            description: "Stop a background process and everything it started (SIGTERM, then SIGKILL), and return its remaining unread output and final status. Safe to call on a process that has already exited.".into(),
            input_schema: json!({
                "type": "object",
                "additionalProperties": false,
                "required": ["id"],
                "properties": {
                    "id": { "type": "string", "description": "Process id returned by bash_background" }
                }
            }),
        }
    }

    async fn execute(&self, value: Value, context: &ToolContext) -> Result<ToolOutput, ToolError> {
        let args: KillArgs = arguments(value, "bash_kill")?;
        let id = parse_id("bash_kill", &args.id)?;
        let failed = |error| registry_error("bash_kill", error);
        // If this call is abandoned mid-wait the termination request still stands.
        self.registry.kill(id).await.map_err(failed)?;
        let chunk = self.registry.read_new_output(id, context.max_output_bytes).map_err(failed)?;
        Ok(chunk_output(&chunk, None, context.max_output_bytes))
    }
}

#[async_trait]
impl Tool for BashList {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "bash_list".into(),
            description: "List this session's background processes with id, status, runtime, unread output size and command.".into(),
            input_schema: json!({
                "type": "object",
                "additionalProperties": false,
                "properties": {}
            }),
        }
    }

    async fn execute(&self, value: Value, context: &ToolContext) -> Result<ToolOutput, ToolError> {
        if !value.is_null() {
            let _: ListArgs = arguments(value, "bash_list")?;
        }
        let processes = self.registry.list();
        let running = processes.iter().filter(|info| info.status.is_running()).count();
        let mut text = if processes.is_empty() {
            "No background processes.".to_owned()
        } else {
            format!("{} background processes ({running} running)", processes.len())
        };
        for info in &processes {
            let summary = summarize(info.status, info.cancelled);
            // One row per process, whatever the command contains.
            let command = info.label.split_whitespace().collect::<Vec<_>>().join(" ");
            let (command, _) = truncate_utf8(&command, 200);
            text.push_str(&format!(
                "\n{}  {}  {}  {} unread bytes  {}",
                info.id,
                describe(&summary),
                format_runtime(info.runtime),
                info.unread_bytes,
                command.replace('\n', " "),
            ));
        }
        let (text, truncated) = truncate_utf8(&text, context.max_output_bytes);
        Ok(ToolOutput::text(text)
            .with_structured(json!({
                "processes": processes.iter().map(info_json).collect::<Vec<_>>(),
                "running": running,
            }))
            .truncated(truncated))
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::path::Path;

    use tempfile::tempdir;

    use super::*;
    use crate::Workspace;

    const TEST_TIMEOUT: Duration = Duration::from_secs(10);

    struct Tools {
        start: BashBackground,
        output: BashOutput,
        kill: BashKill,
        list: BashList,
        registry: BackgroundProcessRegistry,
    }

    fn tools() -> Tools {
        let registry = BackgroundProcessRegistry::default();
        Tools {
            start: BashBackground::new(registry.clone(), ShellConfig::new().login(false)),
            output: BashOutput::new(registry.clone()),
            kill: BashKill::new(registry.clone()),
            list: BashList::new(registry.clone()),
            registry,
        }
    }

    fn context(root: &Path) -> ToolContext {
        ToolContext::new(Workspace::new(root).unwrap())
    }

    async fn start(tools: &Tools, context: &ToolContext, command: &str) -> String {
        let output = tools.start.execute(json!({"command": command}), context).await.unwrap();
        output.structured["id"].as_str().unwrap().to_owned()
    }

    #[tokio::test]
    async fn start_read_incrementally_and_observe_exit() {
        let temp = tempdir().unwrap();
        let context = context(temp.path());
        let tools = tools();
        let started = tools
            .start
            .execute(
                json!({"command": "echo one; echo two >&2; while [ ! -e go ]; do sleep 0.02; done; echo three; exit 4"}),
                &context,
            )
            .await
            .unwrap();
        let id = started.structured["id"].as_str().unwrap().to_owned();
        assert!(id.starts_with("bg_"));
        assert!(started.output.starts_with(&format!("Started {id} (pid ")));
        assert_eq!(started.structured["status"], "running");
        assert!(started.structured["pid"].is_u64());

        // Both lines may arrive in separate reads; collect until the second one is in.
        let mut seen = String::new();
        while !seen.contains("two") {
            let output = time::timeout(
                TEST_TIMEOUT,
                tools.output.execute(json!({"id": id, "wait_ms": 5000}), &context),
            )
            .await
            .unwrap()
            .unwrap();
            assert_eq!(output.structured["status"], "running");
            seen.push_str(&output.output);
        }
        assert!(seen.contains("one"));

        let idle = tools.output.execute(json!({"id": id}), &context).await.unwrap();
        assert_eq!(idle.output, "[running; no new output]");

        std::fs::write(temp.path().join("go"), "").unwrap();
        time::timeout(TEST_TIMEOUT, tools.registry.wait(id.parse().unwrap()))
            .await
            .unwrap()
            .unwrap();
        let last = tools.output.execute(json!({"id": id}), &context).await.unwrap();
        assert_eq!(last.output, "three\n[exited with code 4]");
        assert_eq!(last.structured["status"], "exited");
        assert_eq!(last.structured["exit_code"], 4);
        let after = tools.output.execute(json!({"id": id}), &context).await.unwrap();
        assert_eq!(after.output, "[exited with code 4; no new output]");
    }

    #[tokio::test]
    async fn wait_returns_as_soon_as_the_process_exits() {
        let temp = tempdir().unwrap();
        let context = context(temp.path());
        let tools = tools();
        let id = start(&tools, &context, "sleep 0.2").await;
        let started = std::time::Instant::now();
        let output =
            tools.output.execute(json!({"id": id, "wait_ms": 20000}), &context).await.unwrap();
        assert!(started.elapsed() < Duration::from_secs(10));
        assert_eq!(output.structured["status"], "exited");
        assert_eq!(output.structured["exit_code"], 0);
    }

    #[tokio::test]
    async fn wait_gives_up_after_the_requested_time_and_on_cancellation() {
        let temp = tempdir().unwrap();
        let context = context(temp.path());
        let tools = tools();
        let id = start(&tools, &context, "sleep 300").await;
        let started = std::time::Instant::now();
        let output =
            tools.output.execute(json!({"id": id, "wait_ms": 100}), &context).await.unwrap();
        assert!(started.elapsed() >= Duration::from_millis(100));
        assert_eq!(output.output, "[running; no new output]");

        context.cancellation.cancel();
        let error =
            tools.output.execute(json!({"id": id, "wait_ms": 30000}), &context).await.unwrap_err();
        assert!(matches!(error, ToolError::Cancelled));
        // Cancelling a read does not kill the process.
        assert!(tools.registry.info(id.parse().unwrap()).unwrap().status.is_running());
    }

    #[tokio::test]
    async fn filter_keeps_only_matching_lines() {
        let temp = tempdir().unwrap();
        let context = context(temp.path());
        let tools = tools();
        let id =
            start(&tools, &context, "printf 'info: a\\nERROR: b\\ninfo: c\\nerror: d\\n'").await;
        time::timeout(TEST_TIMEOUT, tools.registry.wait(id.parse().unwrap()))
            .await
            .unwrap()
            .unwrap();
        let output = tools
            .output
            .execute(json!({"id": id, "filter": "(?i)^error"}), &context)
            .await
            .unwrap();
        assert_eq!(output.output, "ERROR: b\nerror: d\n[exited with code 0]");
        assert_eq!(output.structured["filtered_out_lines"], 2);
        // Filtered-out lines were consumed, not kept for later.
        let again = tools.output.execute(json!({"id": id}), &context).await.unwrap();
        assert_eq!(again.output, "[exited with code 0; no new output]");
    }

    #[tokio::test]
    async fn large_output_is_paged_without_loss() {
        let temp = tempdir().unwrap();
        let mut context = context(temp.path());
        context.max_output_bytes = 64;
        let tools = tools();
        let id = start(&tools, &context, "seq 1 50").await;
        time::timeout(TEST_TIMEOUT, tools.registry.wait(id.parse().unwrap()))
            .await
            .unwrap()
            .unwrap();
        let mut numbers = String::new();
        loop {
            let output = tools.output.execute(json!({"id": id}), &context).await.unwrap();
            let body = output.output.rsplit_once('[').unwrap().0;
            numbers.push_str(body.trim_end_matches('\n'));
            if output.structured["remaining_bytes"] == 0 {
                break;
            }
            assert!(output.output.contains("more bytes buffered"));
        }
        let expected = (1..=50).map(|n| n.to_string()).collect::<Vec<_>>().join("\n");
        // Page boundaries fall inside lines, so compare without the newlines.
        assert_eq!(numbers.replace('\n', ""), expected.replace('\n', ""));
    }

    #[tokio::test]
    async fn overwritten_output_is_reported() {
        let temp = tempdir().unwrap();
        let context = context(temp.path());
        let registry = BackgroundProcessRegistry::new(16);
        let start = BashBackground::new(registry.clone(), ShellConfig::new().login(false));
        let output_tool = BashOutput::new(registry.clone());
        let started = start.execute(json!({"command": "seq 1 100"}), &context).await.unwrap();
        let id = started.structured["id"].as_str().unwrap().to_owned();
        time::timeout(TEST_TIMEOUT, registry.wait(id.parse().unwrap())).await.unwrap().unwrap();
        let output = output_tool.execute(json!({"id": id}), &context).await.unwrap();
        assert!(output.truncated);
        assert!(output.output.starts_with("[276 earlier bytes were overwritten"));
        assert!(output.output.contains("\n99\n100\n[exited with code 0]"));
        assert_eq!(output.structured["dropped_bytes"], 276);
    }

    #[tokio::test]
    async fn kill_stops_the_process_tree_and_returns_final_output() {
        let temp = tempdir().unwrap();
        let context = context(temp.path());
        let tools = tools();
        let id = start(&tools, &context, "echo ready; sleep 300 & wait").await;
        tools.output.execute(json!({"id": id, "wait_ms": 5000}), &context).await.unwrap();

        let killed = time::timeout(TEST_TIMEOUT, tools.kill.execute(json!({"id": id}), &context))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(killed.structured["status"], "killed");
        assert!(killed.output.contains("killed"));
        // Idempotent.
        let again = tools.kill.execute(json!({"id": id}), &context).await.unwrap();
        assert_eq!(again.structured["status"], "killed");
    }

    #[tokio::test]
    async fn list_reports_every_process() {
        let temp = tempdir().unwrap();
        let context = context(temp.path());
        let tools = tools();
        let empty = tools.list.execute(Value::Null, &context).await.unwrap();
        assert_eq!(empty.output, "No background processes.");
        assert_eq!(empty.structured["processes"], json!([]));

        let done = start(&tools, &context, "echo hi").await;
        time::timeout(TEST_TIMEOUT, tools.registry.wait(done.parse().unwrap()))
            .await
            .unwrap()
            .unwrap();
        let running = start(&tools, &context, "sleep 300").await;

        let listed = tools.list.execute(json!({}), &context).await.unwrap();
        let lines = listed.output.lines().collect::<Vec<_>>();
        assert_eq!(lines[0], "2 background processes (1 running)");
        assert!(
            lines[1]
                .starts_with(&format!("{done}  exited with code 0  0s  3 unread bytes  echo hi"))
        );
        assert!(lines[2].starts_with(&format!("{running}  running  ")));
        assert!(lines[2].ends_with("sleep 300"));
        assert_eq!(listed.structured["running"], 1);
        let first = &listed.structured["processes"][0];
        assert_eq!(first["id"], done);
        assert_eq!(first["command"], "echo hi");
        assert_eq!(first["status"], "exited");
        assert_eq!(first["unread_bytes"], 3);
        assert!(first["started_at"].as_str().unwrap().contains('T'));
        assert!(tools.list.execute(json!({"x": 1}), &context).await.is_err());
    }

    #[tokio::test]
    async fn runs_in_a_validated_subdirectory() {
        let temp = tempdir().unwrap();
        std::fs::create_dir(temp.path().join("sub")).unwrap();
        let context = context(temp.path());
        let tools = tools();
        let started =
            tools.start.execute(json!({"command": "pwd", "cwd": "sub"}), &context).await.unwrap();
        assert_eq!(started.structured["cwd"], "sub");
        let id = started.structured["id"].as_str().unwrap();
        time::timeout(TEST_TIMEOUT, tools.registry.wait(id.parse().unwrap()))
            .await
            .unwrap()
            .unwrap();
        let output = tools.output.execute(json!({"id": id}), &context).await.unwrap();
        assert!(output.output.contains("/sub\n"));

        let error = tools
            .start
            .execute(json!({"command": "pwd", "cwd": "../.."}), &context)
            .await
            .unwrap_err();
        assert!(matches!(error, ToolError::OutsideWorkspace(_)), "{error}");
        assert_eq!(tools.registry.list().len(), 1);
    }

    #[tokio::test]
    async fn bad_ids_filters_and_arguments_are_actionable_errors() {
        let temp = tempdir().unwrap();
        let context = context(temp.path());
        let tools = tools();
        let unknown = BackgroundProcessId::new().to_string();
        for (result, expected) in [
            (
                tools.output.execute(json!({"id": "nope"}), &context).await,
                "not a background process id",
            ),
            (
                tools.output.execute(json!({"id": unknown}), &context).await,
                "no background process bg_",
            ),
            (
                tools.kill.execute(json!({"id": unknown}), &context).await,
                "no background process bg_",
            ),
            (tools.kill.execute(json!({}), &context).await, "missing field"),
            (
                tools.output.execute(json!({"id": unknown, "filter": "("}), &context).await,
                "invalid filter regex",
            ),
            (
                tools
                    .output
                    .execute(json!({"id": unknown, "filter": "a".repeat(2000)}), &context)
                    .await,
                "filter is longer",
            ),
            (tools.start.execute(json!({"command": " "}), &context).await, "must not be empty"),
            (
                tools.start.execute(json!({"command": "true", "timeout_ms": 5}), &context).await,
                "unknown field",
            ),
        ] {
            let error = result.unwrap_err();
            assert!(matches!(error, ToolError::InvalidArguments { .. }), "{error}");
            assert!(error.to_string().contains(expected), "{error} should mention {expected:?}");
        }
    }

    #[tokio::test]
    async fn too_many_processes_is_denied() {
        let temp = tempdir().unwrap();
        let context = context(temp.path());
        let registry = BackgroundProcessRegistry::with_limits(1024, 1, crate::EnvPolicy::default());
        let start = BashBackground::new(registry, ShellConfig::new().login(false));
        start.execute(json!({"command": "sleep 300"}), &context).await.unwrap();
        let error = start.execute(json!({"command": "sleep 300"}), &context).await.unwrap_err();
        assert!(matches!(error, ToolError::Denied(_)), "{error}");
        assert!(error.to_string().contains("already running"));
    }

    #[tokio::test]
    async fn session_tools_share_state_and_end_with_the_session() {
        let temp = tempdir().unwrap();
        let context = context(temp.path());
        let state =
            SessionToolState { shell: ShellConfig::new().login(false), ..SessionToolState::new() };
        let tools = session_tools(state.clone());
        let names = tools.iter().map(|tool| tool.spec().name).collect::<Vec<_>>();
        assert_eq!(
            names,
            ["bash_background", "bash_output", "bash_kill", "bash_list", "todo_write", "todo_read"]
        );
        for tool in &tools {
            let schema = tool.spec().input_schema;
            assert_eq!(schema["type"], "object");
            assert_eq!(schema["additionalProperties"], false);
        }

        let started = tools[0].execute(json!({"command": "sleep 300"}), &context).await.unwrap();
        let listed = tools[3].execute(json!({}), &context).await.unwrap();
        assert_eq!(listed.structured["running"], 1);
        tools[4]
            .execute(json!({"todos": [{"content": "x", "status": "pending"}]}), &context)
            .await
            .unwrap();
        assert_eq!(state.todos.items().len(), 1);

        let pid = started.structured["pid"].as_u64().unwrap().to_string();
        drop(tools);
        drop(state);
        let mut alive = true;
        for _ in 0..150 {
            alive = std::process::Command::new("kill")
                .args(["-0", &pid])
                .stderr(std::process::Stdio::null())
                .status()
                .is_ok_and(|status| status.success());
            if !alive {
                break;
            }
            time::sleep(Duration::from_millis(20)).await;
        }
        assert!(!alive, "process {pid} outlived its session");
    }
}
