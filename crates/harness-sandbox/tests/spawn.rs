//! Process handling of `Sandbox::spawn`, exercised without a sandbox so it runs on any Unix.
#![cfg(unix)]

use std::path::Path;
use std::time::{Duration, Instant};

use harness_sandbox::{
    NoSandbox, Sandbox, SandboxCommand, SandboxError, SandboxOutput, SandboxPolicy, SpawnOptions,
    Termination,
};
use tokio_util::sync::CancellationToken;

const TEST_TIMEOUT: Duration = Duration::from_secs(20);

fn sandbox() -> Sandbox {
    Sandbox::new(Box::new(NoSandbox))
}

fn shell(script: &str, cwd: &Path) -> SandboxCommand {
    SandboxCommand::shell(script, cwd)
}

async fn run(script: &str, options: SpawnOptions) -> SandboxOutput {
    let dir = tempfile::tempdir().unwrap();
    let (sandbox, command) = (sandbox(), shell(script, dir.path()));
    let policy = SandboxPolicy::danger_full_access();
    let future = sandbox.run(&command, &policy, options, CancellationToken::new());
    tokio::time::timeout(TEST_TIMEOUT, future).await.expect("run timed out").unwrap()
}

fn is_alive(pid: &str) -> bool {
    std::process::Command::new("/bin/kill")
        .args(["-0", pid])
        .stderr(std::process::Stdio::null())
        .status()
        .unwrap()
        .success()
}

async fn wait_until_dead(pid: &str) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while is_alive(pid) {
        assert!(Instant::now() < deadline, "process {pid} survived");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn captures_both_streams_and_the_exit_code() {
    let output = run("echo out; echo err >&2; exit 3", SpawnOptions::default()).await;
    assert_eq!(output.stdout.to_string_lossy(), "out\n");
    assert_eq!(output.stderr.to_string_lossy(), "err\n");
    assert_eq!(output.exit.code, Some(3));
    assert_eq!(output.exit.signal, None);
    assert_eq!(output.termination, Termination::Exited);
    assert!(!output.success());
    assert_eq!(output.backend, "none");
    assert_eq!(output.denial, None);
}

#[tokio::test]
async fn success_is_reported() {
    let output = run("true", SpawnOptions::default()).await;
    assert!(output.success());
    assert!(output.exit.success());
}

#[tokio::test]
async fn stdin_is_delivered_then_closed() {
    let options = SpawnOptions { stdin: Some(b"hello\nworld\n".to_vec()), ..Default::default() };
    let output = run("cat; echo eof", options).await;
    assert_eq!(output.stdout.to_string_lossy(), "hello\nworld\neof\n");
}

#[tokio::test]
async fn stdin_defaults_to_dev_null() {
    let output = run("cat; echo eof", SpawnOptions::default()).await;
    assert_eq!(output.stdout.to_string_lossy(), "eof\n");
}

#[tokio::test]
async fn unread_stdin_does_not_fail_the_run() {
    let options = SpawnOptions { stdin: Some(vec![b'x'; 4 * 1024 * 1024]), ..Default::default() };
    assert!(run("exit 0", options).await.success());
}

#[tokio::test]
async fn output_is_bounded_but_fully_drained() {
    let options = SpawnOptions { max_output_bytes: 1000, ..Default::default() };
    let script = "i=0; while [ $i -lt 20000 ]; do echo \"line $i\"; i=$((i+1)); done; echo last";
    let output = run(script, options).await;
    assert!(output.success());
    assert!(output.stdout.truncated());
    assert_eq!(output.stdout.bytes().len(), 1000);
    assert!(output.stdout.total_bytes() > 200_000);
    assert!(output.stdout.head().starts_with(b"line 0\nline 1\n"));
    assert!(output.stdout.tail().ends_with(b"line 19999\nlast\n"));
    assert!(output.stdout.to_string_lossy().contains("bytes omitted"));
}

#[tokio::test]
async fn a_fatal_signal_is_reported() {
    let output = run("kill -TERM $$", SpawnOptions::default()).await;
    assert_eq!(output.exit.signal, Some(15));
    assert_eq!(output.exit.code, None);
    assert_eq!(output.termination, Termination::Exited);
    assert!(!output.success());
}

#[tokio::test]
async fn timeout_kills_the_whole_process_group() {
    let started = Instant::now();
    let options = SpawnOptions::with_timeout(Duration::from_millis(300));
    let output = run("sleep 30 & echo $!; sleep 30", options).await;
    assert_eq!(output.termination, Termination::TimedOut);
    assert_eq!(output.exit.signal, Some(9));
    assert!(!output.success());
    assert!(started.elapsed() < Duration::from_secs(10));
    let grandchild = output.stdout.to_string_lossy();
    wait_until_dead(grandchild.trim()).await;
}

#[tokio::test]
async fn cancellation_kills_the_whole_process_group() {
    let dir = tempfile::tempdir().unwrap();
    let cancellation = CancellationToken::new();
    let child = sandbox()
        .spawn(
            &shell("sleep 30 & echo $!; sleep 30", dir.path()),
            &SandboxPolicy::danger_full_access(),
            SpawnOptions::default(),
            cancellation.clone(),
        )
        .unwrap();
    assert!(child.id().is_some());
    let canceller = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(300)).await;
        cancellation.cancel();
    });
    let output = tokio::time::timeout(TEST_TIMEOUT, child.wait()).await.unwrap().unwrap();
    canceller.await.unwrap();
    assert_eq!(output.termination, Termination::Cancelled);
    assert_eq!(output.denial, None);
    wait_until_dead(output.stdout.to_string_lossy().trim()).await;
}

#[tokio::test]
async fn an_already_cancelled_token_stops_the_command_immediately() {
    let dir = tempfile::tempdir().unwrap();
    let cancellation = CancellationToken::new();
    cancellation.cancel();
    let started = Instant::now();
    let output = sandbox()
        .run(
            &shell("sleep 30", dir.path()),
            &SandboxPolicy::danger_full_access(),
            SpawnOptions::default(),
            cancellation,
        )
        .await
        .unwrap();
    assert_eq!(output.termination, Termination::Cancelled);
    assert!(started.elapsed() < Duration::from_secs(10));
}

#[tokio::test]
async fn background_processes_do_not_outlive_or_stall_the_run() {
    let started = Instant::now();
    let output = run("sleep 30 & echo $!", SpawnOptions::default()).await;
    assert!(output.success());
    assert!(started.elapsed() < Duration::from_secs(10), "waited for the background process");
    wait_until_dead(output.stdout.to_string_lossy().trim()).await;
}

#[tokio::test]
async fn a_process_that_escapes_the_group_cannot_stall_the_run() {
    if !Path::new("/usr/bin/perl").exists() {
        eprintln!("skipping: /usr/bin/perl not available");
        return;
    }
    let options = SpawnOptions { drain_grace: Duration::from_millis(300), ..Default::default() };
    let script = r#"/usr/bin/perl -MPOSIX -e '$|=1; setsid(); print "$$\n"; sleep 30' & sleep 0.5; echo done"#;
    let started = Instant::now();
    let output = run(script, options).await;
    assert!(output.success());
    assert!(started.elapsed() < Duration::from_secs(10));
    let text = output.stdout.to_string_lossy();
    let mut lines = text.lines();
    let escaped = lines.next().unwrap().to_owned();
    assert_eq!(lines.next(), Some("done"));
    // Clean up the escapee ourselves; it is outside the group by construction.
    let _ = std::process::Command::new("/bin/kill").args(["-KILL", &escaped]).status();
}

#[tokio::test]
async fn dropping_the_handle_kills_the_process_group() {
    let dir = tempfile::tempdir().unwrap();
    let marker = dir.path().join("pid");
    let script = format!("sleep 30 & echo $! > '{}'; sleep 30", marker.display());
    let child = sandbox()
        .spawn(
            &shell(&script, dir.path()),
            &SandboxPolicy::danger_full_access(),
            SpawnOptions::default(),
            CancellationToken::new(),
        )
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    let grandchild = loop {
        match std::fs::read_to_string(&marker) {
            Ok(pid) if pid.ends_with('\n') => break pid.trim().to_owned(),
            _ => {
                assert!(Instant::now() < deadline, "grandchild never started");
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }
    };
    assert!(is_alive(&grandchild));
    drop(child);
    wait_until_dead(&grandchild).await;
}

#[tokio::test]
async fn a_missing_program_is_an_io_error() {
    let dir = tempfile::tempdir().unwrap();
    let error = sandbox()
        .spawn(
            &SandboxCommand::new("/nonexistent/program", dir.path()),
            &SandboxPolicy::danger_full_access(),
            SpawnOptions::default(),
            CancellationToken::new(),
        )
        .unwrap_err();
    assert!(
        matches!(&error, SandboxError::Io { action, .. } if action.contains("/nonexistent/program")),
        "{error}"
    );
}

#[tokio::test]
async fn confining_policies_are_refused_without_a_sandbox() {
    let dir = tempfile::tempdir().unwrap();
    let error = sandbox()
        .spawn(
            &shell("true", dir.path()),
            &SandboxPolicy::read_only(),
            SpawnOptions::default(),
            CancellationToken::new(),
        )
        .unwrap_err();
    assert!(matches!(error, SandboxError::Unavailable { .. }));
}

#[tokio::test]
async fn the_command_environment_is_exact() {
    let dir = tempfile::tempdir().unwrap();
    let mut policy = SandboxPolicy::danger_full_access();
    policy.env = harness_sandbox::EnvPolicy::empty();
    policy.env.set.insert("FROM_POLICY".into(), "1".into());
    let command = SandboxCommand::new("/usr/bin/env", dir.path()).env("FROM_COMMAND", "2");
    let output = sandbox()
        .run(&command, &policy, SpawnOptions::default(), CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(output.stdout.to_string_lossy(), "FROM_COMMAND=2\nFROM_POLICY=1\n");
}

#[tokio::test]
async fn for_policy_selects_no_sandbox_for_full_access() {
    let sandbox = Sandbox::for_policy(&SandboxPolicy::danger_full_access()).unwrap();
    assert_eq!(sandbox.backend().name(), "none");
}
