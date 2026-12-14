//! Hostile and broken servers: nothing here may hang, and nothing may buffer without bound.

mod common;

use std::time::Duration;

use common::{connected, test_config, text_result};
use harness_mcp::{McpConfig, McpError};
use serde_json::json;
use tokio::{sync::broadcast::error::RecvError, time};
use tokio_util::sync::CancellationToken;

fn token() -> CancellationToken {
    CancellationToken::new()
}

#[tokio::test]
async fn malformed_messages_are_skipped_and_counted() {
    let (client, mut server) = connected(test_config()).await;
    let client_operation = client.call_tool("work", json!({}), token());
    let server_operation = async {
        let request = server.request("tools/call").await;
        // Typical stdout pollution and assorted protocol violations, none of which may end the
        // session or be mistaken for the answer.
        server.send_raw(b"Server listening on stdio...").await;
        server.send_raw(b"{ \"jsonrpc\": \"2.0\", \"id\": ").await;
        server.send_raw(b"").await;
        server.send_raw(b"   ").await;
        server.send_raw(b"[1, \"two\", null]").await;
        server.send_raw(b"\"just a string\"").await;
        server.send_raw(&[0xff, 0xfe, 0x00, b'{']).await;
        server.send(json!({ "id": request["id"], "result": {} })).await;
        server.send(json!({ "jsonrpc": "1.0", "id": request["id"], "result": {} })).await;
        server.send(json!({ "jsonrpc": "2.0", "method": 42 })).await;
        server.send(json!({ "jsonrpc": "2.0", "id": "not-ours", "result": {} })).await;
        server.send(json!({ "jsonrpc": "2.0", "id": null, "error": { "code": -32700, "message": "x" } })).await;
        server.send(json!({ "jsonrpc": "2.0", "id": { "nested": 1 }, "method": "ping" })).await;
        server.respond(request["id"].clone(), text_result("survived")).await;
    };
    let (result, ()) = tokio::join!(client_operation, server_operation);
    assert_eq!(result.unwrap().text(), "survived");
    assert_eq!(client.malformed_message_count(), 13);
    assert!(!client.is_closed());
}

#[tokio::test]
async fn a_structurally_invalid_response_fails_only_its_own_request() {
    let (client, mut server) = connected(test_config()).await;
    let client_operation = async {
        tokio::join!(
            client.call_tool("both", json!({}), token()),
            client.call_tool("neither", json!({}), token()),
            client.call_tool("bad-error", json!({}), token()),
            client.call_tool("bad-result", json!({}), token()),
            client.call_tool("fine", json!({}), token())
        )
    };
    let server_operation = async {
        for _ in 0..5 {
            let request = server.request("tools/call").await;
            let id = request["id"].clone();
            let message = match request["params"]["name"].as_str().unwrap() {
                "both" => json!({
                    "jsonrpc": "2.0", "id": id, "result": {}, "error": { "code": 1, "message": "x" }
                }),
                "neither" => json!({ "jsonrpc": "2.0", "id": id }),
                "bad-error" => json!({ "jsonrpc": "2.0", "id": id, "error": "boom" }),
                "bad-result" => {
                    json!({ "jsonrpc": "2.0", "id": id, "result": { "content": "text" } })
                }
                _ => json!({ "jsonrpc": "2.0", "id": id, "result": text_result("ok") }),
            };
            server.send(message).await;
        }
    };
    let ((both, neither, bad_error, bad_result, fine), ()) =
        tokio::join!(client_operation, server_operation);
    assert!(matches!(both, Err(McpError::Protocol(m)) if m.contains("exactly one")));
    assert!(matches!(neither, Err(McpError::Protocol(m)) if m.contains("exactly one")));
    assert!(
        matches!(bad_error, Err(McpError::Protocol(m)) if m.contains("invalid JSON-RPC error"))
    );
    assert!(matches!(bad_result, Err(McpError::Protocol(m)) if m.contains("tools/call")));
    assert_eq!(fine.unwrap().text(), "ok");
    assert_eq!(client.malformed_message_count(), 0);
}

#[tokio::test]
async fn duplicate_response_ids_resolve_a_request_exactly_once() {
    let (client, mut server) = connected(test_config()).await;
    let client_operation = client.call_tool("first", json!({}), token());
    let server_operation = async {
        let request = server.request("tools/call").await;
        server.respond(request["id"].clone(), text_result("original")).await;
        server.respond(request["id"].clone(), text_result("duplicate")).await;
        server
            .send(json!({
                "jsonrpc": "2.0", "id": request["id"], "error": { "code": -1, "message": "dup" }
            }))
            .await;
        request
    };
    let (result, first) = tokio::join!(client_operation, server_operation);
    assert_eq!(result.unwrap().text(), "original");

    // Replaying an old ID must not answer a newer request.
    let client_operation = client.call_tool("second", json!({}), token());
    let server_operation = async {
        let request = server.request("tools/call").await;
        assert_ne!(request["id"], first["id"]);
        server.respond(first["id"].clone(), text_result("stale")).await;
        server.respond(request["id"].clone(), text_result("current")).await;
    };
    let (result, ()) = tokio::join!(client_operation, server_operation);
    assert_eq!(result.unwrap().text(), "current");
}

#[tokio::test]
async fn a_server_crash_mid_call_fails_every_request_promptly() {
    let config = McpConfig { request_timeout: Duration::from_secs(30), ..test_config() };
    let (client, mut server) = connected(config).await;
    let client_operation = async {
        tokio::join!(
            client.call_tool("one", json!({}), token()),
            client.call_tool("two", json!({}), token())
        )
    };
    let server_operation = async {
        server.request("tools/call").await;
        server.request("tools/call").await;
        drop(server);
    };
    let ((one, two), ()) =
        time::timeout(common::WAIT, async { tokio::join!(client_operation, server_operation) })
            .await
            .expect("requests must fail as soon as the server disappears, not after their timeout");
    let closed = McpError::Closed("server closed its output stream".into());
    assert_eq!(one.unwrap_err(), closed);
    assert_eq!(two.unwrap_err(), closed);

    time::timeout(common::WAIT, client.closed()).await.unwrap();
    assert_eq!(client.close_reason(), Some(closed.clone()));
    // Later requests fail immediately rather than waiting for a timeout.
    let started = time::Instant::now();
    assert_eq!(client.ping(token()).await.unwrap_err(), closed);
    assert_eq!(client.list_tools(token()).await.unwrap_err(), closed);
    assert!(started.elapsed() < Duration::from_secs(1));
}

#[tokio::test]
async fn a_response_cut_off_mid_line_closes_the_connection() {
    let (client, mut server) = connected(test_config()).await;
    let client_operation = client.call_tool("work", json!({}), token());
    let server_operation = async {
        let request = server.request("tools/call").await;
        let partial =
            format!("{{\"jsonrpc\":\"2.0\",\"id\":{},\"result\":{{\"content\":[", request["id"]);
        // No trailing newline: the stream ends in the middle of the message.
        server.send_partial(partial.as_bytes()).await;
        drop(server);
    };
    let (result, ()) = tokio::join!(client_operation, server_operation);
    assert!(matches!(result, Err(McpError::Protocol(m)) if m.contains("truncated")));
}

#[tokio::test]
async fn a_slow_server_times_out_without_blocking_other_requests() {
    let config = McpConfig { request_timeout: Duration::from_millis(100), ..test_config() };
    let (client, mut server) = connected(config).await;
    let client_operation = async {
        tokio::join!(
            client.call_tool("slow", json!({}), token()),
            client.call_tool("fast", json!({}), token())
        )
    };
    let server_operation = async {
        let mut slow_id = None;
        for _ in 0..2 {
            let request = server.request("tools/call").await;
            if request["params"]["name"] == "fast" {
                server.respond(request["id"].clone(), text_result("quick")).await;
            } else {
                slow_id = Some(request["id"].clone());
            }
        }
        let cancelled = server.request("notifications/cancelled").await;
        assert_eq!(Some(cancelled["params"]["requestId"].clone()), slow_id);
    };
    let ((slow, fast), ()) = tokio::join!(client_operation, server_operation);
    assert_eq!(slow.unwrap_err(), McpError::Timeout(Duration::from_millis(100)));
    assert_eq!(fast.unwrap().text(), "quick");
}

#[tokio::test]
async fn a_notification_flood_is_bounded_and_does_not_starve_responses() {
    const FLOOD: usize = 20_000;
    let config = McpConfig { notification_capacity: 16, ..test_config() };
    let (client, mut server) = connected(config).await;
    // A subscriber that never reads while the flood is in progress.
    let mut idle_subscriber = client.subscribe_notifications();

    let client_operation = client.call_tool("work", json!({}), token());
    let server_operation = async {
        let request = server.request("tools/call").await;
        let padding = "x".repeat(256);
        for index in 0..FLOOD {
            server
                .notify(
                    "notifications/message",
                    json!({ "level": "debug", "data": padding, "n": index }),
                )
                .await;
        }
        server.respond(request["id"].clone(), text_result("still answered")).await;
    };
    let (result, ()) = time::timeout(Duration::from_secs(30), async {
        tokio::join!(client_operation, server_operation)
    })
    .await
    .expect("a notification flood must not stall the connection");
    assert_eq!(result.unwrap().text(), "still answered");

    // The idle subscriber lost the overflow instead of the client buffering 20 000 messages.
    let skipped = match idle_subscriber.recv().await {
        Err(RecvError::Lagged(skipped)) => skipped,
        other => panic!("expected the idle subscriber to have lagged, got {other:?}"),
    };
    assert_eq!(skipped, (FLOOD - 16) as u64);
    let mut retained = 0;
    while idle_subscriber.try_recv().is_ok() {
        retained += 1;
    }
    assert_eq!(retained, 16);
}

#[tokio::test]
async fn a_flood_of_server_requests_cannot_deadlock_the_client() {
    const FLOOD: usize = 5_000;
    let config = McpConfig { outbound_queue_capacity: 4, ..test_config() };
    let (client, mut server) = connected(config).await;
    let client_operation = client.call_tool("work", json!({}), token());
    let server_operation = async {
        let request = server.request("tools/call").await;
        // Far more pings than the pipe and the outbound queue can hold answers for, sent without
        // reading a single reply. A client that waited to queue each answer would stop reading
        // here and both sides would block forever.
        for index in 0..FLOOD {
            server
                .send(json!({ "jsonrpc": "2.0", "id": format!("p{index}"), "method": "ping" }))
                .await;
        }
        server
            .send(json!({ "jsonrpc": "2.0", "id": "last", "method": "sampling/createMessage" }))
            .await;
        server.respond(request["id"].clone(), text_result("answered")).await;
        // Whatever replies made it through are well-formed.
        let reply = server.read().await;
        assert!(reply["id"].as_str().unwrap().starts_with('p'));
        assert_eq!(reply["result"], json!({}));
    };
    let (result, ()) = time::timeout(Duration::from_secs(30), async {
        tokio::join!(client_operation, server_operation)
    })
    .await
    .expect("a flood of server requests must not deadlock the connection");
    assert_eq!(result.unwrap().text(), "answered");
}

#[tokio::test]
async fn unsupported_server_requests_get_a_method_not_found_error() {
    let (client, mut server) = connected(test_config()).await;
    server.send(json!({ "jsonrpc": "2.0", "id": 7, "method": "roots/list" })).await;
    let reply = server.read().await;
    assert_eq!(reply["id"], 7);
    assert_eq!(reply["error"]["code"], -32601);
    assert!(reply["error"]["message"].as_str().unwrap().contains("roots/list"));
    drop(client);
}

#[tokio::test]
async fn an_endless_line_is_rejected_at_the_size_limit() {
    let config = McpConfig { max_message_bytes: 4096, ..test_config() };
    let (client, mut server) = connected(config).await;
    let client_operation = client.call_tool("work", json!({}), token());
    let server_operation = async {
        server.request("tools/call").await;
        // 1 MiB with no newline; the client must give up after 4 KiB, not buffer it all.
        let chunk = [b'a'; 1024];
        for _ in 0..1024 {
            if !server.try_send_partial(&chunk).await {
                break;
            }
        }
    };
    let (result, ()) =
        time::timeout(common::WAIT, async { tokio::join!(client_operation, server_operation) })
            .await
            .expect("an oversized line must fail fast");
    assert!(matches!(
        result,
        Err(McpError::MessageTooLarge { max: 4096, size }) if size <= 4096 + 16 * 1024
    ));
    assert!(client.is_closed());
}
