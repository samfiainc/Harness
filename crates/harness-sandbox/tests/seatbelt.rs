//! End-to-end tests that run real commands under `sandbox-exec`.
//!
//! Every test skips (passing, with a note on stderr) when Seatbelt cannot be used, for example
//! when the test suite itself already runs inside a sandbox.
#![cfg(target_os = "macos")]

use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use harness_sandbox::{
    DenialKind, EnvPolicy, NetworkPolicy, Sandbox, SandboxBackend, SandboxCommand, SandboxMode,
    SandboxOutput, SandboxPolicy, Seatbelt, SpawnOptions, Termination, TmpDirPolicy,
};
use tokio_util::sync::CancellationToken;

const TEST_TIMEOUT: Duration = Duration::from_secs(30);

fn seatbelt() -> Option<Sandbox> {
    let backend = Seatbelt::new();
    match backend.available() {
        harness_sandbox::Availability::Available => Some(Sandbox::new(Box::new(backend))),
        harness_sandbox::Availability::Unavailable { reason, .. } => {
            eprintln!("skipping Seatbelt test: {reason}");
            None
        }
    }
}

/// A writable `root` and a sibling `outside` directory, both with symlinks resolved.
struct Fixture {
    _dir: tempfile::TempDir,
    root: PathBuf,
    outside: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        Self::named("root")
    }

    fn named(root_name: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let (root, outside) = (base.join(root_name), base.join("outside"));
        std::fs::create_dir(&root).unwrap();
        std::fs::create_dir(&outside).unwrap();
        std::fs::write(outside.join("readable.txt"), "outside contents\n").unwrap();
        Self { _dir: dir, root, outside }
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
async fn writes_inside_the_root_succeed() {
    let Some(sandbox) = seatbelt() else { return };
    let fixture = Fixture::new();
    let script =
        "mkdir -p sub/dir && echo data > sub/dir/file && mv sub/dir/file moved && cat moved";
    let output = run_in(&sandbox, &fixture.policy(), &fixture.root, script).await;
    assert!(output.success(), "{}", text(&output));
    assert_eq!(output.stdout.to_string_lossy(), "data\n");
    assert_eq!(output.backend, "seatbelt");
    assert_eq!(output.denial, None);
    assert_eq!(std::fs::read_to_string(fixture.root.join("moved")).unwrap(), "data\n");
}

#[tokio::test]
async fn writes_outside_the_root_fail() {
    let Some(sandbox) = seatbelt() else { return };
    let fixture = Fixture::new();
    let target = fixture.outside.join("created");
    let output = run_in(
        &sandbox,
        &fixture.policy(),
        &fixture.root,
        &format!("echo x > '{}'", target.display()),
    )
    .await;
    assert!(!output.success());
    assert!(!target.exists());
    let denial = output.denial.expect("the failure is attributed to the sandbox");
    assert_eq!(denial.kind, DenialKind::FileSystem);
    assert!(denial.evidence.contains("Operation not permitted"), "{}", denial.evidence);
}

#[tokio::test]
async fn existing_files_outside_the_root_cannot_be_modified_or_removed() {
    let Some(sandbox) = seatbelt() else { return };
    let fixture = Fixture::new();
    let file = fixture.outside.join("readable.txt");
    let script = format!(
        "echo x >> '{0}'; rm -f '{0}'; mv '{0}' '{0}.bak'; chmod 000 '{0}'; true",
        file.display()
    );
    run_in(&sandbox, &fixture.policy(), &fixture.root, &script).await;
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "outside contents\n");
    assert!(!fixture.outside.join("readable.txt.bak").exists());
}

#[tokio::test]
async fn reads_outside_the_root_work_by_default() {
    let Some(sandbox) = seatbelt() else { return };
    let fixture = Fixture::new();
    let script =
        format!("cat '{}' && ls / > /dev/null", fixture.outside.join("readable.txt").display());
    let output = run_in(&sandbox, &fixture.policy(), &fixture.root, &script).await;
    assert!(output.success(), "{}", text(&output));
    assert_eq!(output.stdout.to_string_lossy(), "outside contents\n");
}

#[tokio::test]
async fn the_git_directory_is_read_only_by_default() {
    let Some(sandbox) = seatbelt() else { return };
    let fixture = Fixture::new();
    std::fs::create_dir_all(fixture.root.join(".git/hooks")).unwrap();
    std::fs::write(fixture.root.join(".git/config"), "[core]\n").unwrap();
    let script = "echo evil > .git/hooks/pre-commit; echo x >> .git/config; rm -rf .git; \
                  mv .git .git-moved; cat .git/config; echo ok > not-git";
    let output = run_in(&sandbox, &fixture.policy(), &fixture.root, script).await;
    assert!(output.stdout.to_string_lossy().contains("[core]"), "still readable");
    assert!(!fixture.root.join(".git/hooks/pre-commit").exists());
    assert_eq!(std::fs::read_to_string(fixture.root.join(".git/config")).unwrap(), "[core]\n");
    assert!(!fixture.root.join(".git-moved").exists());
    assert!(fixture.root.join("not-git").exists(), "the rest of the root stays writable");
}

#[tokio::test]
async fn a_git_directory_cannot_be_created_where_none_exists() {
    let Some(sandbox) = seatbelt() else { return };
    let fixture = Fixture::new();
    let output = run_in(&sandbox, &fixture.policy(), &fixture.root, "mkdir .git").await;
    assert!(!output.success());
    assert!(!fixture.root.join(".git").exists());
    assert_eq!(output.denial.map(|denial| denial.kind), Some(DenialKind::FileSystem));
}

#[tokio::test]
async fn git_writes_can_be_allowed_explicitly() {
    let Some(sandbox) = seatbelt() else { return };
    let fixture = Fixture::new();
    std::fs::create_dir(fixture.root.join(".git")).unwrap();
    let policy = SandboxPolicy { allow_git_dir_write: true, ..fixture.policy() };
    let output = run_in(&sandbox, &policy, &fixture.root, "echo x > .git/file").await;
    assert!(output.success(), "{}", text(&output));
    assert!(fixture.root.join(".git/file").exists());
}

#[tokio::test]
async fn read_only_paths_inside_the_root_are_enforced() {
    let Some(sandbox) = seatbelt() else { return };
    let fixture = Fixture::new();
    std::fs::create_dir(fixture.root.join("vendor")).unwrap();
    let policy = SandboxPolicy::builder(SandboxMode::WorkspaceWrite)
        .writable_root(&fixture.root)
        .read_only_path(fixture.root.join("vendor"))
        .build()
        .unwrap();
    let output = run_in(&sandbox, &policy, &fixture.root, "echo x > vendor/f; echo y > ok").await;
    assert!(output.success(), "{}", text(&output));
    assert!(!fixture.root.join("vendor/f").exists());
    assert!(fixture.root.join("ok").exists());
}

#[tokio::test]
async fn symlinks_cannot_be_used_to_write_outside_the_root() {
    let Some(sandbox) = seatbelt() else { return };
    let fixture = Fixture::new();
    let script = format!("ln -s '{}' escape && echo x > escape/created", fixture.outside.display());
    let output = run_in(&sandbox, &fixture.policy(), &fixture.root, &script).await;
    assert!(!output.success());
    assert!(!fixture.outside.join("created").exists());
}

#[tokio::test]
async fn hard_links_cannot_be_used_to_write_outside_the_root() {
    let Some(sandbox) = seatbelt() else { return };
    let fixture = Fixture::new();
    let target = fixture.outside.join("readable.txt");
    let script = format!("ln '{}' alias && echo pwned >> alias", target.display());
    let output = run_in(&sandbox, &fixture.policy(), &fixture.root, &script).await;
    assert!(!output.success());
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "outside contents\n");
}

#[tokio::test]
async fn a_symlinked_root_is_resolved_before_enforcement() {
    let Some(sandbox) = seatbelt() else { return };
    let fixture = Fixture::new();
    let link = fixture.outside.join("link-to-root");
    std::os::unix::fs::symlink(&fixture.root, &link).unwrap();
    let policy = SandboxPolicy::workspace_write(&link);
    let output = run_in(&sandbox, &policy, &link, "echo x > via-link").await;
    assert!(output.success(), "{}", text(&output));
    assert!(fixture.root.join("via-link").exists());
}

#[tokio::test]
async fn paths_with_quotes_spaces_and_unicode_are_confined_correctly() {
    let Some(sandbox) = seatbelt() else { return };
    let fixture = Fixture::named("my \"proj\" (v2) — ünï\\code");
    // A sibling whose name extends the root's must not be writable (prefix confusion).
    let sibling = PathBuf::from(format!("{}-sibling", fixture.root.display()));
    std::fs::create_dir(&sibling).unwrap();
    let command = SandboxCommand::new("/bin/sh", &fixture.root)
        .args([
            "-c",
            "echo in > inside; echo out > \"$1/created\"; echo out > \"$2/created\"",
            "sh",
        ])
        .arg(&sibling)
        .arg(&fixture.outside);
    let output = sandbox
        .run(
            &command,
            &fixture.policy(),
            SpawnOptions::with_timeout(TEST_TIMEOUT),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert!(fixture.root.join("inside").exists(), "{}", text(&output));
    assert!(!sibling.join("created").exists());
    assert!(!fixture.outside.join("created").exists());
}

#[tokio::test]
async fn read_only_mode_blocks_all_writes_except_the_private_tmp() {
    let Some(sandbox) = seatbelt() else { return };
    let fixture = Fixture::new();
    let script = "echo x > file; echo \"status=$?\"; f=$(mktemp) && echo scratch > \"$f\" && cat \"$f\"; \
                  echo \"$TMPDIR\"";
    let output = run_in(&sandbox, &SandboxPolicy::read_only(), &fixture.root, script).await;
    let stdout = output.stdout.to_string_lossy();
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(&lines[..2], ["status=1", "scratch"], "{}", text(&output));
    assert!(!fixture.root.join("file").exists());
    let tmp = Path::new(lines[2]);
    assert!(tmp.file_name().unwrap().to_str().unwrap().starts_with("harness-sandbox-"));
    assert!(!tmp.exists(), "the private temporary directory is removed after the run");
}

#[tokio::test]
async fn the_shared_tmp_is_not_writable_unless_requested() {
    let Some(sandbox) = seatbelt() else { return };
    let fixture = Fixture::new();
    // `outside` lives below the host's temporary directory.
    let target = fixture.outside.join("shared-tmp-write");
    let script = format!("echo x > '{}'", target.display());
    let private = run_in(&sandbox, &SandboxPolicy::read_only(), &fixture.root, &script).await;
    assert!(!private.success());
    assert!(!target.exists());
    let policy = SandboxPolicy { tmp: TmpDirPolicy::Shared, ..SandboxPolicy::read_only() };
    let shared = run_in(&sandbox, &policy, &fixture.root, &script).await;
    assert!(shared.success(), "{}", text(&shared));
    assert!(target.exists());
}

#[tokio::test]
async fn without_a_tmp_dir_nothing_is_writable_in_read_only_mode() {
    let Some(sandbox) = seatbelt() else { return };
    let fixture = Fixture::new();
    let policy = SandboxPolicy { tmp: TmpDirPolicy::None, ..SandboxPolicy::read_only() };
    let output = run_in(
        &sandbox,
        &policy,
        &fixture.root,
        "mktemp || echo no-tmp; echo x > /tmp/harness-sandbox-test-$$ || echo no-slash-tmp",
    )
    .await;
    let stdout = output.stdout.to_string_lossy();
    assert!(stdout.contains("no-tmp") && stdout.contains("no-slash-tmp"), "{}", text(&output));
}

#[tokio::test]
async fn dev_null_and_standard_streams_stay_usable() {
    let Some(sandbox) = seatbelt() else { return };
    let fixture = Fixture::new();
    let script =
        "echo discarded > /dev/null && echo to-stderr > /dev/stderr && echo to-stdout | cat";
    let output = run_in(&sandbox, &SandboxPolicy::read_only(), &fixture.root, script).await;
    assert!(output.success(), "{}", text(&output));
    assert_eq!(output.stdout.to_string_lossy(), "to-stdout\n");
    assert_eq!(output.stderr.to_string_lossy(), "to-stderr\n");
}

fn connect(port: u16) -> String {
    format!("/usr/bin/nc -v -z -w 3 127.0.0.1 {port}")
}

#[tokio::test]
async fn network_is_blocked_when_denied() {
    let Some(sandbox) = seatbelt() else { return };
    let fixture = Fixture::new();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let output = run_in(&sandbox, &fixture.policy(), &fixture.root, &connect(port)).await;
    assert!(!output.success(), "connected despite the network being denied");
    let denial = output.denial.expect("the failure is attributed to the sandbox");
    assert_eq!(denial.kind, DenialKind::Network, "{}", denial.evidence);
}

#[tokio::test]
async fn listening_is_blocked_when_network_is_denied() {
    let Some(sandbox) = seatbelt() else { return };
    let fixture = Fixture::new();
    let output = run_in(
        &sandbox,
        &fixture.policy(),
        &fixture.root,
        "/usr/bin/nc -l 127.0.0.1 0 < /dev/null",
    )
    .await;
    assert!(!output.success());
}

#[tokio::test]
async fn network_works_when_allowed() {
    let Some(sandbox) = seatbelt() else { return };
    let fixture = Fixture::new();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let policy = SandboxPolicy { network: NetworkPolicy::Allowed, ..fixture.policy() };
    let output = run_in(&sandbox, &policy, &fixture.root, &connect(port)).await;
    assert!(output.success(), "{}", text(&output));
}

#[tokio::test]
async fn loopback_host_rules_allow_only_the_listed_port() {
    let Some(sandbox) = seatbelt() else { return };
    let fixture = Fixture::new();
    let allowed = TcpListener::bind("127.0.0.1:0").unwrap();
    let other = TcpListener::bind("127.0.0.1:0").unwrap();
    let (allowed_port, other_port) =
        (allowed.local_addr().unwrap().port(), other.local_addr().unwrap().port());
    let policy = SandboxPolicy {
        network: NetworkPolicy::AllowHosts(vec![format!("127.0.0.1:{allowed_port}")]),
        ..fixture.policy()
    };
    let output = run_in(&sandbox, &policy, &fixture.root, &connect(allowed_port)).await;
    assert!(output.success(), "{}", text(&output));
    let output = run_in(&sandbox, &policy, &fixture.root, &connect(other_port)).await;
    assert!(!output.success(), "reached a port that was not allowed");
    assert_eq!(output.denial.map(|denial| denial.kind), Some(DenialKind::Network));
}

#[tokio::test]
async fn exit_codes_propagate() {
    let Some(sandbox) = seatbelt() else { return };
    let fixture = Fixture::new();
    let output = run_in(&sandbox, &fixture.policy(), &fixture.root, "exit 7").await;
    assert_eq!((output.exit.code, output.exit.signal), (Some(7), None));
    assert_eq!(output.termination, Termination::Exited);
    assert_eq!(output.denial, None);
}

#[tokio::test]
async fn signals_propagate() {
    let Some(sandbox) = seatbelt() else { return };
    let fixture = Fixture::new();
    let output = run_in(&sandbox, &fixture.policy(), &fixture.root, "kill -TERM $$").await;
    assert_eq!((output.exit.code, output.exit.signal), (None, Some(15)));
    let child = run_in(
        &sandbox,
        &fixture.policy(),
        &fixture.root,
        "sh -c 'kill -KILL $$'; echo \"child=$?\"",
    )
    .await;
    assert_eq!(child.stdout.to_string_lossy(), "child=137\n");
}

#[tokio::test]
async fn timeouts_kill_sandboxed_process_trees() {
    let Some(sandbox) = seatbelt() else { return };
    let fixture = Fixture::new();
    let command = SandboxCommand::shell("sleep 60 & echo $!; sleep 60", &fixture.root);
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
    assert_eq!(output.exit.signal, Some(9));
    assert!(started.elapsed() < Duration::from_secs(15));
    let pid = output.stdout.to_string_lossy().trim().to_owned();
    let deadline = Instant::now() + Duration::from_secs(5);
    while std::process::Command::new("/bin/kill")
        .args(["-0", &pid])
        .stderr(std::process::Stdio::null())
        .status()
        .unwrap()
        .success()
    {
        assert!(Instant::now() < deadline, "background process {pid} survived the timeout");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn sandboxed_processes_cannot_signal_processes_outside_the_sandbox() {
    let Some(sandbox) = seatbelt() else { return };
    let fixture = Fixture::new();
    let mut victim = std::process::Command::new("/bin/sleep").arg("30").spawn().unwrap();
    let script = format!("kill -TERM {}", victim.id());
    let output = run_in(&sandbox, &fixture.policy(), &fixture.root, &script).await;
    let survived = victim.try_wait().unwrap().is_none();
    victim.kill().unwrap();
    victim.wait().unwrap();
    assert!(!output.success());
    assert!(survived);
}

#[tokio::test]
async fn restricted_reads_hide_everything_but_the_listed_roots() {
    let Some(sandbox) = seatbelt() else { return };
    let fixture = Fixture::new();
    std::fs::write(fixture.root.join("inside.txt"), "inside contents\n").unwrap();
    let policy = SandboxPolicy::builder(SandboxMode::WorkspaceWrite)
        .writable_root(&fixture.root)
        .restrict_reads()
        .build()
        .unwrap();
    let secret = fixture.outside.join("readable.txt");
    let script = format!(
        "cat inside.txt; cat '{}'; ls '{}'; true",
        secret.display(),
        fixture.outside.display()
    );
    let output = run_in(&sandbox, &policy, &fixture.root, &script).await;
    assert_eq!(output.stdout.to_string_lossy(), "inside contents\n", "{}", text(&output));
    assert_eq!(output.stderr.to_string_lossy().matches("Operation not permitted").count(), 2);

    let widened = SandboxPolicy::builder(SandboxMode::WorkspaceWrite)
        .writable_root(&fixture.root)
        .readable_root(&fixture.outside)
        .build()
        .unwrap();
    let output =
        run_in(&sandbox, &widened, &fixture.root, &format!("cat '{}'", secret.display())).await;
    assert_eq!(output.stdout.to_string_lossy(), "outside contents\n");
    let write = format!("echo x > '{}'", fixture.outside.join("w").display());
    assert!(
        !run_in(&sandbox, &widened, &fixture.root, &write).await.success(),
        "readable is not writable"
    );
}

#[tokio::test]
async fn denied_paths_are_unreadable_and_unwritable_even_inside_the_root() {
    let Some(sandbox) = seatbelt() else { return };
    let fixture = Fixture::new();
    std::fs::create_dir(fixture.root.join("secrets")).unwrap();
    std::fs::write(fixture.root.join("secrets/key"), "hunter2\n").unwrap();
    std::fs::write(fixture.root.join(".env"), "A=1\n").unwrap();
    let policy = SandboxPolicy::builder(SandboxMode::WorkspaceWrite)
        .writable_root(&fixture.root)
        .deny_path(fixture.root.join("secrets"))
        .deny_path(fixture.root.join(".env"))
        .build()
        .unwrap();
    let script =
        "cat secrets/key; ls secrets; cat .env; echo x > secrets/new; echo x >> .env; echo done";
    let output = run_in(&sandbox, &policy, &fixture.root, script).await;
    assert_eq!(output.stdout.to_string_lossy(), "done\n", "{}", text(&output));
    assert!(!fixture.root.join("secrets/new").exists());
    assert_eq!(std::fs::read_to_string(fixture.root.join(".env")).unwrap(), "A=1\n");
}

#[tokio::test]
async fn the_environment_is_filtered_by_the_policy() {
    let Some(sandbox) = seatbelt() else { return };
    let fixture = Fixture::new();
    let mut policy = fixture.policy();
    policy.env = EnvPolicy::empty();
    policy.env.set.insert("VISIBLE".into(), "yes".into());
    let command = SandboxCommand::new("/usr/bin/env", &fixture.root);
    let output = sandbox
        .run(&command, &policy, SpawnOptions::with_timeout(TEST_TIMEOUT), CancellationToken::new())
        .await
        .unwrap();
    let stdout = output.stdout.to_string_lossy();
    let mut names: Vec<&str> = stdout.lines().filter_map(|line| line.split('=').next()).collect();
    names.sort_unstable();
    assert_eq!(names, ["TMPDIR", "VISIBLE"], "{stdout}");
}

#[tokio::test]
async fn stdin_reaches_the_sandboxed_command() {
    let Some(sandbox) = seatbelt() else { return };
    let fixture = Fixture::new();
    let command = SandboxCommand::new("/bin/cat", &fixture.root);
    let options = SpawnOptions {
        stdin: Some(b"piped in".to_vec()),
        ..SpawnOptions::with_timeout(TEST_TIMEOUT)
    };
    let output =
        sandbox.run(&command, &fixture.policy(), options, CancellationToken::new()).await.unwrap();
    assert_eq!(output.stdout.to_string_lossy(), "piped in");
}

#[tokio::test]
async fn selection_picks_seatbelt_for_confining_policies() {
    if seatbelt().is_none() {
        return;
    }
    let sandbox = Sandbox::for_policy(&SandboxPolicy::read_only()).unwrap();
    assert_eq!(sandbox.backend().name(), "seatbelt");
}

#[tokio::test]
async fn git_can_read_a_repository_but_not_commit_to_it() {
    let Some(sandbox) = seatbelt() else { return };
    if !Path::new("/usr/bin/git").exists() {
        eprintln!("skipping: git not installed");
        return;
    }
    let fixture = Fixture::new();
    let init = std::process::Command::new("/usr/bin/git")
        .args(["init", "-q"])
        .current_dir(&fixture.root)
        .output()
        .unwrap();
    if !init.status.success() {
        eprintln!("skipping: git init failed: {}", String::from_utf8_lossy(&init.stderr));
        return;
    }
    std::fs::write(fixture.root.join("file"), "x").unwrap();
    let mut policy = fixture.policy();
    policy.env = EnvPolicy::inherit_all();
    let status = run_in(&sandbox, &policy, &fixture.root, "/usr/bin/git status --short").await;
    assert!(status.success(), "{}", text(&status));
    assert_eq!(status.stdout.to_string_lossy(), "?? file\n");
    let add = run_in(&sandbox, &policy, &fixture.root, "/usr/bin/git add file").await;
    assert!(!add.success(), "git add wrote to a read-only .git");
    assert!(add.denial.is_some(), "{}", text(&add));
    assert!(!fixture.root.join(".git/index").exists());
}
