mod common;

use std::time::Duration;

use common::{connected, test_config, text_result};
use harness_mcp::{McpConfig, McpError, McpTool};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

fn tool(name: &str) -> McpTool {
    McpTool {
        name: name.into(),
        title: None,
        description: Some(format!("Fake {name} tool")),
        input_schema: json!({
            "type": "object",
            "properties": { "path": { "type": "string" } },
            "required": ["path"]
        }),
        output_schema: None,
        annotations: None,
    }
}

#[tokio::test]
async fn initializes_handles_notifications_and_lists_namespaced_tools() {
    let (client, mut server) = connected(test_config()).await;
    assert!(client.supports_tools());
    assert_eq!(client.initialization().server_info.name, "fake-server");
    assert!(client.initialization().capabilities.tools.as_ref().unwrap().list_changed);
    let mut notifications = client.subscribe_notifications();

    let client_operation = client.list_tool_specs("fs", CancellationToken::new());
    let server_operation = async {
        let first = server.request("tools/list").await;
        assert_eq!(first["params"], json!({}));
        server
            .respond(
                first["id"].clone(),
                json!({ "tools": [tool("read_file")], "nextCursor": "page-2" }),
            )
            .await;

        let second = server.request("tools/list").await;
        assert_eq!(second["params"], json!({ "cursor": "page-2" }));
        server
            .send(json!({
                "jsonrpc": "2.0",
                "method": "notifications/tools/list_changed",
                "params": { "generation": 2 }
            }))
            .await;
        server.respond(second["id"].clone(), json!({ "tools": [tool("write_file")] })).await;
    };
    let (specs, ()) = tokio::join!(client_operation, server_operation);
    let specs = specs.unwrap();
    assert_eq!(specs.len(), 2);
    assert_eq!(specs[0].spec.name, "mcp__fs__read_file");
    assert_eq!(specs[0].remote_name, "read_file");
    assert_eq!(specs[1].spec.input_schema["required"], json!(["path"]));
    let notification = notifications.recv().await.unwrap();
    assert_eq!(notification.method, "notifications/tools/list_changed");
    assert_eq!(notification.params["generation"], 2);

    let client_operation = client.call_tool(
        &specs[0].remote_name,
        json!({ "path": "README.md" }),
        CancellationToken::new(),
    );
    let server_operation = async {
        let request = server.request("tools/call").await;
        assert_eq!(request["params"]["name"], "read_file");
        assert_eq!(request["params"]["arguments"]["path"], "README.md");
        server.respond(request["id"].clone(), text_result("file contents")).await;
    };
    let (result, ()) = tokio::join!(client_operation, server_operation);
    let result = result.unwrap();
    assert_eq!(result.text(), "file contents");
    assert_eq!(result.structured_content, Some(json!({ "ok": true })));
    assert!(!result.is_error);
    client.shutdown().await;
    assert!(client.is_closed());
}

#[tokio::test]
async fn concurrent_requests_are_routed_when_responses_arrive_out_of_order() {
    let (client, mut server) = connected(test_config()).await;
    let client_operation = async {
        tokio::join!(
            client.call_tool("first", json!({}), CancellationToken::new()),
            client.call_tool("second", json!({}), CancellationToken::new())
        )
    };
    let server_operation = async {
        let one = server.request("tools/call").await;
        let two = server.request("tools/call").await;
        assert_ne!(one["id"], two["id"]);
        server.respond(two["id"].clone(), text_result("second response")).await;
        server.respond(one["id"].clone(), text_result("first response")).await;
        (one, two)
    };
    let ((first, second), (one, two)) = tokio::join!(client_operation, server_operation);
    let expected = |request: Value| {
        if request["params"]["name"] == "first" { "first response" } else { "second response" }
    };
    assert_eq!(first.unwrap().text(), expected(one));
    assert_eq!(second.unwrap().text(), expected(two));
}

#[tokio::test]
async fn timeout_cancels_the_request_and_ignores_its_late_response() {
    let config = McpConfig { request_timeout: Duration::from_millis(100), ..test_config() };
    let (client, mut server) = connected(config).await;

    let client_operation = client.call_tool("slow", json!({}), CancellationToken::new());
    let server_operation = async {
        let request = server.request("tools/call").await;
        let cancelled = server.request("notifications/cancelled").await;
        assert_eq!(cancelled["params"]["requestId"], request["id"]);
        assert_eq!(cancelled["params"]["reason"], "request timed out");
        request
    };
    let (result, request) = tokio::join!(client_operation, server_operation);
    assert!(
        matches!(result, Err(McpError::Timeout(duration)) if duration == Duration::from_millis(100))
    );

    let client_operation = client.call_tool("fast", json!({}), CancellationToken::new());
    let server_operation = async {
        let next = server.request("tools/call").await;
        assert_ne!(next["id"], request["id"]);
        server.respond(request["id"].clone(), text_result("too late")).await;
        server.respond(next["id"].clone(), text_result("on time")).await;
    };
    let (result, ()) = tokio::join!(client_operation, server_operation);
    assert_eq!(result.unwrap().text(), "on time");
}

#[tokio::test]
async fn caller_cancellation_sends_the_json_rpc_cancellation_notification() {
    let (client, mut server) = connected(test_config()).await;
    let cancellation = CancellationToken::new();
    let server_cancellation = cancellation.clone();
    let client_operation = client.call_tool("wait", json!({}), cancellation);
    let server_operation = async {
        let request = server.request("tools/call").await;
        server_cancellation.cancel();
        let cancelled = server.request("notifications/cancelled").await;
        assert_eq!(cancelled["params"]["requestId"], request["id"]);
        assert_eq!(cancelled["params"]["reason"], "client cancelled the request");
    };
    let (result, ()) = tokio::join!(client_operation, server_operation);
    assert_eq!(result, Err(McpError::Cancelled));
}

#[tokio::test]
async fn oversized_incoming_message_fails_the_pending_request() {
    let config = McpConfig { max_message_bytes: 768, ..test_config() };
    let (client, mut server) = connected(config).await;
    let client_operation = client.call_tool("large", json!({}), CancellationToken::new());
    let server_operation = async {
        let request = server.request("tools/call").await;
        server.respond(request["id"].clone(), text_result(&"x".repeat(2_048))).await;
    };
    let (result, ()) = tokio::join!(client_operation, server_operation);
    assert!(matches!(result, Err(McpError::MessageTooLarge { max: 768, .. })));
}

#[tokio::test]
async fn oversized_outgoing_message_does_not_poison_the_connection() {
    let config = McpConfig { max_message_bytes: 768, ..test_config() };
    let (client, mut server) = connected(config).await;
    let result = client
        .call_tool("large", json!({ "value": "x".repeat(2_048) }), CancellationToken::new())
        .await;
    assert!(matches!(result, Err(McpError::MessageTooLarge { max: 768, .. })));

    let client_operation = client.call_tool("small", json!({}), CancellationToken::new());
    let server_operation = async {
        let request = server.request("tools/call").await;
        server.respond(request["id"].clone(), text_result("small result")).await;
    };
    let (result, ()) = tokio::join!(client_operation, server_operation);
    assert_eq!(result.unwrap().text(), "small result");
}

#[tokio::test]
async fn server_ping_is_answered_while_a_client_request_is_pending() {
    let (client, mut server) = connected(test_config()).await;
    let client_operation = client.call_tool("work", json!({}), CancellationToken::new());
    let server_operation = async {
        let request = server.request("tools/call").await;
        server.send(json!({ "jsonrpc": "2.0", "id": "ping-1", "method": "ping" })).await;
        let pong = server.read().await;
        assert_eq!(pong["id"], "ping-1");
        assert_eq!(pong["result"], json!({}));
        server.respond(request["id"].clone(), text_result("done")).await;
    };
    let (result, ()) = tokio::join!(client_operation, server_operation);
    assert_eq!(result.unwrap().text(), "done");
}

#[tokio::test]
async fn pagination_limits_and_rpc_errors_are_reported() {
    let config = McpConfig { max_list_pages: 1, ..test_config() };
    let (client, mut server) = connected(config).await;
    let client_operation = client.list_tools(CancellationToken::new());
    let server_operation = async {
        let request = server.request("tools/list").await;
        server
            .respond(
                request["id"].clone(),
                json!({ "tools": [tool("one")], "nextCursor": "again" }),
            )
            .await;
    };
    let (result, ()) = tokio::join!(client_operation, server_operation);
    assert!(matches!(result, Err(McpError::Protocol(message)) if message.contains("page limit")));

    let client_operation = client.call_tool("failure", json!({}), CancellationToken::new());
    let server_operation = async {
        let request = server.request("tools/call").await;
        server
            .send(json!({
                "jsonrpc": "2.0",
                "id": request["id"],
                "error": { "code": -32000, "message": "tool exploded", "data": { "retry": false } }
            }))
            .await;
    };
    let (result, ()) = tokio::join!(client_operation, server_operation);
    assert!(matches!(
        result,
        Err(McpError::Rpc { code: -32000, message, .. }) if message == "tool exploded"
    ));
}
