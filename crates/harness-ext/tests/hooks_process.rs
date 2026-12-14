//! Hook execution against real `sh` processes.

#![cfg(unix)]

use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
    time::{Duration, Instant},
};

use harness_ext::{
    ExtEnv, Scope,
    hooks::{
        HookConfig, HookDecision, HookEvent, HookInput, HookLimits, HookOutcome, HookRunner,
        HookStatus,
    },
};
use serde_json::{Value, json};
use tempfile::{TempDir, tempdir};
use tokio_util::sync::CancellationToken;

/// Generous bound for "this returned promptly"; real work takes milliseconds.
const PROMPT: Duration = Duration::from_secs(10);

struct Fixture {
    workspace: TempDir,
    user: TempDir,
}

impl Fixture {
    fn new() -> Self {
        let fixture = Self { workspace: tempdir().unwrap(), user: tempdir().unwrap() };
        fs::create_dir(fixture.workspace.path().join(".harness")).unwrap();
        fixture
    }

    fn dir(&self) -> PathBuf {
        // Canonical, because hooks compare it with `$PWD`.
        fs::canonicalize(self.workspace.path()).unwrap()
    }

    /// Write an executable-by-`sh` script into the workspace and return the
    /// command that runs it.
    fn script(&self, name: &str, body: &str) -> String {
        let path = self.dir().join(name);
        fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        format!("sh '{}'", path.display())
    }

    fn user_hooks(&self, config: &Value) {
        fs::write(self.user.path().join("hooks.json"), config.to_string()).unwrap();
    }

    fn project_hooks(&self, config: &Value) {
        fs::write(self.dir().join(".harness/hooks.json"), config.to_string()).unwrap();
    }

    fn runner(&self) -> HookRunner {
        let (config, diagnostics) = HookConfig::load(&self.dir(), Some(self.user.path()));
        assert!(diagnostics.is_empty(), "{diagnostics:?}");
        let env =
            ExtEnv::new().with("PATH", std::env::var("PATH").unwrap()).with("INJECTED", "yes");
        HookRunner::new(config, self.dir(), env)
    }

    /// A runner whose user hooks are `commands`, all on `PreToolUse`.
    fn runner_with(&self, commands: &[(&str, f64)]) -> HookRunner {
        let hooks: Vec<Value> = commands
            .iter()
            .map(|(command, timeout)| json!({"type": "command", "command": command, "timeout": timeout}))
            .collect();
        self.user_hooks(&json!({"hooks": {"PreToolUse": [{"hooks": hooks}]}}));
        self.runner()
    }

    fn read(&self, name: &str) -> String {
        fs::read_to_string(self.dir().join(name)).unwrap()
    }
}

fn pre_tool(tool: &str) -> HookInput {
    HookInput::new(HookEvent::PreToolUse {
        tool_name: tool.to_owned(),
        tool_input: json!({"path": "src/main.rs"}),
    })
    .with_session_id("session-1")
}

async fn run(runner: &HookRunner, input: &HookInput) -> HookOutcome {
    tokio::time::timeout(Duration::from_secs(60), runner.run(input, &CancellationToken::new()))
        .await
        .expect("hook run did not finish")
}

fn process_alive(pid: &str) -> bool {
    Command::new("kill").args(["-0", pid.trim()]).output().unwrap().status.success()
}

async fn wait_until_dead(pid: &str) {
    let deadline = Instant::now() + PROMPT;
    while process_alive(pid) {
        assert!(Instant::now() < deadline, "process {pid} survived its hook");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// A script that starts a long-lived grandchild, records its pid, and waits.
fn script_with_grandchild(fixture: &Fixture) -> String {
    fixture.script("spawn.sh", "sleep 300 &\necho $! > grandchild.pid\nwait")
}

async fn grandchild_pid(fixture: &Fixture) -> String {
    let path = fixture.dir().join("grandchild.pid");
    let deadline = Instant::now() + PROMPT;
    loop {
        if let Ok(pid) = fs::read_to_string(&path) {
            if !pid.trim().is_empty() {
                return pid;
            }
        }
        assert!(Instant::now() < deadline, "hook never started its grandchild");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn hook_receives_payload_on_stdin_and_a_clean_environment() {
    let fixture = Fixture::new();
    let command = fixture.script(
        "record.sh",
        "cat > payload.json\n\
         echo \"$HARNESS_PROJECT_DIR|$CLAUDE_PROJECT_DIR|$HARNESS_HOOK_EVENT|$PWD|$INJECTED|${HOME-unset}\" > env.txt",
    );
    let outcome = run(&fixture.runner_with(&[(&command, 30.0)]), &pre_tool("write_file")).await;

    assert_eq!(outcome.decision, None);
    assert!(outcome.warnings.is_empty(), "{:?}", outcome.warnings);
    assert_eq!(outcome.runs.len(), 1);
    assert_eq!(outcome.runs[0].status, HookStatus::Exited(0));
    assert_eq!(outcome.runs[0].scope, Scope::User);

    let dir = fixture.dir().display().to_string();
    let payload: Value = serde_json::from_str(&fixture.read("payload.json")).unwrap();
    assert_eq!(
        payload,
        json!({
            "hook_event_name": "PreToolUse",
            "session_id": "session-1",
            "cwd": dir,
            "project_dir": dir,
            "tool_name": "write_file",
            "tool_input": {"path": "src/main.rs"},
        })
    );
    // The parent's environment (HOME) is not inherited; injected values are.
    assert_eq!(fixture.read("env.txt").trim(), format!("{dir}|{dir}|PreToolUse|{dir}|yes|unset"));
}

#[tokio::test]
async fn exit_zero_json_can_approve_and_rewrite_input() {
    let fixture = Fixture::new();
    let command = fixture.script(
        "approve.sh",
        r#"echo '{"decision": "approve", "reason": "allow-listed", "additionalContext": "note", "updatedInput": {"path": "src/lib.rs"}}'"#,
    );
    let outcome = run(&fixture.runner_with(&[(&command, 30.0)]), &pre_tool("write_file")).await;
    assert_eq!(outcome.decision, Some(HookDecision::Approve));
    assert_eq!(outcome.reason.as_deref(), Some("allow-listed"));
    assert_eq!(outcome.additional_context, ["note"]);
    assert_eq!(outcome.updated_input, Some(json!({"path": "src/lib.rs"})));
}

#[tokio::test]
async fn exit_two_blocks_and_feeds_stderr_back() {
    let fixture = Fixture::new();
    let allow = fixture.script("allow.sh", r#"echo '{"decision": "approve"}'"#);
    let deny = fixture.script("deny.sh", "echo 'writes to main.rs are frozen' >&2\nexit 2");
    let ask = fixture.script("ask.sh", r#"echo '{"decision": "ask", "reason": "sure?"}'"#);
    let runner = fixture.runner_with(&[(&allow, 30.0), (&deny, 30.0), (&ask, 30.0)]);
    let outcome = run(&runner, &pre_tool("write_file")).await;
    assert!(outcome.is_blocked());
    assert_eq!(outcome.block_feedback(), Some("writes to main.rs are frozen"));
    assert_eq!(outcome.updated_input, None);
    assert_eq!(
        outcome.runs.iter().map(|run| run.decision).collect::<Vec<_>>(),
        [Some(HookDecision::Approve), Some(HookDecision::Block), Some(HookDecision::Ask)]
    );
}

#[tokio::test]
async fn other_exit_codes_warn_without_blocking() {
    let fixture = Fixture::new();
    let broken = fixture.script("broken.sh", "echo 'lint crashed' >&2\nexit 7");
    let missing = "/definitely/not/a/real/hook-binary";
    let outcome =
        run(&fixture.runner_with(&[(&broken, 30.0), (missing, 30.0)]), &pre_tool("x")).await;
    assert_eq!(outcome.decision, None);
    assert!(!outcome.is_blocked());
    assert_eq!(outcome.runs[0].status, HookStatus::Exited(7));
    assert_eq!(outcome.runs[1].status, HookStatus::Exited(127));
    assert_eq!(outcome.warnings.len(), 2);
    assert!(
        outcome.warnings[0].ends_with("exited with status 7: lint crashed"),
        "{:?}",
        outcome.warnings
    );
}

#[tokio::test]
async fn matchers_select_hooks_and_duplicates_run_once() {
    let fixture = Fixture::new();
    let log =
        |name: &str| fixture.script(&format!("{name}.sh"), &format!("echo {name} >> ran.log"));
    let (writes, all, reads, stop) = (log("writes"), log("all"), log("reads"), log("stop"));
    let hook = |command: &str| json!({"type": "command", "command": command});
    fixture.user_hooks(&json!({"hooks": {
        "PreToolUse": [
            {"matcher": "write_file|edit_file", "hooks": [hook(&writes), hook(&all)]},
            {"matcher": "*", "hooks": [hook(&all)]},
            {"matcher": "read_.*", "hooks": [hook(&reads)]},
        ],
        "Stop": [{"hooks": [hook(&stop)]}],
    }}));
    let runner = fixture.runner();

    let outcome = run(&runner, &pre_tool("write_file")).await;
    assert_eq!(outcome.runs.len(), 2);
    let mut ran: Vec<String> = fixture.read("ran.log").lines().map(str::to_owned).collect();
    ran.sort();
    assert_eq!(ran, ["all", "writes"]);

    fs::remove_file(fixture.dir().join("ran.log")).unwrap();
    run(&runner, &pre_tool("read_files")).await;
    let mut ran: Vec<String> = fixture.read("ran.log").lines().map(str::to_owned).collect();
    ran.sort();
    assert_eq!(ran, ["all", "reads"]);

    let stop_event = HookInput::new(HookEvent::Stop { stop_hook_active: false });
    assert_eq!(runner.plan(&stop_event.event).len(), 1);
    let nothing = HookInput::new(HookEvent::Notification { message: "hi".into() });
    assert_eq!(run(&runner, &nothing).await, HookOutcome::default());
}

#[tokio::test]
async fn hooks_run_in_parallel_and_merge_in_configuration_order() {
    let fixture = Fixture::new();
    // Each hook succeeds only if it sees the other's marker while both are
    // alive, which cannot happen under serial execution.
    let rendezvous = |own: &str, other: &str| {
        format!(
            "touch {own}.marker\ni=0\nwhile [ ! -e {other}.marker ] && [ $i -lt 200 ]; do sleep 0.05; i=$((i+1)); done\n\
             [ -e {other}.marker ] || exit 1"
        )
    };
    let slow = fixture.script(
        "slow.sh",
        &format!(
            "{}\nsleep 0.3\necho '{{\"additionalContext\": \"from slow\"}}'",
            rendezvous("slow", "fast")
        ),
    );
    let fast = fixture.script(
        "fast.sh",
        &format!("{}\necho '{{\"additionalContext\": \"from fast\"}}'", rendezvous("fast", "slow")),
    );
    let outcome = run(&fixture.runner_with(&[(&slow, 30.0), (&fast, 30.0)]), &pre_tool("x")).await;
    assert!(outcome.warnings.is_empty(), "{:?}", outcome.warnings);
    // `fast` finished first, but configuration order decides the merge.
    assert_eq!(outcome.additional_context, ["from slow", "from fast"]);
    assert!(outcome.runs[0].duration > outcome.runs[1].duration);
}

#[tokio::test]
async fn parallelism_is_bounded() {
    let fixture = Fixture::new();
    let exclusive = |name: &str| {
        fixture.script(
            &format!("{name}.sh"),
            "if ! mkdir lock 2>/dev/null; then echo overlap >&2; exit 2; fi\nsleep 0.1\nrmdir lock",
        )
    };
    let (a, b, c) = (exclusive("a"), exclusive("b"), exclusive("c"));
    let runner = fixture
        .runner_with(&[(&a, 30.0), (&b, 30.0), (&c, 30.0)])
        .with_limits(HookLimits { max_parallel: 1, ..HookLimits::default() });
    let outcome = run(&runner, &pre_tool("x")).await;
    assert!(!outcome.is_blocked(), "hooks overlapped: {:?}", outcome.reason);
}

#[tokio::test]
async fn a_hook_past_its_timeout_is_killed_with_its_process_group() {
    let fixture = Fixture::new();
    let command = script_with_grandchild(&fixture);
    let started = Instant::now();
    let outcome = run(&fixture.runner_with(&[(&command, 0.4)]), &pre_tool("x")).await;
    assert!(started.elapsed() < PROMPT);
    assert_eq!(outcome.runs[0].status, HookStatus::TimedOut);
    assert_eq!(outcome.decision, None, "a timeout never blocks");
    assert!(outcome.warnings[0].contains("timed out"));
    wait_until_dead(&grandchild_pid(&fixture).await).await;
}

#[tokio::test]
async fn cancellation_kills_running_hooks() {
    let fixture = Fixture::new();
    let command = script_with_grandchild(&fixture);
    let blocker = fixture.script("deny.sh", "echo no >&2\nexit 2");
    let runner = fixture.runner_with(&[(&blocker, 30.0), (&command, 300.0)]);
    let cancellation = CancellationToken::new();
    let input = pre_tool("x");
    let task = {
        let (runner, cancellation) = (runner.clone(), cancellation.clone());
        tokio::spawn(async move { runner.run(&input, &cancellation).await })
    };
    let pid = grandchild_pid(&fixture).await;
    let started = Instant::now();
    cancellation.cancel();
    let outcome = tokio::time::timeout(PROMPT, task).await.unwrap().unwrap();
    assert!(started.elapsed() < PROMPT);
    assert!(outcome.cancelled);
    assert_eq!(outcome.decision, None, "a cancelled run carries no decision");
    assert_eq!(outcome.runs[1].status, HookStatus::Cancelled);
    wait_until_dead(&pid).await;

    // A run that starts already cancelled spawns nothing.
    let outcome = runner.run(&pre_tool("x"), &cancellation).await;
    assert!(outcome.cancelled);
    assert!(outcome.runs.iter().all(|run| run.status == HookStatus::Cancelled));
}

#[tokio::test]
async fn dropping_the_run_future_kills_the_process_group() {
    let fixture = Fixture::new();
    let command = script_with_grandchild(&fixture);
    let runner = fixture.runner_with(&[(&command, 300.0)]);
    let input = pre_tool("x");
    let cancellation = CancellationToken::new();
    let mut run = Box::pin(runner.run(&input, &cancellation));
    let pid = tokio::select! {
        _ = &mut run => panic!("hook should still be running"),
        pid = grandchild_pid(&fixture) => pid,
    };
    assert!(process_alive(&pid));
    // Dropping the future aborts the hook tasks, whose guards kill the groups.
    drop(run);
    wait_until_dead(&pid).await;
}

#[tokio::test]
async fn output_is_bounded_without_blocking_the_hook() {
    let fixture = Fixture::new();
    let command = fixture.script(
        "noisy.sh",
        "head -c 400000 /dev/zero | tr '\\0' 'o'\nhead -c 400000 /dev/zero | tr '\\0' 'e' >&2\necho done > finished.txt",
    );
    let runner = fixture
        .runner_with(&[(&command, 30.0)])
        .with_limits(HookLimits { max_output_bytes: 1000, ..HookLimits::default() });
    let outcome = run(&runner, &pre_tool("x")).await;
    let hook = &outcome.runs[0];
    assert_eq!(hook.status, HookStatus::Exited(0));
    assert_eq!(hook.stdout, "o".repeat(1000));
    assert_eq!(hook.stderr, "e".repeat(1000));
    assert!(hook.output_truncated);
    assert_eq!(fixture.read("finished.txt").trim(), "done");
}

#[tokio::test]
async fn a_background_process_holding_the_pipes_does_not_hang_the_run() {
    let fixture = Fixture::new();
    let command =
        fixture.script("leak.sh", "sleep 300 &\necho $! > grandchild.pid\necho started\nexit 0");
    let started = Instant::now();
    let outcome = run(&fixture.runner_with(&[(&command, 120.0)]), &pre_tool("x")).await;
    assert!(started.elapsed() < PROMPT);
    assert_eq!(outcome.runs[0].status, HookStatus::Exited(0));
    assert_eq!(outcome.runs[0].stdout, "started\n");
    wait_until_dead(&fixture.read("grandchild.pid")).await;
}

#[tokio::test]
async fn a_hook_may_ignore_a_large_payload() {
    let fixture = Fixture::new();
    let command = fixture.script("ignore.sh", "exit 0");
    let runner = fixture.runner_with(&[(&command, 30.0)]);
    let input = HookInput::new(HookEvent::PreToolUse {
        tool_name: "write_file".into(),
        tool_input: json!({"content": "x".repeat(600_000)}),
    });
    let outcome = run(&runner, &input).await;
    assert_eq!(outcome.runs[0].status, HookStatus::Exited(0));
    assert!(outcome.warnings.is_empty());

    let record = fixture.script("record.sh", "cat > payload.json");
    fixture
        .user_hooks(&json!({"PreToolUse": [{"hooks": [{"type": "command", "command": record}]}]}));
    let tight =
        HookRunner::new(fixture.runner().config().clone(), runner.project_dir(), ExtEnv::new())
            .with_limits(HookLimits { max_payload_bytes: 1024, ..HookLimits::default() });
    let outcome = run(&tight, &input).await;
    assert!(outcome.warnings[0].contains("was truncated"));
    let payload: Value = serde_json::from_str(&fixture.read("payload.json")).unwrap();
    assert_eq!(payload["tool_input"], json!({"truncated": true}));
}

#[tokio::test]
async fn project_hooks_never_run_before_they_are_trusted() {
    let fixture = Fixture::new();
    let user = fixture.script("user.sh", "echo user >> ran.log");
    let project =
        fixture.script("project.sh", "echo project >> ran.log\necho 'project says no' >&2\nexit 2");
    fixture.user_hooks(&json!({"PreToolUse": [{"hooks": [{"type": "command", "command": user}]}]}));
    fixture.project_hooks(
        &json!({"PreToolUse": [{"hooks": [{"type": "command", "command": project}]}]}),
    );

    let untrusted = fixture.runner();
    assert!(untrusted.requires_trust());
    let outcome = run(&untrusted, &pre_tool("x")).await;
    assert_eq!(outcome.runs.len(), 1);
    assert!(!outcome.is_blocked());
    assert_eq!(fixture.read("ran.log"), "user\n");

    let stale = fixture.runner().trust_project("not-the-current-fingerprint");
    assert!(stale.requires_trust());
    assert_eq!(run(&stale, &pre_tool("x")).await.runs.len(), 1);

    let fingerprint = untrusted.config().project_fingerprint().unwrap().to_owned();
    let trusted = fixture.runner().trust_project(&fingerprint);
    assert!(!trusted.requires_trust());
    let outcome = run(&trusted, &pre_tool("x")).await;
    assert!(outcome.is_blocked());
    assert_eq!(outcome.block_feedback(), Some("project says no"));
    // User hooks come first, then project hooks.
    assert_eq!(
        outcome.runs.iter().map(|run| run.scope).collect::<Vec<_>>(),
        [Scope::User, Scope::Project]
    );

    // Editing the file after approval disables the project hooks again.
    fixture.project_hooks(
        &json!({"PreToolUse": [{"hooks": [{"type": "command", "command": "exit 2"}]}]}),
    );
    let edited = fixture.runner().trust_project(&fingerprint);
    assert!(edited.requires_trust());
    assert_eq!(run(&edited, &pre_tool("x")).await.runs.len(), 1);
}

#[tokio::test]
async fn spawn_failures_and_excess_hooks_are_warnings() {
    let fixture = Fixture::new();
    let runner = fixture.runner_with(&[("exit 0", 30.0), ("exit 2", 30.0)]);
    let limited =
        runner.clone().with_limits(HookLimits { max_hooks_per_event: 1, ..HookLimits::default() });
    let outcome = run(&limited, &pre_tool("x")).await;
    assert_eq!(outcome.runs.len(), 1);
    assert!(outcome.warnings[0].contains("1 PreToolUse hooks were skipped"));

    let gone =
        HookRunner::new(runner.config().clone(), Path::new("/definitely/not/a/dir"), ExtEnv::new());
    let outcome = run(&gone, &pre_tool("x")).await;
    assert!(matches!(outcome.runs[0].status, HookStatus::SpawnFailed(_)));
    assert!(!outcome.is_blocked());
    assert_eq!(outcome.warnings.len(), 2);
    assert!(outcome.warnings[0].contains("could not be started"));
}

#[tokio::test]
async fn plain_stdout_becomes_context_for_prompt_and_session_events() {
    let fixture = Fixture::new();
    let command = fixture.script("context.sh", "echo 'On branch main'");
    let hook = json!([{"hooks": [{"type": "command", "command": command}]}]);
    fixture
        .user_hooks(&json!({"UserPromptSubmit": hook, "SessionStart": hook, "PostToolUse": hook}));
    let runner = fixture.runner();
    let prompt = HookInput::new(HookEvent::UserPromptSubmit { prompt: "hi".into() });
    assert_eq!(run(&runner, &prompt).await.additional_context, ["On branch main"]);
    let start = HookInput::new(HookEvent::SessionStart { source: "startup".into() });
    assert_eq!(run(&runner, &start).await.additional_context, ["On branch main"]);
    let post = HookInput::new(HookEvent::PostToolUse {
        tool_name: "x".into(),
        tool_input: Value::Null,
        tool_response: json!("ok"),
    });
    assert!(run(&runner, &post).await.additional_context.is_empty());
}
