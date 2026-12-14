use std::time::Duration;

use harness_mcp::{McpClient, McpConfig, McpError, McpTool};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader},
    time,
};
use tokio_util::sync::CancellationToken;

struct FakeServer<S> {
    reader: BufReader<tokio::io::ReadHalf<S>>,
    writer: tokio::io::WriteHalf<S>,
}

impl<S> FakeServer<S>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    fn new(stream: S) -> Self {
        let (reader, writer) = tokio::io::split(stream);
        Self { reader: BufReader::new(reader), writer }
    }

    async fn handshake(&mut self) {
        let request = self.read().await;
        assert_eq!(request["method"], "initialize");
        assert_eq!(request["params"]["protocolVersion"], "2025-06-18");
        assert_eq!(request["params"]["clientInfo"]["name"], "harness");
        assert!(request["params"]["capabilities"].is_object());
        self.respond(
            request["id"].clone(),
            json!({
                "protocolVersion": "2025-06-18",
                "capabilities": { "tools": { "listChanged": true } },
                "serverInfo": { "name": "fake-server", "version": "1.2.3" },
                "instructions": "Use the fake tools carefully."
            }),
        )
        .await;
        let initialized = self.read().await;
        assert_eq!(initialized["method"], "notifications/initialized");
        assert!(initialized.get("id").is_none());
    }

    async fn read(&mut self) -> Value {
        let mut bytes = Vec::new();
        let read = time::timeout(Duration::from_secs(2), self.reader.read_until(b'\n', &mut bytes))
            .await
            .expect("fake server timed out waiting for client")
            .unwrap();
        assert_ne!(read, 0, "client closed its request stream");
        serde_json::from_slice(&bytes).unwrap()
    }

    async fn request(&mut self, method: &str) -> Value {
        let request = self.read().await;
        assert_eq!(request["jsonrpc"], "2.0");
        assert_eq!(request["method"], method);
        request
    }

    async fn respond(&mut self, id: Value, result: Value) {
        self.send(json!({ "jsonrpc": "2.0", "id": id, "result": result })).await;
    }

    async fn send(&mut self, message: Value) {
        let bytes = serde_json::to_vec(&message).unwrap();
        self.writer.write_all(&bytes).await.unwrap();
        self.writer.write_all(b"\n").await.unwrap();
        self.writer.flush().await.unwrap();
    }
}

fn test_config() -> McpConfig {
    McpConfig { request_timeout: Duration::from_secs(2), ..McpConfig::default() }
}

async fn connected(config: McpConfig) -> (McpClient, FakeServer<tokio::io::DuplexStream>) {
    let (client_stream, server_stream) = tokio::io::duplex(16 * 1024);
    let (client_reader, client_writer) = tokio::io::split(client_stream);
    let mut server = FakeServer::new(server_stream);
    let client = tokio::spawn(McpClient::connect(client_reader, client_writer, config));
    server.handshake().await;
    let client = client.await.unwrap().unwrap();
    (client, server)
}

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

fn text_result(text: &str) -> Value {
    json!({
        "content": [{ "type": "text", "text": text }],
        "structuredContent": { "ok": true },
        "isError": false
    })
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
