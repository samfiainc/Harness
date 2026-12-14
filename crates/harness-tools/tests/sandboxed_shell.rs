//! The `bash` tool confined by a real operating-system sandbox.
//!
//! These tests run actual commands under the platform backend (Seatbelt on
//! macOS, bubblewrap on Linux) and skip themselves where none is usable, for
//! example inside another sandbox or on a runner without user namespaces.

#![cfg(unix)]

use harness_core::{ToolCall, ToolResult};
use harness_sandbox::{NetworkPolicy, SandboxMode, SandboxPolicy};
use harness_tools::{Bash, ShellConfig, ToolContext, ToolRegistry, Workspace};
use serde_json::json;
use tempfile::TempDir;

struct Confined {
    workspace: TempDir,
    outside: TempDir,
    registry: ToolRegistry,
}

impl Confined {
    /// `None` when this machine cannot sandbox, in which case the test passes
    /// vacuously after saying so.
    fn new(configure: impl FnOnce(&std::path::Path) -> SandboxPolicy) -> Option<Self> {
        if !harness_sandbox::detect().available().is_available() {
            eprintln!("skipping: no usable sandbox backend on this machine");
            return None;
        }
        let workspace = TempDir::new().unwrap();
        let outside = TempDir::new().unwrap();
        let shell = ShellConfig::new().login(false).sandbox(configure(workspace.path())).unwrap();
        assert!(shell.sandbox_backend().is_some());
        let mut registry = ToolRegistry::new();
        registry.register(Bash::new(shell)).unwrap();
        Some(Self { workspace, outside, registry })
    }

    async fn bash(&self, command: &str) -> ToolResult {
        let context = ToolContext::new(Workspace::new(self.workspace.path()).unwrap());
        self.registry.execute(ToolCall::new("bash", json!({ "command": command })), context).await
    }
}

fn exit_code(result: &ToolResult) -> i64 {
    result.structured["exit_code"].as_i64().unwrap_or(-1)
}

#[tokio::test]
async fn writes_are_confined_to_the_workspace_and_reads_still_work() {
    let Some(confined) = Confined::new(|root| SandboxPolicy::workspace_write(root)) else { return };
    std::fs::write(confined.outside.path().join("readable.txt"), "outside data").unwrap();

    let inside = confined.bash("echo built > artifact.txt && cat artifact.txt").await;
    assert_eq!(exit_code(&inside), 0, "{}", inside.output);
    assert!(inside.output.contains("built"));
    assert!(confined.workspace.path().join("artifact.txt").exists());

    let target = confined.outside.path().join("escape.txt");
    let escape = confined.bash(&format!("echo pwned > '{}'", target.display())).await;
    assert_ne!(exit_code(&escape), 0, "{}", escape.output);
    assert!(!target.exists(), "a write outside the workspace must not land");

    let read = confined
        .bash(&format!("cat '{}'", confined.outside.path().join("readable.txt").display()))
        .await;
    assert_eq!(exit_code(&read), 0, "{}", read.output);
    assert!(read.output.contains("outside data"));
}

#[tokio::test]
async fn a_private_temporary_directory_is_writable_and_removed_afterwards() {
    let Some(confined) = Confined::new(|root| SandboxPolicy::workspace_write(root)) else { return };
    let result = confined.bash("touch \"$TMPDIR/scratch\" && echo \"$TMPDIR\"").await;
    assert_eq!(exit_code(&result), 0, "{}", result.output);
    let tmp = result.output.lines().next().unwrap().trim().to_owned();
    assert!(!tmp.is_empty());
    assert!(!std::path::Path::new(&tmp).exists(), "the private TMPDIR is cleaned up: {tmp}");
}

#[tokio::test]
async fn the_git_directory_is_read_only_unless_allowed() {
    let Some(confined) = Confined::new(|root| SandboxPolicy::workspace_write(root)) else { return };
    std::fs::create_dir(confined.workspace.path().join(".git")).unwrap();
    let blocked = confined.bash("echo '#!/bin/sh' > .git/pre-commit-hook").await;
    assert_ne!(exit_code(&blocked), 0, "{}", blocked.output);
    assert!(!confined.workspace.path().join(".git/pre-commit-hook").exists());

    let Some(permissive) = Confined::new(|root| {
        SandboxPolicy::builder(SandboxMode::WorkspaceWrite)
            .writable_root(root)
            .allow_git_dir_write(true)
            .build()
            .unwrap()
    }) else {
        return;
    };
    std::fs::create_dir(permissive.workspace.path().join(".git")).unwrap();
    let allowed = permissive.bash("echo ok > .git/note && cat .git/note").await;
    assert_eq!(exit_code(&allowed), 0, "{}", allowed.output);
}

#[tokio::test]
async fn read_only_mode_blocks_every_workspace_write() {
    let Some(confined) = Confined::new(|_| SandboxPolicy::read_only()) else { return };
    std::fs::write(confined.workspace.path().join("existing.txt"), "data").unwrap();
    let read = confined.bash("cat existing.txt").await;
    assert_eq!(exit_code(&read), 0, "{}", read.output);
    let write = confined.bash("echo x > new.txt").await;
    assert_ne!(exit_code(&write), 0, "{}", write.output);
    assert!(!confined.workspace.path().join("new.txt").exists());
}

#[tokio::test]
async fn a_denied_network_cannot_reach_a_local_listener() {
    let Some(confined) = Confined::new(|root| {
        SandboxPolicy::builder(SandboxMode::WorkspaceWrite)
            .writable_root(root)
            .network(NetworkPolicy::Denied)
            .build()
            .unwrap()
    }) else {
        return;
    };
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    // Bash's /dev/tcp opens a TCP connection without needing curl or nc.
    let result =
        confined.bash(&format!("exec 3<>/dev/tcp/127.0.0.1/{port} && echo connected")).await;
    assert!(!result.output.contains("connected"), "{}", result.output);
    assert_ne!(exit_code(&result), 0, "{}", result.output);
}
