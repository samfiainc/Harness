//! The real process path: `PathResolver` + `ProcessLauncher`, exercised with
//! `/bin/sh` standing in for a language server that fails to start.
#![cfg(unix)]

use std::{fs, time::Duration};

use harness_lsp::{
    ClientOptions, LspConfig, LspManager, ManagerOptions, RestartPolicy, ServerRegistry,
    ServerState,
};

fn options() -> ManagerOptions {
    ManagerOptions {
        client: ClientOptions {
            initialize_timeout: Duration::from_secs(10),
            shutdown_timeout: Duration::from_secs(2),
            ..Default::default()
        },
        restart: RestartPolicy {
            max_attempts: 1,
            initial_backoff: Duration::from_millis(20),
            ..Default::default()
        },
        ..Default::default()
    }
}

fn registry(config: &str) -> ServerRegistry {
    let mut registry = ServerRegistry::empty();
    registry.apply_config(LspConfig::from_json(config).unwrap()).unwrap();
    registry
}

#[tokio::test]
async fn a_server_that_dies_on_startup_is_reported_with_its_stderr() {
    let workspace = tempfile::tempdir().unwrap();
    fs::write(workspace.path().join("main.broken"), "x").unwrap();
    let registry = registry(
        r#"{ "servers": { "broken": {
            "command": ["/bin/sh", "-c", "echo \"fatal: $REASON in $(pwd)\" >&2; exit 7"],
            "extensions": ["broken"],
            "env": { "REASON": "toolchain missing" }
        } } }"#,
    );
    let manager = LspManager::new(workspace.path(), registry, options()).unwrap();

    let report = manager.touch_file(std::path::Path::new("main.broken")).await.unwrap();
    assert!(report.servers.is_empty());
    let note = &report.notes[0];
    assert!(note.contains("broken failed to initialize"), "{note}");
    // Environment and working directory from the definition reached the process.
    assert!(note.contains("stderr: fatal: toolchain missing in"), "{note}");
    let root = manager.workspace_root().display().to_string();
    assert!(note.contains(&root), "{note}");

    // One retry is allowed, then the server is given up on.
    tokio::time::sleep(Duration::from_millis(60)).await;
    let report = manager.touch_file(std::path::Path::new("main.broken")).await.unwrap();
    assert!(
        report.notes[0].contains("disabled after 2 consecutive failures"),
        "{:?}",
        report.notes
    );
    assert_eq!(manager.server_status()[0].state, ServerState::Failed);
    manager.shutdown().await;
}

#[tokio::test]
async fn an_uninstalled_command_is_reported_without_spawning() {
    let workspace = tempfile::tempdir().unwrap();
    fs::write(workspace.path().join("a.nope"), "x").unwrap();
    let registry = registry(
        r#"{ "servers": { "ghost": {
            "command": ["harness-lsp-test-binary-that-does-not-exist", "--stdio"],
            "extensions": ["nope"]
        } } }"#,
    );
    let manager = LspManager::new(workspace.path(), registry, options()).unwrap();
    let report = manager.touch_file(std::path::Path::new("a.nope")).await.unwrap();
    assert_eq!(
        report.notes,
        [
            "ghost is not installed (looked for `harness-lsp-test-binary-that-does-not-exist` on PATH)"
        ]
    );
    assert_eq!(
        manager
            .diagnostics_after_edit(std::path::Path::new("a.nope"), Duration::from_secs(1))
            .await,
        None
    );
}
