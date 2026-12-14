//! `McpToolAdapter` through the Harness `Tool` trait and `ToolRegistry`.

mod common;

use std::{sync::Arc, time::Duration};

use common::{FakeServer, connected, test_config, text_result};
use harness_core::ToolCall;
use harness_mcp::{McpClient, McpTool, McpToolAdapter, namespaced_tool_specs};
use harness_tools::{Tool, ToolContext, ToolError, ToolRegistry, Workspace};
use serde_json::{Value, json};
use tokio::io::DuplexStream;

struct Fixture {
    adapter: McpToolAdapter,
    server: FakeServer<DuplexStream>,
    context: ToolContext,
    _workspace: tempfile::TempDir,
}

fn tool(name: &str, schema: Value) -> McpTool {
    serde_json::from_value(json!({
        "name": name, "description": format!("The {name} tool"), "inputSchema": schema
    }))
    .unwrap()
}

async fn fixture(tool: &McpTool) -> Fixture {
    let (client, server) = connected(test_config()).await;
    let workspace = tempfile::tempdir().unwrap();
    let context = ToolContext::new(Workspace::new(workspace.path()).unwrap());
    let adapter = McpToolAdapter::new("files", tool, Arc::new(client));
    Fixture { adapter, server, context, _workspace: workspace }
}

fn read_tool() -> McpTool {
    tool(
        "read",
        json!({ "type": "object", "properties": { "path": { "type": "string" } }, "required": ["path"] }),
    )
}

#[tokio::test]
async fn spec_is_namespaced_and_passes_the_schema_through() {
    let fixture = fixture(&read_tool()).await;
    let spec = fixture.adapter.spec();
    assert_eq!(spec.name, "mcp__files__read");
    assert_eq!(spec.description, "The read tool");
    assert_eq!(spec.input_schema["required"], json!(["path"]));
    assert_eq!(fixture.adapter.server(), "files");
    assert_eq!(fixture.adapter.remote_name(), "read");

    let odd = fixture_spec(&tool("files.read/v2", Value::Null)).await;
    assert!(odd.name.starts_with("mcp__files__files_read_v2_"), "{}", odd.name);
    assert!(odd.name.len() <= 64);
    assert_eq!(odd.input_schema, json!({ "type": "object" }));
}

async fn fixture_spec(tool: &McpTool) -> harness_core::ToolSpec {
    fixture(tool).await.adapter.spec()
}

#[tokio::test]
async fn successful_calls_return_text_and_structured_output() {
    let mut fixture = fixture(&tool("files.read", json!({ "type": "object" }))).await;
    let call = fixture.adapter.execute(json!({ "path": "a.txt" }), &fixture.context);
    let serve = async {
        let request = fixture.server.request("tools/call").await;
        // The server sees its own name for the tool, not the sanitized one.
        assert_eq!(request["params"]["name"], "files.read");
        assert_eq!(request["params"]["arguments"], json!({ "path": "a.txt" }));
        fixture.server.respond(request["id"].clone(), text_result("contents")).await;
    };
    let (output, ()) = tokio::join!(call, serve);
    let output = output.unwrap();
    assert_eq!(output.output, "contents");
    assert!(!output.truncated);
    assert_eq!(output.structured["server"], "files");
    assert_eq!(output.structured["tool"], "files.read");
    assert_eq!(output.structured["isError"], false);
    assert_eq!(output.structured["structuredContent"], json!({ "ok": true }));
    assert_eq!(output.structured["content"], json!([{ "type": "text", "bytes": 8 }]));
}

#[tokio::test]
async fn missing_arguments_become_an_empty_object_and_other_types_are_rejected() {
    let mut fixture = fixture(&read_tool()).await;
    let call = fixture.adapter.execute(Value::Null, &fixture.context);
    let serve = async {
        let request = fixture.server.request("tools/call").await;
        assert_eq!(request["params"]["arguments"], json!({}));
        fixture.server.respond(request["id"].clone(), text_result("ok")).await;
    };
    let (output, ()) = tokio::join!(call, serve);
    assert_eq!(output.unwrap().output, "ok");

    for invalid in [json!("path"), json!([1]), json!(3)] {
        let error = fixture.adapter.execute(invalid, &fixture.context).await.unwrap_err();
        assert!(
            matches!(&error, ToolError::InvalidArguments { tool, .. } if tool == "mcp__files__read"),
            "{error}"
        );
    }
    // Nothing was sent for the rejected calls: the next message is a fresh request.
    let call = fixture.adapter.execute(json!({}), &fixture.context);
    let serve = async {
        let request = fixture.server.request("tools/call").await;
        fixture.server.respond(request["id"].clone(), text_result("next")).await;
    };
    let (output, ()) = tokio::join!(call, serve);
    assert_eq!(output.unwrap().output, "next");
}

#[tokio::test]
async fn output_is_bounded_by_the_context_limit() {
    let mut fixture = fixture(&read_tool()).await;
    fixture.context.max_output_bytes = 512;
    let call = fixture.adapter.execute(json!({}), &fixture.context);
    let serve = async {
        let request = fixture.server.request("tools/call").await;
        fixture
            .server
            .respond(
                request["id"].clone(),
                json!({
                    "content": [
                        { "type": "text", "text": "line\n".repeat(20_000) },
                        { "type": "image", "data": "A".repeat(50_000), "mimeType": "image/png" }
                    ],
                    "structuredContent": { "rows": "r".repeat(50_000) }
                }),
            )
            .await;
    };
    let (output, ()) = tokio::join!(call, serve);
    let output = output.unwrap();
    assert!(output.truncated);
    assert!(output.output.len() <= 512, "{}", output.output.len());
    assert!(output.output.contains("[output truncated: showing "));
    assert!(output.structured.to_string().len() < 1024, "structured output is bounded too");
    assert_eq!(output.structured["structuredContentOmitted"], true);
}

#[tokio::test]
async fn tool_reported_errors_and_rpc_errors_become_tool_errors() {
    let mut fixture = fixture(&read_tool()).await;
    let serve = async {
        let request = fixture.server.request("tools/call").await;
        fixture
            .server
            .respond(
                request["id"].clone(),
                json!({ "content": [{ "type": "text", "text": "no such file: a.txt" }], "isError": true }),
            )
            .await;
        let request = fixture.server.request("tools/call").await;
        fixture
            .server
            .send(json!({
                "jsonrpc": "2.0", "id": request["id"],
                "error": { "code": -32602, "message": "path must be a string" }
            }))
            .await;
        let request = fixture.server.request("tools/call").await;
        fixture
            .server
            .send(json!({
                "jsonrpc": "2.0", "id": request["id"],
                "error": { "code": -32603, "message": "database unavailable" }
            }))
            .await;
    };
    let calls = async {
        let reported = fixture.adapter.execute(json!({}), &fixture.context).await.unwrap_err();
        let invalid = fixture.adapter.execute(json!({}), &fixture.context).await.unwrap_err();
        let internal = fixture.adapter.execute(json!({}), &fixture.context).await.unwrap_err();
        (reported, invalid, internal)
    };
    let ((reported, invalid, internal), ()) = tokio::join!(calls, serve);
    assert_eq!(reported.to_string(), "I/O failed for mcp__files__read: no such file: a.txt");
    assert_eq!(
        invalid.to_string(),
        "invalid arguments for mcp__files__read: path must be a string"
    );
    assert!(matches!(invalid, ToolError::InvalidArguments { .. }));
    assert!(internal.to_string().contains("JSON-RPC error -32603: database unavailable"));
}

#[tokio::test]
async fn cancellation_is_propagated_to_the_server() {
    let mut fixture = fixture(&read_tool()).await;
    let cancellation = fixture.context.cancellation.clone();
    let call = fixture.adapter.execute(json!({}), &fixture.context);
    let serve = async {
        let request = fixture.server.request("tools/call").await;
        cancellation.cancel();
        let cancelled = fixture.server.request("notifications/cancelled").await;
        assert_eq!(cancelled["params"]["requestId"], request["id"]);
        assert_eq!(cancelled["params"]["reason"], "client cancelled the request");
    };
    let (result, ()) = tokio::join!(call, serve);
    assert!(matches!(result, Err(ToolError::Cancelled)));
}

#[tokio::test]
async fn the_context_timeout_and_the_adapter_timeout_both_apply() {
    let mut fixture = fixture(&read_tool()).await;
    fixture.context.timeout = Duration::from_millis(80);
    let call = fixture.adapter.execute(json!({}), &fixture.context);
    let serve = async {
        fixture.server.request("tools/call").await;
        let cancelled = fixture.server.request("notifications/cancelled").await;
        assert_eq!(cancelled["params"]["reason"], "request timed out");
    };
    let (result, ()) = tokio::join!(call, serve);
    assert!(matches!(result, Err(ToolError::Timeout(1))), "sub-second limits round up");

    fixture.context.timeout = Duration::from_secs(60);
    let adapter = fixture.adapter.with_timeout(Duration::from_millis(80));
    let started = std::time::Instant::now();
    let call = adapter.execute(json!({}), &fixture.context);
    let serve = async {
        fixture.server.request("tools/call").await;
        fixture.server.request("notifications/cancelled").await;
    };
    let (result, ()) = tokio::join!(call, serve);
    assert!(matches!(result, Err(ToolError::Timeout(1))));
    assert!(started.elapsed() < Duration::from_secs(5));
}

#[tokio::test]
async fn a_closed_connection_is_reported_as_a_failure() {
    let fixture = fixture(&read_tool()).await;
    drop(fixture.server);
    let error = fixture.adapter.execute(json!({}), &fixture.context).await.unwrap_err();
    assert!(error.to_string().contains("MCP connection closed"), "{error}");
}

#[tokio::test]
async fn adapters_work_through_the_tool_registry() {
    let (client, mut server) = connected(test_config()).await;
    let client: Arc<McpClient> = Arc::new(client);
    let tools =
        [tool("a.b", json!({ "type": "object" })), tool("a_b", json!({ "type": "object" }))];
    let mut registry = ToolRegistry::new();
    let mut names = Vec::new();
    for namespaced in namespaced_tool_specs("srv", &tools).unwrap() {
        names.push(namespaced.spec.name.clone());
        registry
            .register(McpToolAdapter::from_namespaced("srv", namespaced, client.clone()))
            .unwrap();
    }
    assert_eq!(names.len(), 2);
    assert_ne!(names[0], names[1], "sanitization collisions are resolved before registration");
    assert!(registry.specs().iter().all(|spec| spec.name.len() <= 64));

    let workspace = tempfile::tempdir().unwrap();
    let mut context = ToolContext::new(Workspace::new(workspace.path()).unwrap());
    let execution =
        registry.execute(ToolCall::new(names[0].clone(), json!({ "q": 1 })), context.clone());
    let serve = async {
        let request = server.request("tools/call").await;
        assert_eq!(request["params"]["name"], "a.b");
        server.respond(request["id"].clone(), text_result("via registry")).await;
    };
    let (result, ()) = tokio::join!(execution, serve);
    assert!(!result.is_error);
    assert_eq!(result.output, "via registry");
    assert_eq!(result.structured["tool"], "a.b");

    // When the registry's own deadline drops the call, the server is still told to stop.
    context.timeout = Duration::from_millis(60);
    let execution = registry.execute(ToolCall::new(names[1].clone(), json!({})), context);
    let serve = async {
        let request = server.request("tools/call").await;
        assert_eq!(request["params"]["name"], "a_b");
        let cancelled = server.request("notifications/cancelled").await;
        assert_eq!(cancelled["params"]["requestId"], request["id"]);
    };
    let (result, ()) = tokio::join!(execution, serve);
    assert!(result.is_error);
    assert!(result.output.contains("timed out"), "{}", result.output);
}
