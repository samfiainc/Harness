#[cfg(unix)]
use std::time::Duration;

use harness_core::ToolCall;
use harness_tools::{
    ListFiles, ReadFile, SearchContent, Tool, ToolContext, ToolError, Workspace, WriteFile,
    standard_registry,
};
use serde_json::{Value, json};
use tempfile::tempdir;
use tokio_util::sync::CancellationToken;

fn context(root: &std::path::Path) -> ToolContext {
    ToolContext::new(Workspace::new(root).unwrap())
}

fn assert_outside_workspace(error: ToolError) {
    assert!(matches!(error, ToolError::OutsideWorkspace(_)), "unexpected error: {error}");
}

#[tokio::test]
async fn nested_traversal_is_rejected_without_touching_outside_files() {
    let sandbox = tempdir().unwrap();
    let workspace = sandbox.path().join("workspace");
    let outside = sandbox.path().join("outside");
    tokio::fs::create_dir(&workspace).await.unwrap();
    tokio::fs::create_dir(&outside).await.unwrap();
    let secret = outside.join("secret.txt");
    tokio::fs::write(&secret, "unchanged").await.unwrap();
    let context = context(&workspace);

    assert_eq!(
        context.workspace.resolve("src/nested/../README.md").unwrap(),
        context.workspace.root().join("src/README.md")
    );
    for path in [
        "../outside/secret.txt",
        "src/../../outside/secret.txt",
        "src/./../../../outside/secret.txt",
    ] {
        assert_outside_workspace(context.workspace.resolve(path).unwrap_err());
        assert_outside_workspace(
            ReadFile.execute(json!({"path": path}), &context).await.unwrap_err(),
        );
    }

    assert_outside_workspace(
        WriteFile
            .execute(json!({"path": "../created.txt", "content": "attack"}), &context)
            .await
            .unwrap_err(),
    );
    assert!(!sandbox.path().join("created.txt").exists());
    assert_eq!(tokio::fs::read_to_string(secret).await.unwrap(), "unchanged");
}

#[tokio::test]
async fn absolute_paths_are_rejected_even_when_they_do_not_exist() {
    let workspace = tempdir().unwrap();
    let outside = tempdir().unwrap();
    let target = outside.path().join("created.txt");
    let context = context(workspace.path());

    assert_outside_workspace(context.workspace.resolve(&target).unwrap_err());
    assert_outside_workspace(
        WriteFile
            .execute(json!({"path": target.to_string_lossy(), "content": "attack"}), &context)
            .await
            .unwrap_err(),
    );
    assert!(!target.exists());
}

#[cfg(unix)]
#[tokio::test]
async fn symlink_escapes_and_swaps_fail_closed_on_every_call() {
    use std::os::unix::fs::symlink;

    let workspace = tempdir().unwrap();
    let outside = tempdir().unwrap();
    let safe = workspace.path().join("safe");
    tokio::fs::create_dir(&safe).await.unwrap();
    tokio::fs::write(safe.join("secret.txt"), "safe").await.unwrap();
    let outside_secret = outside.path().join("secret.txt");
    tokio::fs::write(&outside_secret, "unchanged").await.unwrap();
    let link = workspace.path().join("swap");
    symlink(&safe, &link).unwrap();
    let context = context(workspace.path());

    let output = ReadFile.execute(json!({"path": "swap/secret.txt"}), &context).await.unwrap();
    assert!(output.output.contains("safe"));
    tokio::fs::remove_file(&link).await.unwrap();
    symlink(outside.path(), &link).unwrap();

    assert_outside_workspace(
        ReadFile.execute(json!({"path": "swap/secret.txt"}), &context).await.unwrap_err(),
    );
    assert_outside_workspace(
        WriteFile
            .execute(json!({"path": "swap/secret.txt", "content": "attack"}), &context)
            .await
            .unwrap_err(),
    );
    symlink(&outside_secret, workspace.path().join("file-link")).unwrap();
    assert_outside_workspace(
        ReadFile.execute(json!({"path": "file-link"}), &context).await.unwrap_err(),
    );
    assert_eq!(tokio::fs::read_to_string(outside_secret).await.unwrap(), "unchanged");
}

#[cfg(unix)]
#[tokio::test]
async fn broken_symlink_parents_cannot_escape_when_their_target_is_missing() {
    use std::os::unix::fs::symlink;

    let workspace = tempdir().unwrap();
    let outside = tempdir().unwrap();
    let missing_target = outside.path().join("missing");
    symlink(&missing_target, workspace.path().join("escape")).unwrap();
    let context = context(workspace.path());

    let result = WriteFile
        .execute(json!({"path": "escape/nested/created.txt", "content": "attack"}), &context)
        .await;
    assert!(result.is_err(), "write followed a broken symlink outside the workspace");
    assert!(!missing_target.exists(), "write created directories outside the workspace");
}

#[cfg(unix)]
#[tokio::test]
async fn unix_sockets_are_not_read_or_reported_as_regular_files() {
    use std::os::unix::net::UnixListener;

    let workspace = tempdir().unwrap();
    let socket_path = workspace.path().join("control.sock");
    let _socket = UnixListener::bind(&socket_path).unwrap();
    tokio::fs::write(workspace.path().join("regular.txt"), "needle").await.unwrap();
    let context = context(workspace.path());

    let result = tokio::time::timeout(
        Duration::from_secs(1),
        ReadFile.execute(json!({"path": "control.sock"}), &context),
    )
    .await
    .expect("reading a socket must not block");
    assert!(result.is_err());

    let listed = ListFiles.execute(json!({}), &context).await.unwrap();
    assert!(!listed.output.contains("control.sock"));
    let searched = SearchContent.execute(json!({"query": "needle"}), &context).await.unwrap();
    assert!(searched.output.contains("regular.txt"));
    assert!(!searched.output.contains("control.sock"));
}

#[tokio::test]
async fn unicode_paths_round_trip_without_normalizing_tool_input() {
    let workspace = tempdir().unwrap();
    let context = context(workspace.path());
    let path = "資料/ café/naïve-🦀-e\u{301}.txt";
    let contents = "snowman ☃, crab 🦀, and 世界";

    let written =
        WriteFile.execute(json!({"path": path, "content": contents}), &context).await.unwrap();
    assert_eq!(written.structured["path"], path);
    let read = ReadFile.execute(json!({"path": path}), &context).await.unwrap();
    assert!(read.output.contains(contents));
    assert_eq!(tokio::fs::read_to_string(workspace.path().join(path)).await.unwrap(), contents);
}

#[tokio::test]
async fn textual_tool_outputs_respect_utf8_byte_budgets() {
    let workspace = tempdir().unwrap();
    let contents = "🦀é界".repeat(100);
    tokio::fs::write(workspace.path().join("large.txt"), &contents).await.unwrap();
    tokio::fs::write(workspace.path().join(format!("{}.txt", "🦀".repeat(20))), "needle")
        .await
        .unwrap();
    let mut context = context(workspace.path());

    for max_output_bytes in [0, 1, 2, 3, 4, 8, 64] {
        context.max_output_bytes = max_output_bytes;
        let output = ReadFile.execute(json!({"path": "large.txt"}), &context).await.unwrap();
        assert!(output.truncated);
        assert!(
            output.output.len() <= max_output_bytes,
            "read_file returned {} bytes with a {max_output_bytes}-byte budget",
            output.output.len()
        );
    }

    context.max_output_bytes = 64;
    let search = SearchContent.execute(json!({"query": "🦀"}), &context).await.unwrap();
    assert!(search.truncated);
    assert!(search.output.len() <= 64, "search_content exceeded its output budget");
    let list = ListFiles.execute(json!({}), &context).await.unwrap();
    assert!(list.truncated);
    assert!(list.output.len() <= 64, "list_files exceeded its output budget");
}

#[tokio::test]
async fn malformed_json_arguments_fail_without_side_effects() {
    let workspace = tempdir().unwrap();
    let registry = standard_registry();

    for tool in [
        "list_files",
        "read_file",
        "write_file",
        "edit_file",
        "run_command",
        "search_content",
        "repository_map",
    ] {
        let result = registry
            .execute(
                ToolCall::new(tool, Value::String("{not valid JSON".into())),
                context(workspace.path()),
            )
            .await;
        assert!(result.is_error, "{tool} accepted a non-object payload");
        assert!(result.output.contains("invalid arguments"), "{tool}: {}", result.output);
    }

    let target = workspace.path().join("not-created.txt");
    let result = registry
        .execute(
            ToolCall::new(
                "write_file",
                json!({"path": "not-created.txt", "content": "attack", "unexpected": true}),
            ),
            context(workspace.path()),
        )
        .await;
    assert!(result.is_error);
    assert!(!target.exists());
}

#[tokio::test]
async fn pre_cancelled_registry_calls_do_not_write_files() {
    let workspace = tempdir().unwrap();
    let mut context = context(workspace.path());
    context.cancellation = CancellationToken::new();
    context.cancellation.cancel();

    let result = standard_registry()
        .execute(
            ToolCall::new("write_file", json!({"path": "cancelled.txt", "content": "attack"})),
            context,
        )
        .await;
    assert!(result.is_error);
    assert!(result.output.contains("cancelled"));
    assert!(!workspace.path().join("cancelled.txt").exists());
}

#[cfg(unix)]
#[tokio::test]
async fn cancelling_a_running_command_returns_promptly() {
    let workspace = tempdir().unwrap();
    let context = context(workspace.path());
    let cancellation = context.cancellation.clone();
    let task = tokio::spawn(async move {
        standard_registry()
            .execute(
                ToolCall::new("run_command", json!({"command": "sleep", "args": ["30"]})),
                context,
            )
            .await
    });

    tokio::time::sleep(Duration::from_millis(50)).await;
    cancellation.cancel();
    let result = tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .expect("cancelled command did not stop")
        .unwrap();
    assert!(result.is_error);
    assert!(result.output.contains("cancelled"));
}

#[test]
fn every_standard_tool_has_an_explicit_side_effect_class() {
    use harness_core::ToolKind;
    let registry = harness_tools::standard_registry();
    let unclassified: Vec<&str> = registry
        .names()
        .into_iter()
        .filter(|name| registry.kind(name) == ToolKind::Other)
        .collect();
    assert!(
        unclassified.is_empty(),
        "classify these tools in READ_TOOLS, EDIT_TOOLS, EXECUTE_TOOLS or NETWORK_TOOLS: \
         {unclassified:?}"
    );
    for (name, kind) in [
        ("read_file", ToolKind::Read),
        ("glob", ToolKind::Read),
        ("git_log", ToolKind::Read),
        ("multi_edit", ToolKind::Edit),
        ("apply_patch", ToolKind::Edit),
        ("bash", ToolKind::Execute),
        ("bash_background", ToolKind::Execute),
        ("git_commit", ToolKind::Execute),
        ("web_fetch", ToolKind::Network),
    ] {
        assert_eq!(registry.kind(name), kind, "{name}");
    }
}
