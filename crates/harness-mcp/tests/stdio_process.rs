//! The stdio transport against real child processes (small POSIX shell servers).
#![cfg(unix)]

mod common;

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

use common::{WAIT, eventually, test_config};
use harness_mcp::{
    ConfigScope, ConfigSource, McpClient, McpConfig, McpError, McpServerConfig, parse_mcp_config,
};
use serde_json::json;
use tokio::{process::Command, time};
use tokio_util::sync::CancellationToken;

/// A line-oriented MCP server. It relies on the client writing `"jsonrpc"` then `"id"` first.
/// `$1` is a scratch directory; `$2` selects what happens once stdin closes.
const SERVER: &str = r#"
echo "sh-server starting in $(pwd)" >&2
echo "$$" > "$1/pid"
reply() { printf '{"jsonrpc":"2.0","id":%s,"result":%s}\n' "$1" "$2"; }
while IFS= read -r line; do
  id=$(printf '%s\n' "$line" | sed -n 's/^{"jsonrpc":"2.0","id":\([0-9][0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"initialize"'*)
      reply "$id" '{"protocolVersion":"2025-06-18","capabilities":{"tools":{}},"serverInfo":{"name":"sh-server","version":"1"}}' ;;
    *'"method":"tools/list"'*)
      reply "$id" '{"tools":[{"name":"echo","inputSchema":{"type":"object"}},{"name":"crash","inputSchema":{"type":"object"}}]}' ;;
    *'"name":"crash"'*)
      echo "fatal: crashing on request" >&2
      exit 3 ;;
    *'"method":"tools/call"'*)
      reply "$id" "{\"content\":[{\"type\":\"text\",\"text\":\"greeting=$GREETING cwd=$(pwd)\"}]}" ;;
    *'"method":"ping"'*)
      reply "$id" '{}' ;;
  esac
done
if [ "$2" = "linger" ]; then
  exec sleep 600
fi
echo "clean" > "$1/exited"
"#;

fn token() -> CancellationToken {
    CancellationToken::new()
}

fn server_command(scratch: &Path, on_eof: &str) -> Command {
    let mut command = Command::new("sh");
    command.arg("-c").arg(SERVER).arg("sh-server").arg(scratch).arg(on_eof);
    command
}

async fn pid(scratch: &Path) -> String {
    let path = scratch.join("pid");
    eventually("the server records its pid", || path.exists()).await;
    std::fs::read_to_string(path).unwrap().trim().to_owned()
}

async fn is_running(pid: &str) -> bool {
    Command::new("kill")
        .args(["-0", pid])
        .stderr(Stdio::null())
        .status()
        .await
        .is_ok_and(|status| status.success())
}

async fn wait_until_gone(pid: &str) {
    let deadline = time::Instant::now() + WAIT;
    while is_running(pid).await {
        assert!(time::Instant::now() < deadline, "process {pid} is still running");
        time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn spawned_server_is_initialized_called_and_shut_down_cleanly() {
    let scratch = tempfile::tempdir().unwrap();
    let client =
        McpClient::spawn(&mut server_command(scratch.path(), "exit"), test_config()).await.unwrap();
    assert_eq!(client.initialization().server_info.name, "sh-server");
    let tools = client.list_tools(token()).await.unwrap();
    assert_eq!(tools.iter().map(|tool| tool.name.as_str()).collect::<Vec<_>>(), ["echo", "crash"]);
    client.ping(token()).await.unwrap();
    assert!(client.stderr().unwrap().contains("sh-server starting"));

    let pid = pid(scratch.path()).await;
    assert!(is_running(&pid).await);
    let started = time::Instant::now();
    client.shutdown().await;
    assert!(started.elapsed() < Duration::from_secs(2), "the server exits when stdin closes");
    // Closing stdin let the server run its own exit path instead of being killed.
    assert_eq!(std::fs::read_to_string(scratch.path().join("exited")).unwrap().trim(), "clean");
    assert!(!is_running(&pid).await);
    assert!(client.stderr().unwrap().contains("sh-server starting"), "stderr outlives the process");
}

#[tokio::test]
async fn a_server_that_ignores_stdin_closing_is_killed_after_the_grace_period() {
    let scratch = tempfile::tempdir().unwrap();
    let config = McpConfig { shutdown_grace: Duration::from_millis(150), ..test_config() };
    let client =
        McpClient::spawn(&mut server_command(scratch.path(), "linger"), config).await.unwrap();
    let pid = pid(scratch.path()).await;
    let started = time::Instant::now();
    client.shutdown().await;
    let elapsed = started.elapsed();
    assert!(elapsed >= Duration::from_millis(150), "the grace period is honoured: {elapsed:?}");
    assert!(elapsed < Duration::from_secs(3), "shutdown does not wait for the server: {elapsed:?}");
    assert!(!is_running(&pid).await);
    assert!(!scratch.path().join("exited").exists());
}

#[tokio::test]
async fn dropping_the_client_kills_the_server() {
    let scratch = tempfile::tempdir().unwrap();
    let client = McpClient::spawn(&mut server_command(scratch.path(), "linger"), test_config())
        .await
        .unwrap();
    let pid = pid(scratch.path()).await;
    assert!(is_running(&pid).await);
    drop(client);
    wait_until_gone(&pid).await;
}

#[tokio::test]
async fn a_crash_mid_call_fails_the_call_and_keeps_stderr_for_diagnosis() {
    let scratch = tempfile::tempdir().unwrap();
    let config = McpConfig { request_timeout: Duration::from_secs(30), ..test_config() };
    let client =
        McpClient::spawn(&mut server_command(scratch.path(), "exit"), config).await.unwrap();
    let error = time::timeout(WAIT, client.call_tool("crash", json!({}), token()))
        .await
        .expect("a crash must fail the call immediately")
        .unwrap_err();
    assert_eq!(error, McpError::Closed("server closed its output stream".into()));
    time::timeout(WAIT, client.closed()).await.unwrap();
    eventually("stderr is captured", || {
        client.stderr().is_some_and(|stderr| stderr.contains("fatal: crashing on request"))
    })
    .await;
    client.shutdown().await;
}

#[tokio::test]
async fn startup_failures_explain_themselves() {
    let mut missing = Command::new("harness-mcp-test-command-that-does-not-exist");
    let error = McpClient::spawn(&mut missing, test_config()).await.err().unwrap();
    let McpError::Startup { reason, stderr } = &error else { panic!("unexpected error {error}") };
    assert!(reason.contains("harness-mcp-test-command-that-does-not-exist"), "{reason}");
    assert!(reason.contains("PATH"), "{reason}");
    assert!(stderr.is_empty());

    let mut exits = Command::new("sh");
    exits.arg("-c").arg("echo 'config file missing: /etc/server.toml' >&2; exit 2");
    let error = McpClient::spawn(&mut exits, test_config()).await.err().unwrap();
    let McpError::Startup { reason, stderr } = &error else { panic!("unexpected error {error}") };
    assert!(reason.contains("closed its output stream"), "{reason}");
    assert!(stderr.contains("config file missing: /etc/server.toml"), "{stderr}");
    assert!(error.to_string().contains("server stderr:\nconfig file missing"), "{error}");

    let mut silent = Command::new("sh");
    silent.arg("-c").arg("echo 'waiting for a debugger' >&2; exec sleep 600");
    let config = McpConfig { request_timeout: Duration::from_millis(300), ..test_config() };
    let started = time::Instant::now();
    let error = McpClient::spawn(&mut silent, config).await.err().unwrap();
    assert!(started.elapsed() < Duration::from_secs(3));
    let McpError::Startup { reason, stderr } = &error else { panic!("unexpected error {error}") };
    assert!(reason.contains("timed out"), "{reason}");
    assert!(stderr.contains("waiting for a debugger"), "{stderr}");
}

#[tokio::test]
async fn stderr_capture_is_bounded() {
    let mut noisy = Command::new("sh");
    // ~1 MiB of stderr before the handshake, ending in a recognisable marker.
    noisy.arg("-c").arg(format!(
        "i=0; while [ $i -lt 16384 ]; do echo '{}' >&2; i=$((i+1)); done; echo END-MARKER >&2; {}",
        "e".repeat(63),
        "sh -c \"$0\" sh-server \"$1\" exit"
    ));
    let scratch = tempfile::tempdir().unwrap();
    noisy.arg(SERVER).arg(scratch.path());
    let config = McpConfig { max_stderr_bytes: 4096, ..test_config() };
    let client = McpClient::spawn(&mut noisy, config).await.unwrap();
    let stderr = client.stderr().unwrap();
    assert!(stderr.len() <= 4096 * 3, "lossy decoding may expand bytes, but not without bound");
    assert!(stderr.len() >= 2048);
    assert!(stderr.contains("END-MARKER"), "the newest output is what is kept");
    client.shutdown().await;
}

fn configured(scratch: &Path, definition: serde_json::Value) -> McpServerConfig {
    let source = ConfigSource {
        path: scratch.join(".mcp.json"),
        scope: ConfigScope::Project,
        base_dir: Some(scratch.to_path_buf()),
    };
    let document = json!({ "mcpServers": { "shell": definition } }).to_string();
    let env = BTreeMap::from([("WHO".to_owned(), "world".to_owned())]);
    let mut parsed = parse_mcp_config(&document, &source, &env).unwrap();
    assert!(parsed.issues.is_empty(), "{:?}", parsed.issues);
    parsed.servers.remove(0)
}

#[tokio::test]
async fn configured_servers_receive_their_arguments_environment_and_working_directory() {
    let scratch = tempfile::tempdir().unwrap();
    let work = scratch.path().join("work");
    std::fs::create_dir(&work).unwrap();
    let server = configured(
        scratch.path(),
        json!({
            "command": "sh",
            "args": ["-c", SERVER, "sh-server", scratch.path(), "exit"],
            "env": { "GREETING": "hello-${WHO}" },
            "cwd": "work",
            "timeout_ms": 4000
        }),
    );
    let client = McpClient::connect_server(&server, McpConfig::default()).await.unwrap();
    let result = client.call_tool("echo", json!({}), token()).await.unwrap();
    let text = result.text();
    assert!(text.contains("greeting=hello-world"), "{text}");
    let reported: PathBuf = text.split("cwd=").nth(1).unwrap().into();
    assert_eq!(reported.canonicalize().unwrap(), work.canonicalize().unwrap());
    client.shutdown().await;
}
