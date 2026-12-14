//! End-to-end checks of the process, planning, web and Git tools through the registry,
//! the way the agent loop drives them.

use std::path::Path;

use harness_core::{ToolCall, ToolResult};
use harness_tools::{
    CommandRisk, ToolContext, ToolRegistry, Workspace, classify_argv, classify_command,
    standard_registry,
};
use serde_json::{Value, json};
use tempfile::tempdir;

const PROCESS_TOOLS: [&str; 16] = [
    "bash",
    "bash_background",
    "bash_kill",
    "bash_list",
    "bash_output",
    "git_blame",
    "git_branch",
    "git_commit",
    "git_diff",
    "git_log",
    "git_show",
    "git_status",
    "run_command",
    "todo_read",
    "todo_write",
    "web_fetch",
];

fn context(root: &Path) -> ToolContext {
    ToolContext::new(Workspace::new(root).unwrap())
}

async fn call(
    registry: &ToolRegistry,
    context: &ToolContext,
    name: &str,
    args: Value,
) -> ToolResult {
    registry.execute(ToolCall::new(name, args), context.clone()).await
}

#[test]
fn standard_registry_exposes_every_tool_with_a_strict_schema() {
    let specs = standard_registry().specs();
    for name in PROCESS_TOOLS {
        let spec = specs
            .iter()
            .find(|spec| spec.name == name)
            .unwrap_or_else(|| panic!("{name} is not registered"));
        assert_eq!(spec.input_schema["type"], "object", "{name}");
        assert_eq!(spec.input_schema["additionalProperties"], false, "{name}");
        assert!(spec.input_schema["properties"].is_object(), "{name}");
        // Descriptions are sent to the model on every request: informative but short.
        let length = spec.description.len();
        assert!((40..=600).contains(&length), "{name} description is {length} bytes");
        // Every declared required property exists.
        for required in spec.input_schema["required"].as_array().into_iter().flatten() {
            let property = required.as_str().unwrap();
            assert!(spec.input_schema["properties"][property].is_object(), "{name}.{property}");
        }
        // Nested object schemas are strict too.
        for (property, schema) in spec.input_schema["properties"].as_object().unwrap() {
            let nested = if schema["type"] == "array" { &schema["items"] } else { schema };
            if nested["type"] == "object" {
                assert_eq!(nested["additionalProperties"], false, "{name}.{property}");
            }
        }
    }
}

#[test]
fn classifier_is_part_of_the_public_api() {
    assert_eq!(classify_command("git status").risk, CommandRisk::ReadOnly);
    assert_eq!(classify_command("cargo test").risk, CommandRisk::Mutating);
    assert_eq!(classify_command("curl https://example.com").risk, CommandRisk::Network);
    assert_eq!(classify_command("rm -rf /").risk, CommandRisk::Destructive);
    assert_eq!(classify_command("while :; do :; done").risk, CommandRisk::Unknown);
    assert_eq!(classify_argv(&["git", "push", "--force"]).risk, CommandRisk::Destructive);
    assert!(CommandRisk::Destructive.severity() > CommandRisk::Unknown.severity());
}

#[tokio::test]
async fn todo_tools_share_state_within_a_registry_but_not_across_registries() {
    let temp = tempdir().unwrap();
    let context = context(temp.path());
    let registry = standard_registry();
    let written = call(
        &registry,
        &context,
        "todo_write",
        json!({"todos": [{"content": "ship it", "status": "in_progress"}]}),
    )
    .await;
    assert!(!written.is_error, "{}", written.output);
    let read = call(&registry, &context, "todo_read", json!({})).await;
    assert_eq!(read.output, "Todos (0/1 completed)\n[~] 1. ship it");
    assert_eq!(read.structured["counts"]["in_progress"], 1);

    let other = call(&standard_registry(), &context, "todo_read", json!({})).await;
    assert_eq!(other.output, "No todos.");

    let rejected = call(
        &registry,
        &context,
        "todo_write",
        json!({"todos": [
            {"content": "a", "status": "in_progress"},
            {"content": "b", "status": "in_progress"}
        ]}),
    )
    .await;
    assert!(rejected.is_error);
    assert!(rejected.output.contains("only one todo may be in_progress"), "{}", rejected.output);
}

#[tokio::test]
async fn web_fetch_refuses_private_destinations_by_default() {
    let temp = tempdir().unwrap();
    let context = context(temp.path());
    let registry = standard_registry();
    for url in
        ["http://127.0.0.1:9/", "http://169.254.169.254/latest/meta-data/", "file:///etc/passwd"]
    {
        let result = call(&registry, &context, "web_fetch", json!({"url": url})).await;
        assert!(result.is_error, "{url} should be refused");
        assert!(result.output.contains("operation denied"), "{url}: {}", result.output);
    }
}

#[cfg(unix)]
mod unix {
    use std::{
        process::Command,
        time::{Duration, Instant},
    };

    use harness_tools::{SessionToolState, session_tools};

    use super::*;

    fn process_alive(pid: &str) -> bool {
        Command::new("kill")
            .args(["-0", pid])
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    }

    async fn wait_until_dead(pid: &str) -> bool {
        for _ in 0..150 {
            if !process_alive(pid) {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        false
    }

    /// A registry whose shell does not read the developer's profile.
    fn hermetic_registry() -> (ToolRegistry, SessionToolState) {
        let state = SessionToolState {
            shell: harness_tools::ShellConfig::new().login(false),
            ..SessionToolState::new()
        };
        let mut registry = ToolRegistry::new();
        registry.register(harness_tools::Bash::new(state.shell.clone())).unwrap();
        for tool in session_tools(state.clone()) {
            registry.register_shared(tool).unwrap();
        }
        (registry, state)
    }

    #[tokio::test]
    async fn bash_reports_results_through_the_registry() {
        let temp = tempdir().unwrap();
        let context = context(temp.path());
        let (registry, _state) = hermetic_registry();
        let result =
            call(&registry, &context, "bash", json!({"command": "echo out; echo err >&2; exit 2"}))
                .await;
        // A failing command is a successful tool call that reports the failure.
        assert!(!result.is_error);
        assert_eq!(result.output, "out\nerr\n[exit code 2]");
        assert_eq!(result.structured["exit_code"], 2);
        assert!(result.duration > Duration::ZERO);

        let invalid = call(&registry, &context, "bash", json!({"cmd": "ls"})).await;
        assert!(invalid.is_error);
        assert!(invalid.output.contains("invalid arguments for bash"), "{}", invalid.output);
    }

    #[tokio::test]
    async fn bash_times_out_inside_the_registry_deadline_and_keeps_partial_output() {
        let temp = tempdir().unwrap();
        let mut context = context(temp.path());
        context.timeout = Duration::from_secs(2);
        let (registry, _state) = hermetic_registry();
        let started = Instant::now();
        let result = call(
            &registry,
            &context,
            "bash",
            json!({"command": "echo started; sleep 300 & echo $!; wait"}),
        )
        .await;
        assert!(started.elapsed() < Duration::from_secs(2), "registry deadline was hit first");
        assert!(!result.is_error, "{}", result.output);
        assert_eq!(result.structured["timed_out"], true);
        let mut lines = result.output.lines();
        assert_eq!(lines.next(), Some("started"));
        let pid = lines.next().unwrap().to_owned();
        assert!(wait_until_dead(&pid).await, "background child {pid} survived the timeout");
    }

    #[tokio::test]
    async fn cancelling_a_call_kills_everything_it_started() {
        let temp = tempdir().unwrap();
        let context = context(temp.path());
        let (registry, _state) = hermetic_registry();
        let marker = temp.path().join("pid");
        let cancel = context.cancellation.clone();
        let watched = marker.clone();
        tokio::spawn(async move {
            while !watched.exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
            cancel.cancel();
        });
        let result = call(
            &registry,
            &context,
            "bash",
            json!({"command": "sleep 300 & echo $! > pid; wait"}),
        )
        .await;
        assert!(result.is_error);
        assert!(result.output.contains("cancelled"), "{}", result.output);
        let pid = std::fs::read_to_string(marker).unwrap().trim().to_owned();
        assert!(wait_until_dead(&pid).await, "process {pid} survived cancellation");
    }

    #[tokio::test]
    async fn background_process_lifecycle_spans_separate_tool_calls() {
        let temp = tempdir().unwrap();
        let context = context(temp.path());
        let (registry, state) = hermetic_registry();

        let started = call(
            &registry,
            &context,
            "bash_background",
            json!({"command": "echo ready; while [ ! -e stop ]; do sleep 0.05; done; echo stopping"}),
        )
        .await;
        assert!(!started.is_error, "{}", started.output);
        let id = started.structured["id"].as_str().unwrap().to_owned();

        let first =
            call(&registry, &context, "bash_output", json!({"id": id, "wait_ms": 5000})).await;
        assert_eq!(first.output, "ready\n[running]");

        let listed = call(&registry, &context, "bash_list", json!({})).await;
        assert_eq!(listed.structured["running"], 1);
        assert_eq!(listed.structured["processes"][0]["id"], id);
        // The integrator sees the same processes through the shared state.
        assert_eq!(state.background.list().len(), 1);

        std::fs::write(temp.path().join("stop"), "").unwrap();
        let mut output = String::new();
        for _ in 0..50 {
            let next =
                call(&registry, &context, "bash_output", json!({"id": id, "wait_ms": 2000})).await;
            output.push_str(&next.output);
            if next.structured["status"] == "exited" {
                assert_eq!(next.structured["exit_code"], 0);
                break;
            }
        }
        assert!(output.contains("stopping"), "{output}");

        let killed = call(&registry, &context, "bash_kill", json!({"id": id})).await;
        assert!(!killed.is_error);
        assert_eq!(killed.structured["status"], "exited");
        let unknown = call(&registry, &context, "bash_output", json!({"id": "bg_nope"})).await;
        assert!(unknown.is_error);
    }

    #[tokio::test]
    async fn background_processes_end_with_the_session() {
        let temp = tempdir().unwrap();
        let context = context(temp.path());
        let (registry, state) = hermetic_registry();
        let started = call(
            &registry,
            &context,
            "bash_background",
            json!({"command": "sleep 300 & echo $!; wait"}),
        )
        .await;
        let id = started.structured["id"].as_str().unwrap().to_owned();
        let leader = started.structured["pid"].as_u64().unwrap().to_string();
        let child = call(&registry, &context, "bash_output", json!({"id": id, "wait_ms": 5000}))
            .await
            .output
            .lines()
            .next()
            .unwrap()
            .to_owned();
        assert!(process_alive(&leader) && process_alive(&child));

        drop(registry);
        drop(state);
        assert!(wait_until_dead(&leader).await, "leader {leader} outlived the session");
        assert!(wait_until_dead(&child).await, "child {child} outlived the session");
    }

    fn git(repository: &Path, args: &[&str]) -> String {
        let output = Command::new("git").args(args).current_dir(repository).output().unwrap();
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_owned()
    }

    #[tokio::test]
    async fn git_tools_commit_and_inspect_history() {
        let temp = tempdir().unwrap();
        git(temp.path(), &["init", "--quiet", "--initial-branch=main"]);
        git(temp.path(), &["config", "user.name", "Harness Tests"]);
        git(temp.path(), &["config", "user.email", "harness@example.invalid"]);
        git(temp.path(), &["config", "commit.gpgsign", "false"]);
        std::fs::write(temp.path().join("a.txt"), "alpha\n").unwrap();
        std::fs::write(temp.path().join("b.txt"), "beta\n").unwrap();
        let context = context(temp.path());
        let registry = standard_registry();

        let committed = call(
            &registry,
            &context,
            "git_commit",
            json!({"message": "Add a", "paths": ["a.txt"]}),
        )
        .await;
        assert!(!committed.is_error, "{}", committed.output);
        let hash = committed.structured["commit"].as_str().unwrap().to_owned();

        let status = call(&registry, &context, "git_status", json!({})).await;
        assert!(status.output.contains("?? b.txt"), "{}", status.output);
        assert!(!status.output.contains("a.txt"));

        let log = call(&registry, &context, "git_log", json!({})).await;
        assert_eq!(log.structured["commits"][0]["hash"], hash);
        assert_eq!(log.structured["commits"][0]["subject"], "Add a");

        let show = call(&registry, &context, "git_show", json!({"rev": "HEAD"})).await;
        assert!(show.output.contains("+alpha"), "{}", show.output);

        let blame = call(&registry, &context, "git_blame", json!({"path": "a.txt"})).await;
        assert_eq!(blame.structured["lines"][0]["commit"], hash);
        assert_eq!(blame.structured["lines"][0]["content"], "alpha");

        let branch = call(&registry, &context, "git_branch", json!({})).await;
        assert_eq!(branch.structured["current"], "main");

        let injected =
            call(&registry, &context, "git_log", json!({"rev": "--output=/tmp/harness-injected"}))
                .await;
        assert!(injected.is_error);
        assert!(injected.output.contains("must not start with '-'"), "{}", injected.output);
    }
}
