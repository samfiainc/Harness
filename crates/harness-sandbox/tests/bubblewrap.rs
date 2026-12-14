//! End-to-end tests that run real commands under bubblewrap.
//!
//! Every test skips (passing, with a note on stderr) when `bwrap` is missing or unprivileged
//! user namespaces are disabled, as they are in many containers and CI runners.
#![cfg(target_os = "linux")]

use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use harness_sandbox::{
    Availability, Bubblewrap, DenialKind, NetworkPolicy, Sandbox, SandboxBackend, SandboxCommand,
    SandboxMode, SandboxOutput, SandboxPolicy, SpawnOptions, Termination, TmpDirPolicy,
};
use tokio_util::sync::CancellationToken;

const TEST_TIMEOUT: Duration = Duration::from_secs(30);

fn bubblewrap() -> Option<Sandbox> {
    let backend = Bubblewrap::new();
    match backend.available() {
        Availability::Available => Some(Sandbox::new(Box::new(backend))),
        Availability::Unavailable { reason, .. } => {
            eprintln!("skipping bubblewrap test: {reason}");
            None
        }
    }
}

/// A writable `root` and a sibling `outside` directory, kept out of `/tmp` so that the private
/// tmpfs mounted there does not hide them.
struct Fixture {
    _dir: tempfile::TempDir,
    root: PathBuf,
    outside: PathBuf,
}

impl Fixture {
    fn new() -> Option<Self> {
        let base = std::env::var_os("CARGO_TARGET_TMPDIR").map(PathBuf::from)?;
        let dir = tempfile::tempdir_in(base).ok()?;
        let base = dir.path().canonicalize().ok()?;
        if base.starts_with("/tmp") {
            eprintln!("skipping bubblewrap test: the target directory is below /tmp");
            return None;
        }
        let (root, outside) = (base.join("root"), base.join("outside"));
        std::fs::create_dir(&root).ok()?;
        std::fs::create_dir(&outside).ok()?;
        std::fs::write(outside.join("readable.txt"), "outside contents\n").ok()?;
        Some(Self { _dir: dir, root, outside })
    }

    fn policy(&self) -> SandboxPolicy {
        SandboxPolicy::workspace_write(&self.root)
    }
}

async fn run_in(
    sandbox: &Sandbox,
    policy: &SandboxPolicy,
    cwd: &Path,
    script: &str,
) -> SandboxOutput {
    let command = SandboxCommand::shell(script, cwd);
    let options = SpawnOptions::with_timeout(TEST_TIMEOUT);
    sandbox.run(&command, policy, options, CancellationToken::new()).await.unwrap()
}

fn text(output: &SandboxOutput) -> String {
    format!("{}{}", output.stdout.to_string_lossy(), output.stderr.to_string_lossy())
}

#[tokio::test]
async fn writes_inside_the_root_succeed_and_outside_fail() {
    let (Some(sandbox), Some(fixture)) = (bubblewrap(), Fixture::new()) else { return };
    let inside =
        run_in(&sandbox, &fixture.policy(), &fixture.root, "echo data > file && cat file").await;
    assert!(inside.success(), "{}", text(&inside));
    assert_eq!(inside.backend, "bubblewrap");
    assert_eq!(std::fs::read_to_string(fixture.root.join("file")).unwrap(), "data\n");

    let target = fixture.outside.join("created");
    let outside = run_in(
        &sandbox,
        &fixture.policy(),
        &fixture.root,
        &format!("echo x > '{}'", target.display()),
    )
    .await;
    assert!(!outside.success());
    assert!(!target.exists());
    assert_eq!(outside.denial.map(|denial| denial.kind), Some(DenialKind::FileSystem));
}

#[tokio::test]
async fn reads_outside_the_root_work_by_default() {
    let (Some(sandbox), Some(fixture)) = (bubblewrap(), Fixture::new()) else { return };
    let script = format!("cat '{}'", fixture.outside.join("readable.txt").display());
    let output = run_in(&sandbox, &fixture.policy(), &fixture.root, &script).await;
    assert_eq!(output.stdout.to_string_lossy(), "outside contents\n", "{}", text(&output));
}

#[tokio::test]
async fn the_git_directory_is_read_only_unless_allowed() {
    let (Some(sandbox), Some(fixture)) = (bubblewrap(), Fixture::new()) else { return };
    std::fs::create_dir(fixture.root.join(".git")).unwrap();
    std::fs::write(fixture.root.join(".git/config"), "[core]\n").unwrap();
    let script = "echo evil > .git/hook; echo x >> .git/config; cat .git/config; echo ok > not-git";
    let output = run_in(&sandbox, &fixture.policy(), &fixture.root, script).await;
    assert!(output.stdout.to_string_lossy().contains("[core]"), "{}", text(&output));
    assert!(!fixture.root.join(".git/hook").exists());
    assert_eq!(std::fs::read_to_string(fixture.root.join(".git/config")).unwrap(), "[core]\n");
    assert!(fixture.root.join("not-git").exists());

    let policy = SandboxPolicy { allow_git_dir_write: true, ..fixture.policy() };
    let output = run_in(&sandbox, &policy, &fixture.root, "echo x > .git/allowed").await;
    assert!(output.success(), "{}", text(&output));
    assert!(fixture.root.join(".git/allowed").exists());
}

#[tokio::test]
async fn read_only_mode_blocks_writes_but_provides_a_private_tmp() {
    let (Some(sandbox), Some(fixture)) = (bubblewrap(), Fixture::new()) else { return };
    let marker = format!("harness-sandbox-test-{}", std::process::id());
    let script = format!(
        "echo x > file; echo \"status=$?\"; echo scratch > /tmp/{marker} && cat /tmp/{marker}; \
         echo \"$TMPDIR\""
    );
    let output = run_in(&sandbox, &SandboxPolicy::read_only(), &fixture.root, &script).await;
    assert_eq!(output.stdout.to_string_lossy(), "status=1\nscratch\n/tmp\n", "{}", text(&output));
    assert!(!fixture.root.join("file").exists());
    assert!(!Path::new("/tmp").join(&marker).exists(), "the tmpfs is private to the sandbox");
}

#[tokio::test]
async fn without_a_tmp_dir_tmp_is_read_only() {
    let (Some(sandbox), Some(fixture)) = (bubblewrap(), Fixture::new()) else { return };
    let policy = SandboxPolicy { tmp: TmpDirPolicy::None, ..SandboxPolicy::read_only() };
    let script = format!("echo x > /tmp/harness-sandbox-test-none-{}", std::process::id());
    assert!(!run_in(&sandbox, &policy, &fixture.root, &script).await.success());
}

#[tokio::test]
async fn network_is_blocked_when_denied_and_works_when_allowed() {
    let (Some(sandbox), Some(fixture)) = (bubblewrap(), Fixture::new()) else { return };
    if !Path::new("/bin/bash").exists() {
        eprintln!("skipping: /bin/bash not available");
        return;
    }
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let connect = format!("/bin/bash -c 'exec 3<>/dev/tcp/127.0.0.1/{port}'");
    let denied = run_in(&sandbox, &fixture.policy(), &fixture.root, &connect).await;
    assert!(!denied.success(), "connected despite the network being denied");
    let policy = SandboxPolicy { network: NetworkPolicy::Allowed, ..fixture.policy() };
    let allowed = run_in(&sandbox, &policy, &fixture.root, &connect).await;
    assert!(allowed.success(), "{}", text(&allowed));
}

#[tokio::test]
async fn exit_codes_and_signals_propagate() {
    let (Some(sandbox), Some(fixture)) = (bubblewrap(), Fixture::new()) else { return };
    let output = run_in(&sandbox, &fixture.policy(), &fixture.root, "exit 7").await;
    assert_eq!(output.exit.code, Some(7));
    assert_eq!(output.termination, Termination::Exited);
    // bubblewrap stays between us and the command and reports a fatal signal as 128 + signal.
    let output = run_in(&sandbox, &fixture.policy(), &fixture.root, "kill -TERM $$").await;
    assert_eq!(output.exit.code, Some(128 + 15), "{:?}", output.exit);
}

#[tokio::test]
async fn timeouts_kill_the_sandbox() {
    let (Some(sandbox), Some(fixture)) = (bubblewrap(), Fixture::new()) else { return };
    let command = SandboxCommand::shell("sleep 60 & sleep 60", &fixture.root);
    let started = Instant::now();
    let output = sandbox
        .run(
            &command,
            &fixture.policy(),
            SpawnOptions::with_timeout(Duration::from_millis(500)),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(output.termination, Termination::TimedOut);
    assert!(started.elapsed() < Duration::from_secs(15));
}

#[tokio::test]
async fn host_processes_are_invisible() {
    let (Some(sandbox), Some(fixture)) = (bubblewrap(), Fixture::new()) else { return };
    let script = format!("kill -0 {}", std::process::id());
    let output = run_in(&sandbox, &fixture.policy(), &fixture.root, &script).await;
    assert!(!output.success(), "the test process is visible from inside the PID namespace");
}

#[tokio::test]
async fn restricted_reads_hide_everything_but_the_listed_roots() {
    let (Some(sandbox), Some(fixture)) = (bubblewrap(), Fixture::new()) else { return };
    std::fs::write(fixture.root.join("inside.txt"), "inside contents\n").unwrap();
    let policy = SandboxPolicy::builder(SandboxMode::WorkspaceWrite)
        .writable_root(&fixture.root)
        .restrict_reads()
        .build()
        .unwrap();
    let script =
        format!("cat inside.txt; cat '{}'; true", fixture.outside.join("readable.txt").display());
    let output = run_in(&sandbox, &policy, &fixture.root, &script).await;
    assert_eq!(output.stdout.to_string_lossy(), "inside contents\n", "{}", text(&output));
}

#[tokio::test]
async fn denied_paths_are_hidden_even_inside_the_root() {
    let (Some(sandbox), Some(fixture)) = (bubblewrap(), Fixture::new()) else { return };
    std::fs::create_dir(fixture.root.join("secrets")).unwrap();
    std::fs::write(fixture.root.join("secrets/key"), "hunter2\n").unwrap();
    std::fs::write(fixture.root.join(".env"), "A=1\n").unwrap();
    let policy = SandboxPolicy::builder(SandboxMode::WorkspaceWrite)
        .writable_root(&fixture.root)
        .deny_path(fixture.root.join("secrets"))
        .deny_path(fixture.root.join(".env"))
        .build()
        .unwrap();
    let script = "cat secrets/key; cat .env; echo x > secrets/new; echo x >> .env; echo done";
    let output = run_in(&sandbox, &policy, &fixture.root, script).await;
    assert_eq!(output.stdout.to_string_lossy(), "done\n", "{}", text(&output));
    assert!(!fixture.root.join("secrets/new").exists());
    assert_eq!(std::fs::read_to_string(fixture.root.join(".env")).unwrap(), "A=1\n");
}

#[tokio::test]
async fn selection_picks_bubblewrap_for_confining_policies() {
    if bubblewrap().is_none() {
        return;
    }
    let sandbox = Sandbox::for_policy(&SandboxPolicy::read_only()).unwrap();
    assert_eq!(sandbox.backend().name(), "bubblewrap");
}
