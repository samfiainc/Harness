//! The Streamable HTTP transport against an in-process axum server.

mod common;

use std::{collections::BTreeMap, sync::atomic::Ordering, time::Duration};

use common::{MockHttpServer, WAIT, eventually, test_config};
use harness_mcp::{McpClient, McpConfig, McpError, RequestOptions, ServerNotification};
use serde_json::json;
use tokio::{sync::mpsc, time};
use tokio_util::sync::CancellationToken;

fn token() -> CancellationToken {
    CancellationToken::new()
}

fn no_headers() -> BTreeMap<String, String> {
    BTreeMap::new()
}

async fn connect(server: &MockHttpServer) -> McpClient {
    McpClient::connect_http(&server.url(), &no_headers(), test_config()).await.unwrap()
}

#[tokio::test]
async fn json_responses_carry_session_and_protocol_headers() {
    let server = MockHttpServer::start("json").await;
    let client = connect(&server).await;
    assert_eq!(client.initialization().server_info.name, "json");
    assert_eq!(client.stderr(), None);

    let tools = client.list_tools(token()).await.unwrap();
    assert_eq!(tools.len(), 3);
    let result = client.call_tool("echo", json!({ "text": "hi" }), token()).await.unwrap();
    assert_eq!(result.text(), "json:echo:hi");
    client.ping(token()).await.unwrap();

    let recorded = server.state.recorded();
    let posts: Vec<_> = recorded.iter().filter(|request| request.http_method == "POST").collect();
    let initialize = posts[0];
    assert_eq!(initialize.rpc_method(), "initialize");
    assert_eq!(initialize.header("mcp-session-id"), None);
    assert_eq!(initialize.header("mcp-protocol-version"), None);
    assert_eq!(initialize.header("content-type"), Some("application/json"));
    let accept = initialize.header("accept").unwrap();
    assert!(accept.contains("application/json") && accept.contains("text/event-stream"));
    assert!(initialize.header("user-agent").unwrap().starts_with("harness-mcp/"));

    assert_eq!(posts[1].rpc_method(), "notifications/initialized");
    for request in &posts[1..] {
        assert_eq!(request.header("mcp-session-id"), Some("session-0"), "{request:?}");
        assert_eq!(request.header("mcp-protocol-version"), Some("2025-06-18"), "{request:?}");
    }
    assert_eq!(
        server
            .state
            .rpc_methods()
            .into_iter()
            .filter(|method| !method.is_empty())
            .collect::<Vec<_>>(),
        ["initialize", "notifications/initialized", "tools/list", "tools/call", "ping"]
    );
}

#[tokio::test]
async fn event_stream_responses_deliver_interleaved_notifications_and_the_result() {
    let server = MockHttpServer::start("sse").await;
    server.state.respond_with_sse.store(true, Ordering::SeqCst);
    let client = connect(&server).await;

    let (progress, mut updates) = mpsc::channel(4);
    let result = client
        .call_tool_with("progress", json!({}), RequestOptions::default().with_progress(progress))
        .await
        .unwrap();
    assert_eq!(result.text(), "progressed");
    let update = updates.recv().await.unwrap();
    assert_eq!((update.progress, update.total), (1.0, Some(2.0)));
    assert_eq!(client.malformed_message_count(), 0, "comments and foreign events are ignored");

    let echoed = client.call_tool("echo", json!({ "text": "streamed" }), token()).await.unwrap();
    assert_eq!(echoed.text(), "sse:echo:streamed");
}

#[tokio::test]
async fn the_negotiated_protocol_version_is_sent_after_initialization() {
    let server = MockHttpServer::start("old").await;
    *server.state.protocol_version.lock().unwrap() = "2025-03-26".to_owned();
    let client = connect(&server).await;
    assert_eq!(client.protocol_version(), "2025-03-26");
    client.ping(token()).await.unwrap();
    let ping = server.state.recorded().into_iter().find(|r| r.rpc_method() == "ping").unwrap();
    assert_eq!(ping.header("mcp-protocol-version"), Some("2025-03-26"));
}

#[tokio::test]
async fn servers_without_sessions_work_statelessly() {
    let server = MockHttpServer::start("stateless").await;
    server.state.issue_sessions.store(false, Ordering::SeqCst);
    server.state.offer_event_stream.store(false, Ordering::SeqCst);
    let client = connect(&server).await;
    client.ping(token()).await.unwrap();
    assert!(
        server.state.recorded().iter().all(|request| request.header("mcp-session-id").is_none())
    );

    client.shutdown().await;
    assert!(
        server.state.recorded().iter().all(|request| request.http_method != "DELETE"),
        "there is no session to terminate"
    );
}

#[tokio::test]
async fn static_headers_authenticate_every_request() {
    let server = MockHttpServer::start("auth").await;
    let secret = format!("Bearer {}", ["not", "a", "real", "credential"].join("-"));
    *server.state.required_authorization.lock().unwrap() = Some(secret.clone());

    let error =
        McpClient::connect_http(&server.url(), &no_headers(), test_config()).await.err().unwrap();
    let McpError::Http { status, message } = &error else { panic!("expected HTTP error: {error}") };
    assert_eq!(*status, 401);
    assert!(message.contains("invalid or missing credentials"), "{message}");
    assert!(message.contains("bearer_token"), "the hint names the setting to fix: {message}");
    assert!(message.contains("OAuth"), "{message}");

    let headers = BTreeMap::from([
        ("Authorization".to_owned(), secret.clone()),
        ("X-Tenant".to_owned(), "acme".to_owned()),
    ]);
    let client = McpClient::connect_http(&server.url(), &headers, test_config()).await.unwrap();
    client.ping(token()).await.unwrap();
    eventually("the event stream opens", || server.state.open_streams.load(Ordering::SeqCst) == 1)
        .await;
    let authorized: Vec<_> = server
        .state
        .recorded()
        .into_iter()
        .filter(|request| request.header("x-tenant") == Some("acme"))
        .collect();
    assert!(authorized.len() >= 4, "initialize, initialized, ping and the GET stream");
    assert!(
        authorized.iter().all(|request| request.header("authorization") == Some(secret.as_str()))
    );
}

#[tokio::test]
async fn the_get_stream_delivers_server_initiated_notifications() {
    let server = MockHttpServer::start("push").await;
    let client = connect(&server).await;
    let mut notifications = client.subscribe_notifications();
    eventually("the event stream opens", || server.state.open_streams.load(Ordering::SeqCst) == 1)
        .await;

    server
        .state
        .push
        .send(json!({ "jsonrpc": "2.0", "method": "notifications/tools/list_changed" }))
        .unwrap();
    let notification = time::timeout(WAIT, notifications.recv()).await.unwrap().unwrap();
    assert_eq!(notification.method, ServerNotification::TOOLS_LIST_CHANGED);

    let stream =
        server.state.recorded().into_iter().find(|request| request.http_method == "GET").unwrap();
    assert_eq!(stream.header("accept"), Some("text/event-stream"));
    assert_eq!(stream.header("mcp-session-id"), Some("session-0"));
    assert_eq!(stream.header("mcp-protocol-version"), Some("2025-06-18"));

    // Server requests arriving on the stream are answered with a POST.
    server.state.push.send(json!({ "jsonrpc": "2.0", "id": "srv-1", "method": "ping" })).unwrap();
    eventually("the ping is answered", || {
        server.state.recorded().iter().any(|request| request.body["id"] == "srv-1")
    })
    .await;
    let reply =
        server.state.recorded().into_iter().find(|request| request.body["id"] == "srv-1").unwrap();
    assert_eq!(reply.body["result"], json!({}));
}

#[tokio::test]
async fn servers_that_refuse_the_get_stream_are_still_usable() {
    let server = MockHttpServer::start("no-get").await;
    server.state.offer_event_stream.store(false, Ordering::SeqCst);
    let client = connect(&server).await;
    eventually("the GET is attempted", || {
        server.state.recorded().iter().any(|request| request.http_method == "GET")
    })
    .await;
    client.ping(token()).await.unwrap();
    time::sleep(Duration::from_millis(100)).await;
    let attempts =
        server.state.recorded().iter().filter(|request| request.http_method == "GET").count();
    assert_eq!(attempts, 1, "405 means the stream is not offered; do not retry");

    let disabled = McpConfig { http_event_stream: false, ..test_config() };
    let quiet = MockHttpServer::start("quiet").await;
    let client = McpClient::connect_http(&quiet.url(), &no_headers(), disabled).await.unwrap();
    client.ping(token()).await.unwrap();
    assert!(quiet.state.recorded().iter().all(|request| request.http_method != "GET"));
}

#[tokio::test]
async fn an_expired_session_is_transparently_reinitialized() {
    let server = MockHttpServer::start("expiring").await;
    let client = connect(&server).await;
    let mut notifications = client.subscribe_notifications();
    assert_eq!(
        client.call_tool("echo", json!({ "text": "a" }), token()).await.unwrap().text(),
        "expiring:echo:a"
    );

    server.state.forget_sessions();
    // Several requests discover the expiry at once; the session is renewed exactly once.
    let (one, two, three) = tokio::join!(
        client.call_tool("echo", json!({ "text": "b" }), token()),
        client.call_tool("echo", json!({ "text": "c" }), token()),
        client.ping(token())
    );
    assert_eq!(one.unwrap().text(), "expiring:echo:b");
    assert_eq!(two.unwrap().text(), "expiring:echo:c");
    three.unwrap();
    assert_eq!(server.state.sessions_created.load(Ordering::SeqCst), 2);
    assert_eq!(server.state.count("initialize"), 2);
    assert_eq!(server.state.count("notifications/initialized"), 2);

    let latest =
        server.state.recorded().into_iter().rev().find(|r| r.rpc_method() == "ping").unwrap();
    assert_eq!(latest.header("mcp-session-id"), Some("session-1"));

    // Callers are nudged to refresh whatever they cached from the old session.
    let notification = time::timeout(WAIT, notifications.recv()).await.unwrap().unwrap();
    assert_eq!(notification.method, ServerNotification::TOOLS_LIST_CHANGED);

    // The server-initiated stream follows the new session.
    eventually("the stream reconnects with the new session", || {
        server.state.recorded().iter().any(|request| {
            request.http_method == "GET" && request.header("mcp-session-id") == Some("session-1")
        })
    })
    .await;
}

#[tokio::test]
async fn shutdown_terminates_the_session_with_delete() {
    let server = MockHttpServer::start("bye").await;
    let client = connect(&server).await;
    eventually("the event stream opens", || server.state.open_streams.load(Ordering::SeqCst) == 1)
        .await;
    client.shutdown().await;
    let delete = server
        .state
        .recorded()
        .into_iter()
        .find(|request| request.http_method == "DELETE")
        .expect("shutdown sends DELETE");
    assert_eq!(delete.header("mcp-session-id"), Some("session-0"));
    assert!(server.state.sessions.lock().unwrap().is_empty());
    eventually("the event stream is closed", || {
        server.state.open_streams.load(Ordering::SeqCst) == 0
    })
    .await;
    assert!(matches!(client.ping(token()).await, Err(McpError::Closed(_))));
}

#[tokio::test]
async fn dropping_the_client_closes_its_connections() {
    let server = MockHttpServer::start("dropped").await;
    let client = connect(&server).await;
    eventually("the event stream opens", || server.state.open_streams.load(Ordering::SeqCst) == 1)
        .await;
    drop(client);
    eventually("the event stream is closed", || {
        server.state.open_streams.load(Ordering::SeqCst) == 0
    })
    .await;
}

#[tokio::test]
async fn rpc_and_http_errors_fail_only_the_request_that_caused_them() {
    let server = MockHttpServer::start("errors").await;
    let client = connect(&server).await;
    let error = client.request("no/such/method", json!({}), RequestOptions::default()).await;
    assert!(matches!(error, Err(McpError::Rpc { code: -32601, .. })));
    let missing = client.read_resource("memo://missing", token()).await.unwrap_err();
    assert!(
        matches!(missing, McpError::Rpc { code: -32002, message, .. } if message.contains("memo://missing"))
    );
    assert_eq!(
        client.read_resource("memo://greeting", token()).await.unwrap().contents[0].text.as_deref(),
        Some("hello from errors")
    );
    assert!(!client.is_closed());
}

#[tokio::test]
async fn a_slow_tool_times_out_and_cancellation_is_posted() {
    let server = MockHttpServer::start("slow").await;
    let client = connect(&server).await;
    let options = RequestOptions::default().with_timeout(Duration::from_millis(100));
    let error = client.call_tool_with("slow", json!({}), options).await.unwrap_err();
    assert_eq!(error, McpError::Timeout(Duration::from_millis(100)));
    eventually("the cancellation is posted", || server.state.count("notifications/cancelled") == 1)
        .await;
    let cancelled = server
        .state
        .recorded()
        .into_iter()
        .find(|request| request.rpc_method() == "notifications/cancelled")
        .unwrap();
    assert_eq!(cancelled.body["params"]["reason"], "request timed out");

    let cancellation = token();
    let cancel_soon = async {
        time::sleep(Duration::from_millis(50)).await;
        cancellation.cancel();
    };
    let (result, ()) =
        tokio::join!(client.call_tool("slow", json!({}), cancellation.clone()), cancel_soon);
    assert_eq!(result.unwrap_err(), McpError::Cancelled);
    eventually("the second cancellation is posted", || {
        server.state.count("notifications/cancelled") == 2
    })
    .await;
    // The connection is unaffected.
    assert_eq!(
        client.call_tool("echo", json!({ "text": "ok" }), token()).await.unwrap().text(),
        "slow:echo:ok"
    );
}

#[tokio::test]
async fn an_unreachable_server_fails_requests_with_a_transport_error() {
    let server = MockHttpServer::start("gone").await;
    let client = connect(&server).await;
    let url = server.url();
    server.stop();
    drop(server);
    // The listener is gone; depending on timing the request is refused or its connection reset.
    let deadline = time::Instant::now() + WAIT;
    loop {
        match client.ping(token()).await {
            Err(McpError::Transport(_)) => break,
            other => {
                assert!(
                    time::Instant::now() < deadline,
                    "expected a transport error, got {other:?}"
                );
                time::sleep(Duration::from_millis(20)).await;
            }
        }
    }
    assert!(!client.is_closed(), "HTTP has no connection to lose; later requests may succeed");

    let config = McpConfig { request_timeout: Duration::from_secs(5), ..test_config() };
    let error = McpClient::connect_http(&url, &no_headers(), config).await.err().unwrap();
    assert!(matches!(error, McpError::Transport(_)), "{error}");
    assert!(!error.to_string().contains(&url), "errors never echo the URL: {error}");
}

#[tokio::test]
async fn invalid_urls_and_headers_are_configuration_errors() {
    for url in ["not a url", "ftp://example.test/mcp", "http://"] {
        let error = McpClient::connect_http(url, &no_headers(), test_config()).await.err().unwrap();
        assert!(matches!(error, McpError::Configuration(_)), "{url}: {error}");
    }
    let headers = BTreeMap::from([("bad header".to_owned(), "v".to_owned())]);
    let error = McpClient::connect_http("http://127.0.0.1:1/mcp", &headers, test_config())
        .await
        .err()
        .unwrap();
    assert!(matches!(error, McpError::Configuration(m) if m.contains("bad header")));
}
