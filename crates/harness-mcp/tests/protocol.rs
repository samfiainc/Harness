//! Protocol coverage beyond tools: resources, prompts, logging, progress, negotiation.

mod common;

use std::{collections::BTreeMap, time::Duration};

use common::{FakeServer, connected, test_config, text_result};
use harness_mcp::{
    LoggingLevel, McpClient, McpConfig, McpError, RequestOptions, ServerNotification,
};
use serde_json::json;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

fn token() -> CancellationToken {
    CancellationToken::new()
}

#[tokio::test]
async fn capabilities_are_reported_from_initialization() {
    let (client, _server) = connected(test_config()).await;
    assert!(client.supports_tools());
    assert!(client.supports_resources());
    assert!(client.supports_prompts());
    assert!(client.supports_logging());
    assert_eq!(client.protocol_version(), "2025-06-18");
    assert_eq!(
        client.initialization().instructions.as_deref(),
        Some("Use the fake tools carefully.")
    );
    assert_eq!(client.stderr(), None);
    assert!(!client.is_closed());
    assert_eq!(client.close_reason(), None);
}

#[tokio::test]
async fn resources_are_listed_across_pages_and_read() {
    let (client, mut server) = connected(test_config()).await;
    let server_operation = async {
        let first = server.request("resources/list").await;
        server
            .respond(
                first["id"].clone(),
                json!({
                    "resources": [{ "uri": "file:///a", "name": "a", "mimeType": "text/plain" }],
                    "nextCursor": "next"
                }),
            )
            .await;
        let second = server.request("resources/list").await;
        assert_eq!(second["params"]["cursor"], "next");
        // An empty cursor means the listing is complete.
        server
            .respond(
                second["id"].clone(),
                json!({ "resources": [{ "uri": "file:///b", "name": "b" }], "nextCursor": "" }),
            )
            .await;

        let templates = server.request("resources/templates/list").await;
        server
            .respond(
                templates["id"].clone(),
                json!({ "resourceTemplates": [{ "uriTemplate": "db://{table}", "name": "table" }] }),
            )
            .await;

        let read = server.request("resources/read").await;
        assert_eq!(read["params"], json!({ "uri": "file:///a" }));
        server
            .respond(
                read["id"].clone(),
                json!({ "contents": [
                    { "uri": "file:///a", "mimeType": "text/plain", "text": "alpha" },
                    { "uri": "file:///a.png", "mimeType": "image/png", "blob": "AAAA" }
                ] }),
            )
            .await;
    };
    let client_operation = async {
        let resources = client.list_resources(token()).await.unwrap();
        let templates = client.list_resource_templates(token()).await.unwrap();
        let contents = client.read_resource("file:///a", token()).await.unwrap();
        (resources, templates, contents)
    };
    let ((resources, templates, contents), ()) = tokio::join!(client_operation, server_operation);
    assert_eq!(
        resources.iter().map(|resource| resource.uri.as_str()).collect::<Vec<_>>(),
        ["file:///a", "file:///b"]
    );
    assert_eq!(resources[0].mime_type.as_deref(), Some("text/plain"));
    assert_eq!(templates[0].uri_template, "db://{table}");
    assert_eq!(contents.contents[0].text.as_deref(), Some("alpha"));
    assert_eq!(contents.contents[1].blob.as_deref(), Some("AAAA"));
}

#[tokio::test]
async fn prompts_are_listed_and_rendered_with_arguments() {
    let (client, mut server) = connected(test_config()).await;
    let server_operation = async {
        let list = server.request("prompts/list").await;
        server
            .respond(
                list["id"].clone(),
                json!({ "prompts": [{
                    "name": "review",
                    "description": "Review a diff",
                    "arguments": [{ "name": "diff", "required": true }]
                }] }),
            )
            .await;
        let get = server.request("prompts/get").await;
        assert_eq!(get["params"], json!({ "name": "review", "arguments": { "diff": "+1 -1" } }));
        server
            .respond(
                get["id"].clone(),
                json!({
                    "description": "Review a diff",
                    "messages": [
                        { "role": "user", "content": { "type": "text", "text": "Review: +1 -1" } }
                    ]
                }),
            )
            .await;
    };
    let client_operation = async {
        let prompts = client.list_prompts(token()).await.unwrap();
        let arguments = BTreeMap::from([("diff".to_owned(), "+1 -1".to_owned())]);
        let rendered = client.get_prompt("review", &arguments, token()).await.unwrap();
        (prompts, rendered)
    };
    let ((prompts, rendered), ()) = tokio::join!(client_operation, server_operation);
    assert_eq!(prompts[0].name, "review");
    assert!(prompts[0].arguments[0].required);
    assert_eq!(rendered.messages[0].role, "user");
    assert_eq!(rendered.messages[0].content["text"], "Review: +1 -1");
}

#[tokio::test]
async fn listing_limits_and_malformed_pages_are_reported() {
    let config = McpConfig { max_list_items: 2, ..test_config() };
    let (client, mut server) = connected(config).await;
    let server_operation = async {
        let request = server.request("resources/list").await;
        let resources: Vec<_> =
            (0..3).map(|index| json!({ "uri": format!("x://{index}"), "name": "x" })).collect();
        server.respond(request["id"].clone(), json!({ "resources": resources })).await;

        let request = server.request("prompts/list").await;
        server.respond(request["id"].clone(), json!({ "prompts": "nope" })).await;

        let request = server.request("prompts/list").await;
        server
            .respond(request["id"].clone(), json!({ "prompts": [{ "title": "nameless" }] }))
            .await;

        let first = server.request("resources/list").await;
        server.respond(first["id"].clone(), json!({ "resources": [], "nextCursor": "loop" })).await;
        let second = server.request("resources/list").await;
        server
            .respond(second["id"].clone(), json!({ "resources": [], "nextCursor": "loop" }))
            .await;
    };
    let client_operation = async {
        let too_many = client.list_resources(token()).await.unwrap_err();
        let not_an_array = client.list_prompts(token()).await.unwrap_err();
        let invalid_item = client.list_prompts(token()).await.unwrap_err();
        let cyclic = client.list_resources(token()).await.unwrap_err();
        (too_many, not_an_array, invalid_item, cyclic)
    };
    let ((too_many, not_an_array, invalid_item, cyclic), ()) =
        tokio::join!(client_operation, server_operation);
    assert!(matches!(too_many, McpError::Protocol(m) if m.contains("2-item limit")));
    assert!(matches!(not_an_array, McpError::Protocol(m) if m.contains("must be an array")));
    assert!(matches!(invalid_item, McpError::Protocol(m) if m.contains("name")));
    assert!(matches!(cyclic, McpError::Protocol(m) if m.contains("repeated pagination cursor")));
}

#[tokio::test]
async fn ping_and_log_level_requests_are_sent_and_log_notifications_delivered() {
    let (client, mut server) = connected(test_config()).await;
    let mut notifications = client.subscribe_notifications();
    let server_operation = async {
        let ping = server.request("ping").await;
        assert!(ping.get("params").is_none(), "ping carries no params: {ping}");
        server.respond(ping["id"].clone(), json!({})).await;

        let level = server.request("logging/setLevel").await;
        assert_eq!(level["params"], json!({ "level": "warning" }));
        server.respond(level["id"].clone(), json!({})).await;
        server
            .notify(
                "notifications/message",
                json!({ "level": "error", "logger": "db", "data": { "detail": "disk full" } }),
            )
            .await;
    };
    let client_operation = async {
        client.ping(token()).await.unwrap();
        client.set_log_level(LoggingLevel::Warning, token()).await.unwrap();
    };
    tokio::join!(client_operation, server_operation);
    let notification = notifications.recv().await.unwrap();
    assert_eq!(notification.method, ServerNotification::LOG_MESSAGE);
    let message = notification.as_log_message().unwrap();
    assert_eq!(message.level, LoggingLevel::Error);
    assert_eq!(message.logger.as_deref(), Some("db"));
    assert_eq!(message.data["detail"], "disk full");
}

#[tokio::test]
async fn progress_updates_reach_the_request_that_asked_for_them() {
    let (client, mut server) = connected(test_config()).await;
    let mut notifications = client.subscribe_notifications();
    let (progress, mut updates) = mpsc::channel(8);
    let options = RequestOptions::default().with_progress(progress);
    let client_operation = client.call_tool_with("work", json!({ "n": 1 }), options);
    let server_operation = async {
        let request = server.request("tools/call").await;
        let token = request["params"]["_meta"]["progressToken"].clone();
        assert_eq!(token, request["id"], "the request ID doubles as the progress token");
        assert_eq!(request["params"]["arguments"], json!({ "n": 1 }));
        for step in 1..=2 {
            server
                .notify(
                    "notifications/progress",
                    json!({ "progressToken": token, "progress": step, "total": 2, "message": "working" }),
                )
                .await;
        }
        // Progress for a token nobody registered is an ordinary notification.
        server
            .notify("notifications/progress", json!({ "progressToken": 999_999, "progress": 1 }))
            .await;
        server.respond(request["id"].clone(), text_result("done")).await;
        token
    };
    let (result, token) = tokio::join!(client_operation, server_operation);
    assert_eq!(result.unwrap().text(), "done");
    let first = updates.recv().await.unwrap();
    let second = updates.recv().await.unwrap();
    assert_eq!((first.progress, first.total), (1.0, Some(2.0)));
    assert_eq!(second.progress, 2.0);
    assert_eq!(second.message.as_deref(), Some("working"));
    // The sink is released with the request, so the channel closes.
    assert!(updates.recv().await.is_none());

    let stray = notifications.recv().await.unwrap();
    assert_eq!(stray.method, ServerNotification::PROGRESS);
    assert_eq!(stray.params["progressToken"], 999_999);

    // A late update for the finished request is no longer routed to the dropped sink.
    server.notify("notifications/progress", json!({ "progressToken": token, "progress": 3 })).await;
    let late = notifications.recv().await.unwrap();
    assert_eq!(late.params["progress"], 3);
}

#[tokio::test]
async fn a_full_progress_channel_never_delays_the_response() {
    let (client, mut server) = connected(test_config()).await;
    let (progress, mut updates) = mpsc::channel(1);
    let options = RequestOptions::default().with_progress(progress);
    let client_operation = client.call_tool_with("work", json!({}), options);
    let server_operation = async {
        let request = server.request("tools/call").await;
        for step in 0..500 {
            server
                .notify(
                    "notifications/progress",
                    json!({ "progressToken": request["id"], "progress": step }),
                )
                .await;
        }
        server.respond(request["id"].clone(), text_result("done")).await;
    };
    let (result, ()) = tokio::join!(client_operation, server_operation);
    assert_eq!(result.unwrap().text(), "done");
    assert_eq!(updates.recv().await.unwrap().progress, 0.0);
    assert!(updates.recv().await.is_none(), "only one update fits; the rest were dropped");
}

#[tokio::test]
async fn per_request_timeout_overrides_the_connection_default() {
    let config = McpConfig { request_timeout: Duration::from_secs(30), ..test_config() };
    let (client, mut server) = connected(config).await;
    let short = Duration::from_millis(50);
    let options = RequestOptions::default().with_timeout(short);
    let client_operation = client.call_tool_with("slow", json!({}), options);
    let server_operation = async {
        let request = server.request("tools/call").await;
        let cancelled = server.request("notifications/cancelled").await;
        assert_eq!(cancelled["params"]["requestId"], request["id"]);
        assert_eq!(cancelled["params"]["reason"], "request timed out");
    };
    let (result, ()) = tokio::join!(client_operation, server_operation);
    assert_eq!(result.unwrap_err(), McpError::Timeout(short));
}

#[tokio::test]
async fn dropping_a_request_future_cancels_it_on_the_server() {
    let (client, mut server) = connected(test_config()).await;
    let request = {
        let call = client.call_tool("abandoned", json!({}), token());
        tokio::pin!(call);
        tokio::select! {
            _ = &mut call => panic!("the server never answers this call"),
            request = server.request("tools/call") => request,
        }
        // `call` is dropped here, as a tool registry does when its own deadline fires.
    };
    let cancelled = server.request("notifications/cancelled").await;
    assert_eq!(cancelled["params"]["requestId"], request["id"]);
    assert_eq!(cancelled["params"]["reason"], "request abandoned by the client");

    // The late response is ignored and the connection keeps working.
    server.respond(request["id"].clone(), text_result("too late")).await;
    let client_operation = client.call_tool("next", json!({}), token());
    let server_operation = async {
        let next = server.request("tools/call").await;
        server.respond(next["id"].clone(), text_result("fresh")).await;
    };
    let (result, ()) = tokio::join!(client_operation, server_operation);
    assert_eq!(result.unwrap().text(), "fresh");
}

#[tokio::test]
async fn an_already_cancelled_token_sends_nothing() {
    let (client, mut server) = connected(test_config()).await;
    let cancelled = token();
    cancelled.cancel();
    assert_eq!(
        client.call_tool("never", json!({}), cancelled).await.unwrap_err(),
        McpError::Cancelled
    );
    let client_operation = client.ping(token());
    let server_operation = async {
        // The very next message is the ping: no tools/call and no cancellation were sent.
        let ping = server.request("ping").await;
        server.respond(ping["id"].clone(), json!({})).await;
    };
    let (result, ()) = tokio::join!(client_operation, server_operation);
    result.unwrap();
}

async fn connect_with_version(version: &str) -> Result<McpClient, McpError> {
    let (client_stream, server_stream) = tokio::io::duplex(16 * 1024);
    let (reader, writer) = tokio::io::split(client_stream);
    let mut server = FakeServer::new(server_stream);
    let client = tokio::spawn(McpClient::connect(reader, writer, test_config()));
    server
        .handshake_with(json!({
            "protocolVersion": version,
            "capabilities": {},
            "serverInfo": { "name": "old", "version": "0" }
        }))
        .await;
    let result = client.await.unwrap();
    if result.is_ok() {
        assert_eq!(server.read().await["method"], "notifications/initialized");
    }
    result
}

#[tokio::test]
async fn older_supported_revisions_are_accepted_and_unknown_ones_rejected() {
    for version in ["2024-11-05", "2025-03-26"] {
        let client = connect_with_version(version).await.unwrap();
        assert_eq!(client.protocol_version(), version);
        assert!(!client.supports_tools());
        assert!(!client.supports_resources());
    }
    let error = connect_with_version("1999-01-01").await.err().unwrap();
    assert!(
        matches!(&error, McpError::Protocol(m) if m.contains("1999-01-01") && m.contains("2024-11-05")),
        "{error}"
    );
}

#[tokio::test]
async fn initialization_errors_are_returned_without_hanging() {
    let (client_stream, server_stream) = tokio::io::duplex(16 * 1024);
    let (reader, writer) = tokio::io::split(client_stream);
    let mut server = FakeServer::new(server_stream);
    let client = tokio::spawn(McpClient::connect(reader, writer, test_config()));
    let request = server.read().await;
    server
        .send(json!({
            "jsonrpc": "2.0",
            "id": request["id"],
            "error": { "code": -32603, "message": "not today" }
        }))
        .await;
    let error = client.await.unwrap().err().unwrap();
    assert!(matches!(error, McpError::Rpc { code: -32603, .. }));
    assert!(server.at_end().await, "the client closes the stream after a failed handshake");

    let silent_config = McpConfig { request_timeout: Duration::from_millis(50), ..test_config() };
    let (client_stream, _server_stream) = tokio::io::duplex(16 * 1024);
    let (reader, writer) = tokio::io::split(client_stream);
    let error = McpClient::connect(reader, writer, silent_config).await.err().unwrap();
    assert_eq!(error, McpError::Timeout(Duration::from_millis(50)));
}

#[tokio::test]
async fn null_error_members_and_batched_responses_are_tolerated() {
    let (client, mut server) = connected(test_config()).await;
    let client_operation = async {
        tokio::join!(
            client.call_tool("one", json!({}), token()),
            client.call_tool("two", json!({}), token()),
            client.ping(token())
        )
    };
    let server_operation = async {
        let one = server.request("tools/call").await;
        let two = server.request("tools/call").await;
        let ping = server.request("ping").await;
        server
            .send(json!([
                { "jsonrpc": "2.0", "id": one["id"], "result": text_result("first"), "error": null },
                { "jsonrpc": "2.0", "method": "notifications/tools/list_changed" },
                { "jsonrpc": "2.0", "id": two["id"], "result": text_result("second") }
            ]))
            .await;
        // `null` is a legitimate result value.
        server.send(json!({ "jsonrpc": "2.0", "id": ping["id"], "result": null })).await;
        (one, two)
    };
    let ((first, second, ping), (one, _)) = tokio::join!(client_operation, server_operation);
    let expected =
        if one["params"]["name"] == "one" { ("first", "second") } else { ("second", "first") };
    assert_eq!(first.unwrap().text(), expected.0);
    assert_eq!(second.unwrap().text(), expected.1);
    ping.unwrap();
}

#[tokio::test]
async fn shutdown_fails_outstanding_requests_and_is_idempotent() {
    let (client, mut server) = connected(test_config()).await;
    let outstanding = client.call_tool("pending", json!({}), token());
    let shutdown = async {
        server.request("tools/call").await;
        client.shutdown().await;
    };
    let (result, ()) = tokio::join!(outstanding, shutdown);
    assert_eq!(result.unwrap_err(), McpError::Closed("client shut down".into()));
    client.shutdown().await;
    client.closed().await;
    assert_eq!(client.close_reason(), Some(McpError::Closed("client shut down".into())));
    assert!(matches!(client.ping(token()).await, Err(McpError::Closed(_))));
    assert!(server.at_end().await, "shutdown closes the write half so the server can exit");
}
