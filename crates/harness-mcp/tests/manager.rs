//! `McpManager`: many servers, independent lifecycles, one tool set.

// The stdio-server cases need `sh` and are Unix-only; their helpers are unused elsewhere.
#![cfg_attr(not(unix), allow(dead_code, unused_imports))]

mod common;

use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
    sync::atomic::Ordering,
    time::Duration,
};

use common::{MockHttpServer, WAIT, eventually};
use harness_mcp::{
    ConfigScope, ConfigSource, LIST_RESOURCES_TOOL, McpManager, McpManagerOptions, McpServerState,
    McpServers, READ_RESOURCE_TOOL, ReconnectPolicy, parse_mcp_config,
};
use harness_tools::{SharedTool, ToolContext, ToolError, Workspace};
use serde_json::{Value, json};
use tokio::time;

fn servers(scope: ConfigScope, definitions: Value) -> McpServers {
    let source = ConfigSource { path: "mcp.json".into(), scope, base_dir: None };
    let document = json!({ "mcpServers": definitions }).to_string();
    parse_mcp_config(&document, &source, &BTreeMap::<String, String>::new()).unwrap()
}

fn user_servers(definitions: Value) -> McpServers {
    servers(ConfigScope::User, definitions)
}

fn fast_reconnect(max_attempts: u32) -> McpManagerOptions {
    McpManagerOptions {
        reconnect: ReconnectPolicy {
            initial_delay: Duration::from_millis(30),
            max_delay: Duration::from_millis(100),
            max_attempts,
            stable_after: Duration::from_secs(3600),
        },
        ..McpManagerOptions::default()
    }
}

fn state(manager: &McpManager, name: &str) -> McpServerState {
    manager.status(name).unwrap().state
}

fn tool_names(manager: &McpManager) -> Vec<String> {
    manager.tools().iter().map(|tool| tool.spec().name).collect()
}

fn find(tools: &[SharedTool], name: &str) -> SharedTool {
    tools
        .iter()
        .find(|tool| tool.spec().name == name)
        .unwrap_or_else(|| panic!("no tool {name}"))
        .clone()
}

struct Sandbox {
    context: ToolContext,
    _directory: tempfile::TempDir,
}

fn sandbox() -> Sandbox {
    let directory = tempfile::tempdir().unwrap();
    let context = ToolContext::new(Workspace::new(directory.path()).unwrap());
    Sandbox { context, _directory: directory }
}

async fn settled(manager: &McpManager) {
    time::timeout(WAIT, manager.wait_until_settled()).await.expect("servers never settled");
}

fn shell_server(scratch: &Path, mode: &str) -> Value {
    json!({
        "command": "sh",
        "args": ["-c", common::SH_SERVER, "sh-server", scratch, mode],
        "env": { "GREETING": "hi" }
    })
}

fn starts(scratch: &Path) -> usize {
    std::fs::read_to_string(scratch.join("starts")).map_or(0, |text| text.lines().count())
}

#[tokio::test]
async fn servers_start_concurrently_and_failures_stay_isolated() {
    let alpha = MockHttpServer::start("alpha").await;
    let beta = MockHttpServer::start("beta").await;
    beta.state.set_tools(&["search", "delete_everything", "read_one", "read_two"]);
    // A port nothing listens on.
    let closed = {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap()
    };
    let mut configured = user_servers(json!({
        "alpha": { "url": alpha.url() },
        "beta": {
            "type": "http", "url": beta.url(),
            "tools": { "allow": ["search", "read_*"], "deny": ["read_two"] }
        },
        "refused": { "url": format!("http://{closed}/mcp") },
        "hangs": { "command": "sh", "args": ["-c", "exec sleep 600"], "startup_timeout_ms": 300 },
        "missing": { "command": "harness-mcp-test-no-such-binary" },
        "off": { "url": alpha.url(), "enabled": false },
        "bad name!": { "command": "x" },
        "broken": { "command": 5 }
    }));
    configured.merge(servers(ConfigScope::Project, json!({ "repo": { "url": alpha.url() } })));

    let started = time::Instant::now();
    let manager = McpManager::start(configured, McpManagerOptions::default());
    assert_eq!(state(&manager, "alpha"), McpServerState::Starting, "start() does not block");
    settled(&manager).await;
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "the hanging server's 300 ms budget bounds startup: {:?}",
        started.elapsed()
    );

    let statuses = manager.statuses();
    let names: Vec<&str> = statuses.iter().map(|status| status.name.as_str()).collect();
    assert_eq!(
        names,
        ["alpha", "bad name!", "beta", "broken", "hangs", "missing", "off", "refused", "repo"]
    );
    let by_name: BTreeMap<&str, _> =
        statuses.iter().map(|status| (status.name.as_str(), status)).collect();
    assert_eq!(by_name["alpha"].state, McpServerState::Ready);
    assert_eq!(by_name["alpha"].tool_count, 3);
    assert_eq!(by_name["alpha"].transport, "http");
    assert_eq!(by_name["alpha"].server_info.as_ref().unwrap().name, "alpha");
    assert_eq!(by_name["alpha"].instructions.as_deref(), Some("instructions from alpha"));
    assert_eq!(by_name["beta"].state, McpServerState::Ready);
    assert_eq!(by_name["beta"].tool_count, 2);
    assert_eq!(by_name["off"].state, McpServerState::Disabled);
    assert_eq!(by_name["repo"].state, McpServerState::NeedsTrust);
    assert_eq!(by_name["repo"].scope, ConfigScope::Project);
    assert!(by_name["repo"].fingerprint.as_ref().unwrap().starts_with("sha256:"));
    assert!(by_name["repo"].summary.as_ref().unwrap().starts_with("http: http://127.0.0.1"));
    let failure = |name: &str| match &by_name[name].state {
        McpServerState::Failed { error } => error.clone(),
        other => panic!("{name} should have failed, but is {other:?}"),
    };
    assert!(failure("refused").contains("MCP transport error"), "{}", failure("refused"));
    assert!(
        failure("hangs").contains("did not finish starting within 300ms"),
        "{}",
        failure("hangs")
    );
    assert!(failure("hangs").contains("startup_timeout_ms"));
    assert!(
        failure("missing").contains("harness-mcp-test-no-such-binary"),
        "{}",
        failure("missing")
    );
    assert!(failure("bad name!").contains("may only contain"), "{}", failure("bad name!"));
    assert_eq!(by_name["bad name!"].transport, "invalid");
    assert!(failure("broken").contains("`command` must be a string"));
    assert_eq!(by_name["hangs"].transport, "stdio");

    assert_eq!(
        tool_names(&manager),
        [
            "mcp__alpha__echo",
            "mcp__alpha__slow",
            "mcp__alpha__fail",
            "mcp__beta__search",
            "mcp__beta__read_one",
            LIST_RESOURCES_TOOL,
            READ_RESOURCE_TOOL,
        ]
    );
    // The untrusted project server was never contacted: alpha saw exactly one initialize.
    assert_eq!(alpha.state.count("initialize"), 1);
    manager.shutdown().await;
}

#[tokio::test]
async fn tools_route_to_their_own_server() {
    let alpha = MockHttpServer::start("alpha").await;
    let beta = MockHttpServer::start("beta").await;
    let manager = McpManager::start(
        user_servers(json!({ "alpha": { "url": alpha.url() }, "beta": { "url": beta.url() } })),
        McpManagerOptions::default(),
    );
    settled(&manager).await;
    let tools = manager.tools();
    let sandbox = sandbox();
    let from_alpha = find(&tools, "mcp__alpha__echo")
        .execute(json!({ "text": "one" }), &sandbox.context)
        .await
        .unwrap();
    let from_beta = find(&tools, "mcp__beta__echo")
        .execute(json!({ "text": "two" }), &sandbox.context)
        .await
        .unwrap();
    assert_eq!(from_alpha.output, "alpha:echo:one");
    assert_eq!(from_alpha.structured["server"], "alpha");
    assert_eq!(from_beta.output, "beta:echo:two");

    let failed = find(&tools, "mcp__alpha__fail").execute(json!({}), &sandbox.context).await;
    assert_eq!(failed.unwrap_err().to_string(), "I/O failed for mcp__alpha__fail: it broke");
    assert!(manager.client("alpha").is_some());
    assert!(manager.client("nope").is_none());
    assert_eq!(manager.stderr("alpha"), None, "HTTP servers have no stderr");
}

#[tokio::test]
async fn untrusted_project_servers_wait_for_approval() {
    let server = MockHttpServer::start("repo").await;
    let definitions = json!({ "repo": { "url": server.url() } });
    let manager = McpManager::start(
        servers(ConfigScope::Project, definitions.clone()),
        McpManagerOptions::default(),
    );
    settled(&manager).await;
    assert_eq!(state(&manager, "repo"), McpServerState::NeedsTrust);
    assert!(manager.tools().is_empty());
    assert_eq!(server.state.recorded().len(), 0, "nothing is sent before approval");

    let error = manager.restart("repo").await.unwrap_err();
    assert!(error.to_string().contains("has not been approved"), "{error}");
    assert_eq!(server.state.recorded().len(), 0, "restart is not a way around the trust check");

    manager.approve("repo").await.unwrap();
    assert_eq!(state(&manager, "repo"), McpServerState::Ready);
    assert_eq!(manager.tools().len(), 5);

    // With the fingerprint recorded as trusted, the next session starts it right away.
    let fingerprint = manager.status("repo").unwrap().fingerprint.unwrap();
    let trusting = McpManagerOptions {
        trusted_fingerprints: BTreeSet::from([fingerprint]),
        ..McpManagerOptions::default()
    };
    let next = McpManager::start(servers(ConfigScope::Project, definitions), trusting.clone());
    settled(&next).await;
    assert_eq!(state(&next, "repo"), McpServerState::Ready);

    // Any edit to the definition invalidates the approval.
    let edited = json!({ "repo": { "url": server.url(), "headers": { "X-Extra": "1" } } });
    let changed = McpManager::start(servers(ConfigScope::Project, edited), trusting);
    settled(&changed).await;
    assert_eq!(state(&changed, "repo"), McpServerState::NeedsTrust);
}

#[tokio::test]
async fn restart_recovers_a_failed_server_and_rejects_unstartable_ones() {
    let server = MockHttpServer::start("flaky").await;
    let token = format!("Bearer {}", ["fake", "value"].join("-"));
    *server.state.required_authorization.lock().unwrap() = Some("Bearer something-else".to_owned());
    let manager = McpManager::start(
        user_servers(json!({
            "flaky": { "url": server.url(), "headers": { "Authorization": token } },
            "off": { "url": server.url(), "enabled": false },
            "broken": { "url": 7 }
        })),
        McpManagerOptions::default(),
    );
    settled(&manager).await;
    let McpServerState::Failed { error } = state(&manager, "flaky") else {
        panic!("the server rejects our credentials")
    };
    assert!(error.contains("HTTP 401"), "{error}");
    assert!(manager.tools().is_empty());

    // Still failing: restart reports why.
    let error = manager.restart("flaky").await.unwrap_err();
    assert!(error.to_string().contains("HTTP 401"), "{error}");

    // The server now accepts the configured credentials.
    *server.state.required_authorization.lock().unwrap() = Some(token);
    manager.restart("flaky").await.unwrap();
    assert_eq!(state(&manager, "flaky"), McpServerState::Ready);
    assert_eq!(manager.tools().len(), 5);

    // Restarting a healthy server replaces its session.
    let sessions = server.state.sessions_created.load(Ordering::SeqCst);
    manager.restart("flaky").await.unwrap();
    assert_eq!(server.state.sessions_created.load(Ordering::SeqCst), sessions + 1);
    assert!(
        server.state.recorded().iter().any(|request| request.http_method == "DELETE"),
        "the old session is terminated"
    );

    for (name, expected) in
        [("off", "disabled"), ("broken", "definition is invalid"), ("ghost", "no MCP server")]
    {
        let error = manager.restart(name).await.unwrap_err().to_string();
        assert!(error.contains(expected), "{name}: {error}");
        let error = manager.approve(name).await.unwrap_err().to_string();
        assert!(error.contains(expected), "{name}: {error}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_restarts_leave_exactly_one_connection() {
    let server = MockHttpServer::start("busy").await;
    let manager = std::sync::Arc::new(McpManager::start(
        user_servers(json!({ "busy": { "url": server.url() } })),
        McpManagerOptions::default(),
    ));
    settled(&manager).await;
    let restarts: Vec<_> = (0..8)
        .map(|_| {
            let manager = manager.clone();
            tokio::spawn(async move { manager.restart("busy").await })
        })
        .collect();
    for restart in restarts {
        // A restart may observe the server being stopped by a later one; it must not hang.
        let _ = time::timeout(WAIT, restart).await.expect("restart hung").unwrap();
    }
    settled(&manager).await;
    eventually("the server is ready", || state(&manager, "busy") == McpServerState::Ready).await;
    // Every session but the current one was terminated, so no orphaned supervisor is left
    // holding a connection open.
    eventually("superseded sessions are terminated", || {
        server.state.sessions.lock().unwrap().len() == 1
    })
    .await;
    eventually("only one event stream remains", || {
        server.state.open_streams.load(Ordering::SeqCst) == 1
    })
    .await;
    let sandbox = sandbox();
    let echo = find(&manager.tools(), "mcp__busy__echo");
    assert_eq!(
        echo.execute(json!({ "text": "x" }), &sandbox.context).await.unwrap().output,
        "busy:echo:x"
    );
}

#[tokio::test]
async fn tool_list_changes_are_picked_up() {
    let server = MockHttpServer::start("live").await;
    let manager = McpManager::start(
        user_servers(json!({ "live": { "url": server.url(), "tools": { "deny": ["hidden"] } } })),
        McpManagerOptions::default(),
    );
    settled(&manager).await;
    let mut changes = manager.subscribe();
    changes.borrow_and_update();
    eventually("the event stream opens", || server.state.open_streams.load(Ordering::SeqCst) == 1)
        .await;

    server.state.set_tools(&["echo", "brand_new", "hidden"]);
    let notification = json!({ "jsonrpc": "2.0", "method": "notifications/tools/list_changed" });
    // A burst of notifications results in a consistent final list.
    for _ in 0..5 {
        server.state.push.send(notification.clone()).unwrap();
    }
    time::timeout(WAIT, changes.changed()).await.expect("no change was announced").unwrap();
    eventually("the new tool appears", || {
        tool_names(&manager).contains(&"mcp__live__brand_new".to_owned())
    })
    .await;
    assert_eq!(
        tool_names(&manager),
        ["mcp__live__echo", "mcp__live__brand_new", LIST_RESOURCES_TOOL, READ_RESOURCE_TOOL]
    );
    assert_eq!(manager.status("live").unwrap().tool_count, 2);
}

#[tokio::test]
async fn resource_meta_tools_span_servers() {
    let alpha = MockHttpServer::start("alpha").await;
    let beta = MockHttpServer::start("beta").await;
    let manager = McpManager::start(
        user_servers(json!({
            "alpha": { "url": alpha.url() },
            "beta": { "url": beta.url() },
            "off": { "url": beta.url(), "enabled": false }
        })),
        McpManagerOptions::default(),
    );
    settled(&manager).await;
    let tools = manager.tools();
    let list = find(&tools, LIST_RESOURCES_TOOL);
    let read = find(&tools, READ_RESOURCE_TOOL);
    let sandbox = sandbox();

    let listed = list.execute(json!({}), &sandbox.context).await.unwrap();
    assert_eq!(
        listed.output,
        "alpha: memo://greeting — greeting [text/plain]\n\
         alpha: memo://{name} (template) — memo\n\
         beta: memo://greeting — greeting [text/plain]\n\
         beta: memo://{name} (template) — memo"
    );
    assert_eq!(listed.structured["total"], 4);
    assert_eq!(listed.structured["resources"][1]["server"], "beta");
    assert_eq!(listed.structured["resourceTemplates"][0]["uriTemplate"], "memo://{name}");
    assert!(!listed.truncated);

    let only_beta = list.execute(json!({ "server": "beta" }), &sandbox.context).await.unwrap();
    assert!(!only_beta.output.contains("alpha"));
    let null_arguments = list.execute(Value::Null, &sandbox.context).await.unwrap();
    assert_eq!(null_arguments.output, listed.output);

    let contents = read
        .execute(json!({ "server": "beta", "uri": "memo://greeting" }), &sandbox.context)
        .await
        .unwrap();
    assert_eq!(contents.output, "hello from beta");
    assert_eq!(contents.structured["server"], "beta");
    assert_eq!(contents.structured["uri"], "memo://greeting");
    assert_eq!(contents.structured["contents"][0]["mimeType"], "text/plain");

    let mut tiny = sandbox.context.clone();
    tiny.max_output_bytes = 8;
    let bounded =
        read.execute(json!({ "server": "beta", "uri": "memo://greeting" }), &tiny).await.unwrap();
    assert!(bounded.truncated);
    assert!(bounded.output.len() <= 8);

    let expect_error = |result: Result<_, ToolError>, needle: &str| {
        let error: ToolError = match result {
            Ok(_) => panic!("expected an error containing {needle:?}"),
            Err(error) => error,
        };
        assert!(error.to_string().contains(needle), "{error}");
    };
    let call = |arguments: Value| read.execute(arguments, &sandbox.context);
    expect_error(
        call(json!({ "server": "beta", "uri": "memo://missing" })).await,
        "resource not found",
    );
    expect_error(
        call(json!({ "server": "ghost", "uri": "x" })).await,
        "configured servers: alpha, beta, off",
    );
    expect_error(call(json!({ "server": "off", "uri": "x" })).await, "it is disabled");
    expect_error(call(json!({ "server": "beta" })).await, "missing field `uri`");
    expect_error(call(json!({ "server": "beta", "uri": "x", "extra": 1 })).await, "unknown field");
    expect_error(
        list.execute(json!({ "server": "ghost" }), &sandbox.context).await,
        "unknown MCP server",
    );

    manager.shutdown().await;
    expect_error(call(json!({ "server": "beta", "uri": "memo://greeting" })).await, "shut down");
    drop(manager);
    expect_error(call(json!({ "server": "beta", "uri": "memo://greeting" })).await, "shut down");
    expect_error(list.execute(json!({}), &sandbox.context).await, "shut down");
}

#[cfg(unix)]
#[tokio::test]
async fn a_server_without_resources_gets_no_meta_tools() {
    let scratch = tempfile::tempdir().unwrap();
    let manager = McpManager::start(
        user_servers(json!({ "shell": shell_server(scratch.path(), "exit") })),
        McpManagerOptions::default(),
    );
    settled(&manager).await;
    assert_eq!(tool_names(&manager), ["mcp__shell__echo", "mcp__shell__crash"]);
    assert!(manager.stderr("shell").unwrap().contains("sh-server starting"));
    manager.shutdown().await;
}

#[cfg(unix)]
#[tokio::test]
async fn a_stdio_server_that_exits_is_reconnected_with_backoff() {
    let scratch = tempfile::tempdir().unwrap();
    let manager = McpManager::start(
        user_servers(json!({ "shell": shell_server(scratch.path(), "exit") })),
        fast_reconnect(3),
    );
    settled(&manager).await;
    assert_eq!(state(&manager, "shell"), McpServerState::Ready);
    assert_eq!(starts(scratch.path()), 1);
    let tools = manager.tools();
    let (echo, crash) = (find(&tools, "mcp__shell__echo"), find(&tools, "mcp__shell__crash"));
    let sandbox = sandbox();
    assert!(
        echo.execute(json!({}), &sandbox.context).await.unwrap().output.contains("greeting=hi")
    );

    let error = crash.execute(json!({}), &sandbox.context).await.unwrap_err();
    assert!(error.to_string().contains("MCP connection closed"), "{error}");

    eventually("the server is restarted", || {
        starts(scratch.path()) == 2 && state(&manager, "shell") == McpServerState::Ready
    })
    .await;
    let status = manager.status("shell").unwrap();
    assert_eq!(status.restarts, 1);
    assert_eq!(status.tool_count, 2);
    // Tools handed out before the crash follow the server to its new process.
    assert!(
        echo.execute(json!({}), &sandbox.context).await.unwrap().output.contains("greeting=hi")
    );
    manager.shutdown().await;
}

#[cfg(unix)]
#[tokio::test]
async fn reconnecting_gives_up_on_a_crash_looping_server() {
    let scratch = tempfile::tempdir().unwrap();
    let manager = McpManager::start(
        user_servers(json!({ "loop": shell_server(scratch.path(), "die-after-list") })),
        fast_reconnect(2),
    );
    eventually("the manager gives up", || {
        matches!(state(&manager, "loop"), McpServerState::Failed { error } if error.contains("Gave up"))
    })
    .await;
    let McpServerState::Failed { error } = state(&manager, "loop") else { unreachable!() };
    assert!(error.contains("Gave up after 2 reconnect attempts"), "{error}");
    assert!(error.contains("server stderr:"), "{error}");
    assert!(error.contains("fatal: dying after tools/list"), "{error}");
    assert_eq!(starts(scratch.path()), 3, "one start plus two reconnect attempts");
    assert_eq!(manager.status("loop").unwrap().restarts, 2);
    assert!(manager.tools().is_empty());
    assert!(manager.stderr("loop").unwrap().contains("fatal: dying after tools/list"));

    // Calling a tool of a server that is down explains why instead of hanging.
    time::sleep(Duration::from_millis(300)).await;
    assert_eq!(starts(scratch.path()), 3, "no further attempts after giving up");

    // An explicit restart tries again from scratch. Whether it reports the brief moment of
    // readiness or the crash that follows depends on timing, so only the attempt is asserted.
    let _ = manager.restart("loop").await;
    assert!(starts(scratch.path()) >= 4);
    manager.shutdown().await;
}

#[cfg(unix)]
#[tokio::test]
async fn tools_of_a_stopped_server_fail_with_an_explanation() {
    let scratch = tempfile::tempdir().unwrap();
    let manager = McpManager::start(
        user_servers(json!({ "shell": shell_server(scratch.path(), "exit") })),
        McpManagerOptions {
            reconnect: ReconnectPolicy { max_attempts: 0, ..ReconnectPolicy::default() },
            ..McpManagerOptions::default()
        },
    );
    settled(&manager).await;
    let tools = manager.tools();
    let (echo, crash) = (find(&tools, "mcp__shell__echo"), find(&tools, "mcp__shell__crash"));
    let sandbox = sandbox();
    crash.execute(json!({}), &sandbox.context).await.unwrap_err();
    eventually("the crash is noticed", || {
        matches!(state(&manager, "shell"), McpServerState::Failed { .. })
    })
    .await;
    let error = echo.execute(json!({}), &sandbox.context).await.unwrap_err().to_string();
    assert!(error.contains("MCP server \"shell\" is unavailable"), "{error}");
    assert!(error.contains("server closed its output stream"), "{error}");
    assert!(error.contains("Reconnection is disabled"), "{error}");
    assert!(error.contains("fatal: crashing on request"), "stderr explains the crash: {error}");
    assert_eq!(starts(scratch.path()), 1, "reconnection is disabled");
}

#[cfg(unix)]
#[tokio::test]
async fn shutdown_stops_every_server_gracefully() {
    let scratch = tempfile::tempdir().unwrap();
    let http = MockHttpServer::start("remote").await;
    let manager = McpManager::start(
        user_servers(json!({
            "shell": shell_server(scratch.path(), "exit"),
            "remote": { "url": http.url() }
        })),
        McpManagerOptions::default(),
    );
    settled(&manager).await;
    let tools = manager.tools();
    let echo = find(&tools, "mcp__shell__echo");
    let pid = std::fs::read_to_string(scratch.path().join("pid")).unwrap().trim().to_owned();

    time::timeout(WAIT, manager.shutdown()).await.expect("shutdown must not hang");
    assert_eq!(
        std::fs::read_to_string(scratch.path().join("exited")).unwrap().trim(),
        "clean",
        "the stdio server exited on its own after stdin closed"
    );
    assert!(!process_exists(&pid).await);
    assert!(http.state.recorded().iter().any(|request| request.http_method == "DELETE"));
    for status in manager.statuses() {
        assert!(
            matches!(&status.state, McpServerState::Failed { error } if error.contains("shut down")),
            "{status:?}"
        );
        assert_eq!(status.tool_count, 0);
    }
    assert!(manager.tools().is_empty());
    let sandbox = sandbox();
    let error = echo.execute(json!({}), &sandbox.context).await.unwrap_err().to_string();
    assert!(error.contains("shut down"), "{error}");
    // Idempotent.
    manager.shutdown().await;
}

#[cfg(unix)]
async fn process_exists(pid: &str) -> bool {
    tokio::process::Command::new("kill")
        .args(["-0", pid])
        .stderr(std::process::Stdio::null())
        .status()
        .await
        .is_ok_and(|status| status.success())
}

#[cfg(unix)]
#[tokio::test]
async fn dropping_the_manager_kills_its_servers() {
    let scratch = tempfile::tempdir().unwrap();
    let manager = McpManager::start(
        user_servers(json!({ "shell": shell_server(scratch.path(), "linger") })),
        McpManagerOptions::default(),
    );
    settled(&manager).await;
    let pid = std::fs::read_to_string(scratch.path().join("pid")).unwrap().trim().to_owned();
    assert!(process_exists(&pid).await);
    let tools = manager.tools();
    drop(manager);
    let deadline = time::Instant::now() + WAIT;
    while process_exists(&pid).await {
        assert!(time::Instant::now() < deadline, "the server outlived its manager");
        time::sleep(Duration::from_millis(20)).await;
    }
    // Tools that outlive the manager fail cleanly.
    let sandbox = sandbox();
    let error = tools[0].execute(json!({}), &sandbox.context).await.unwrap_err();
    assert!(error.to_string().contains("unavailable"), "{error}");
}

#[cfg(unix)]
#[tokio::test]
async fn shutdown_during_startup_does_not_leave_a_process_behind() {
    let scratch = tempfile::tempdir().unwrap();
    let pid_file = scratch.path().join("pid");
    let script = format!("echo $$ > '{}'; exec sleep 600", pid_file.display());
    let manager = McpManager::start(
        user_servers(json!({ "stuck": { "command": "sh", "args": ["-c", script] } })),
        McpManagerOptions::default(),
    );
    eventually("the process starts", || pid_file.exists()).await;
    let pid = std::fs::read_to_string(&pid_file).unwrap().trim().to_owned();
    assert_eq!(state(&manager, "stuck"), McpServerState::Starting);
    time::timeout(WAIT, manager.shutdown()).await.expect("shutdown must not wait for startup");
    let deadline = time::Instant::now() + WAIT;
    while process_exists(&pid).await {
        assert!(time::Instant::now() < deadline, "the half-started server was left running");
        time::sleep(Duration::from_millis(20)).await;
    }
}
