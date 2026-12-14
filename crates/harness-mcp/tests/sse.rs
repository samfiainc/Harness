//! The legacy HTTP+SSE transport against an in-process axum server.

mod common;

use std::{collections::BTreeMap, time::Duration};

use common::{MockSseServer, WAIT, test_config};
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

async fn connect(server: &MockSseServer) -> McpClient {
    McpClient::connect_sse(&server.url(), &no_headers(), test_config()).await.unwrap()
}

#[tokio::test]
async fn requests_are_posted_to_the_announced_endpoint_and_answered_on_the_stream() {
    let server = MockSseServer::start("legacy").await;
    let client = connect(&server).await;
    assert_eq!(client.protocol_version(), "2024-11-05");
    assert_eq!(client.initialization().server_info.name, "legacy");

    assert_eq!(client.list_tools(token()).await.unwrap().len(), 3);
    let result = client.call_tool("echo", json!({ "text": "hi" }), token()).await.unwrap();
    assert_eq!(result.text(), "legacy:echo:hi");

    let recorded = server.state.recorded();
    assert_eq!(recorded[0].http_method, "GET");
    assert_eq!(recorded[0].header("accept"), Some("text/event-stream"));
    let posts: Vec<_> = recorded.iter().filter(|request| request.http_method == "POST").collect();
    assert_eq!(
        posts.iter().map(|request| request.rpc_method()).collect::<Vec<_>>(),
        ["initialize", "notifications/initialized", "tools/list", "tools/call"]
    );
    assert!(posts.iter().all(|request| request.header("content-type") == Some("application/json")));
}

#[tokio::test]
async fn notifications_and_progress_arrive_on_the_stream() {
    let server = MockSseServer::start("legacy").await;
    let client = connect(&server).await;
    let mut notifications = client.subscribe_notifications();
    server.push(json!({ "jsonrpc": "2.0", "method": "notifications/tools/list_changed" })).await;
    let notification = time::timeout(WAIT, notifications.recv()).await.unwrap().unwrap();
    assert_eq!(notification.method, ServerNotification::TOOLS_LIST_CHANGED);

    let (progress, mut updates) = mpsc::channel(4);
    let result = client
        .call_tool_with("progress", json!({}), RequestOptions::default().with_progress(progress))
        .await
        .unwrap();
    assert_eq!(result.text(), "progressed");
    assert_eq!(updates.recv().await.unwrap().progress, 1.0);
}

#[tokio::test]
async fn static_headers_authenticate_the_stream_and_every_post() {
    let server = MockSseServer::start("auth").await;
    let secret = format!("Bearer {}", ["placeholder", "token"].join("-"));
    *server.state.required_authorization.lock().unwrap() = Some(secret.clone());

    let error =
        McpClient::connect_sse(&server.url(), &no_headers(), test_config()).await.err().unwrap();
    assert!(matches!(&error, McpError::Http { status: 401, message } if message.contains("OAuth")));

    let headers = BTreeMap::from([("Authorization".to_owned(), secret.clone())]);
    let client = McpClient::connect_sse(&server.url(), &headers, test_config()).await.unwrap();
    client.ping(token()).await.unwrap();
    let recorded = server.state.recorded();
    assert!(recorded.len() >= 4);
    // The first recorded request is the rejected attempt.
    assert!(
        recorded[1..]
            .iter()
            .all(|request| request.header("authorization") == Some(secret.as_str()))
    );
}

#[tokio::test]
async fn a_closed_stream_closes_the_client_and_fails_pending_requests() {
    let server = MockSseServer::start("legacy").await;
    let config = McpConfig { request_timeout: Duration::from_secs(30), ..test_config() };
    let client = McpClient::connect_sse(&server.url(), &no_headers(), config).await.unwrap();
    let pending = client.call_tool("slow", json!({}), token());
    let crash = async {
        time::sleep(Duration::from_millis(100)).await;
        server.close_streams();
    };
    let (result, ()) = time::timeout(WAIT, async { tokio::join!(pending, crash) })
        .await
        .expect("the pending request must fail when the stream ends, not at its timeout");
    assert_eq!(result.unwrap_err(), McpError::Closed("server closed the event stream".into()));
    time::timeout(WAIT, client.closed()).await.unwrap();
    assert!(matches!(client.ping(token()).await, Err(McpError::Closed(_))));
}

#[tokio::test]
async fn an_endpoint_on_another_origin_is_refused() {
    let server = MockSseServer::start("hijack").await;
    server.announce_endpoint("http://attacker.invalid/messages");
    let error =
        McpClient::connect_sse(&server.url(), &no_headers(), test_config()).await.err().unwrap();
    assert!(matches!(&error, McpError::Protocol(m) if m.contains("different origin")), "{error}");
    let posts = server.state.recorded().iter().filter(|r| r.http_method == "POST").count();
    assert_eq!(posts, 0, "nothing may be sent anywhere after a refused endpoint");
}

#[tokio::test]
async fn a_stream_that_never_announces_an_endpoint_times_out() {
    // A Streamable HTTP server's GET stream is a valid event stream with no `endpoint` event.
    let server = common::MockHttpServer::start("modern").await;
    server.state.issue_sessions.store(false, std::sync::atomic::Ordering::SeqCst);
    let config = McpConfig { request_timeout: Duration::from_millis(150), ..test_config() };
    let error = McpClient::connect_sse(&server.url(), &no_headers(), config).await.err().unwrap();
    assert_eq!(error, McpError::Timeout(Duration::from_millis(150)));
}

#[tokio::test]
async fn a_failed_post_fails_only_its_request() {
    let server = MockSseServer::start("legacy").await;
    let client = connect(&server).await;
    // Rejecting POSTs from now on does not affect the already open stream.
    *server.state.required_authorization.lock().unwrap() = Some("Bearer changed".to_owned());
    let error = client.ping(token()).await.unwrap_err();
    assert!(matches!(error, McpError::Http { status: 401, .. }), "{error}");
    assert!(!client.is_closed());
    *server.state.required_authorization.lock().unwrap() = None;
    client.ping(token()).await.unwrap();
}

#[tokio::test]
async fn shutdown_closes_the_stream() {
    let server = MockSseServer::start("legacy").await;
    let client = connect(&server).await;
    client.shutdown().await;
    assert!(client.is_closed());
    assert_eq!(
        client.ping(token()).await.unwrap_err(),
        McpError::Closed("client shut down".into())
    );
}
