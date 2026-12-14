mod common;

use std::{collections::VecDeque, net::SocketAddr, sync::Arc, time::Duration};

use common::{Fixture, PendingProvider, wait_for_cancellation};
use futures::{SinkExt, StreamExt};
use harness_core::{SessionId, ToolCallId};
use harness_provider::{ScriptedProvider, text_response};
use harness_server::{ApprovalVerdict, InMemoryApprovalGateway, ServerConfig};
use serde_json::{Value, json};
use tokio::net::TcpStream;
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream, connect_async,
    tungstenite::{Message, client::IntoClientRequest},
};

/// A JSON-RPC client that keeps notifications received while awaiting a reply.
struct Client {
    socket: WebSocketStream<MaybeTlsStream<TcpStream>>,
    notifications: VecDeque<Value>,
}

impl Client {
    async fn connect(address: SocketAddr) -> Self {
        let (socket, response) = connect_async(format!("ws://{address}/v1/ws")).await.unwrap();
        assert_eq!(response.status(), 101);
        Self { socket, notifications: VecDeque::new() }
    }

    async fn send_raw(&mut self, text: impl Into<String>) {
        self.socket.send(Message::Text(text.into().into())).await.unwrap();
    }

    async fn read(&mut self) -> Option<Value> {
        loop {
            let message = tokio::time::timeout(Duration::from_secs(10), self.socket.next())
                .await
                .expect("timed out waiting for a websocket message")?;
            match message.unwrap() {
                Message::Text(text) => return Some(serde_json::from_str(text.as_str()).unwrap()),
                Message::Close(_) => return None,
                _ => {}
            }
        }
    }

    /// The next message that is a response (has an `id` member or is a batch).
    async fn response(&mut self) -> Value {
        loop {
            let message = self.read().await.expect("connection closed while awaiting a response");
            if message.is_array() || message.get("id").is_some() {
                return message;
            }
            self.notifications.push_back(message);
        }
    }

    async fn call(&mut self, id: u64, method: &str, params: Value) -> Value {
        self.send_raw(
            json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}).to_string(),
        )
        .await;
        let response = self.response().await;
        assert_eq!(response["jsonrpc"], "2.0");
        assert_eq!(response["id"], id, "{response}");
        response
    }

    async fn notification(&mut self) -> Value {
        if let Some(notification) = self.notifications.pop_front() {
            return notification;
        }
        let message = self.read().await.expect("connection closed while awaiting a notification");
        assert!(message.get("id").is_none(), "unexpected response: {message}");
        message
    }

    /// Event notifications up to and including the first of kind `kind`.
    async fn events_until(&mut self, kind: &str) -> Vec<Value> {
        let mut events = Vec::new();
        loop {
            let notification = self.notification().await;
            assert_eq!(notification["jsonrpc"], "2.0");
            assert_eq!(notification["method"], "event", "{notification}");
            let event = notification["params"].clone();
            let done = event["kind"]["type"] == kind;
            events.push(event);
            if done {
                return events;
            }
        }
    }
}

#[tokio::test]
async fn one_connection_creates_a_session_runs_it_and_receives_every_event() {
    let provider = Arc::new(ScriptedProvider::new([text_response("hello", Default::default())]));
    let fixture = Fixture::new(provider);
    let mut client = Client::connect(common::serve(fixture.app.clone()).await).await;

    let created = client.call(1, "session.create", json!({"workspace": fixture.workspace()})).await;
    let session_id = created["result"]["id"].as_str().unwrap().to_owned();
    assert_eq!(created["result"]["status"], "idle");

    let started =
        client.call(2, "run.start", json!({"session_id": session_id, "prompt": "hi"})).await;
    assert_eq!(started["result"]["status"], "running", "{started}");
    let run_id = started["result"]["run_id"].clone();

    let events = client.events_until("run_finished").await;
    let sequences: Vec<u64> = events.iter().map(|e| e["sequence"].as_u64().unwrap()).collect();
    assert_eq!(sequences, (1..=6).collect::<Vec<u64>>(), "all events, in order, exactly once");
    assert!(events.iter().all(|event| event["session_id"] == session_id.as_str()));
    assert_eq!(events[0]["kind"]["type"], "session_created");
    assert_eq!(events[1]["run_id"], run_id);
    assert_eq!(events[5]["kind"]["data"]["reason"], "completed");

    // The run id from the reply addresses the same run over REST.
    let finished = fixture
        .wait_for_run(session_id.parse::<SessionId>().unwrap(), run_id.as_str().unwrap())
        .await;
    assert_eq!(finished["response"], "hello");
}

#[tokio::test]
async fn runs_are_cancelled_and_approvals_answered_over_the_socket() {
    let gateway = Arc::new(InMemoryApprovalGateway::new());
    let provider = PendingProvider::new();
    let fixture =
        Fixture::build(provider.clone(), |builder| builder.approval_gateway(gateway.clone()));
    let session = fixture.create_session().await;
    let mut client = Client::connect(common::serve(fixture.app.clone()).await).await;
    let session_id = session.id.to_string();

    let started =
        client.call(1, "run.start", json!({"session_id": session_id, "prompt": "wait"})).await;
    let run_id = started["result"]["run_id"].as_str().unwrap().to_owned();
    provider.wait_started().await;

    let busy = client.call(2, "run.start", json!({"session_id": session_id, "prompt": "x"})).await;
    assert_eq!(busy["error"]["code"], -32000);
    assert_eq!(busy["error"]["data"]["code"], "session_busy");
    assert_eq!(busy["error"]["data"]["status"], 409);

    let pending = gateway.request(session.id, ToolCallId::from("call_1")).unwrap();
    let approval = client
        .call(
            3,
            "approval.respond",
            json!({"session_id": session_id, "call_id": "call_1", "decision": "deny", "reason": "no"}),
        )
        .await;
    assert_eq!(approval["result"]["decision"], "deny", "{approval}");
    let answer = pending.await.unwrap();
    assert_eq!(answer.decision, ApprovalVerdict::Deny);
    assert_eq!(answer.reason.as_deref(), Some("no"));
    let again = client
        .call(
            4,
            "approval.respond",
            json!({"session_id": session_id, "call_id": "call_1", "decision": "approve"}),
        )
        .await;
    assert_eq!(again["error"]["data"]["code"], "approval_not_found");

    let steered = client
        .call(
            5,
            "run.steer",
            json!({"session_id": session_id, "run_id": run_id, "message": "faster"}),
        )
        .await;
    assert_eq!(steered["result"]["accepted"], true, "{steered}");

    let cancelled =
        client.call(6, "run.cancel", json!({"session_id": session_id, "run_id": run_id})).await;
    assert_eq!(cancelled["result"]["cancel_requested"], true, "{cancelled}");
    let events = client.events_until("run_finished").await;
    assert_eq!(events.last().unwrap()["kind"]["data"]["reason"], "cancelled");
    wait_for_cancellation(&*fixture.store, session.id).await;

    fixture.wait_for_run(session.id, &run_id).await;
    let late =
        client.call(7, "run.cancel", json!({"session_id": session_id, "run_id": run_id})).await;
    assert_eq!(late["error"]["data"]["code"], "run_not_active");
}

#[tokio::test]
async fn protocol_violations_get_json_rpc_errors_and_keep_the_connection_open() {
    let fixture = Fixture::new(Arc::new(ScriptedProvider::default()));
    let mut client = Client::connect(common::serve(fixture.app.clone()).await).await;

    for (raw, code) in [
        ("{not json", -32700),
        ("\"just a string\"", -32600),
        ("42", -32600),
        ("[]", -32600),
        (r#"{"id":1,"method":"run.start"}"#, -32600),
        (r#"{"jsonrpc":"1.0","id":1,"method":"run.start"}"#, -32600),
        (r#"{"jsonrpc":"2.0","id":1}"#, -32600),
        (r#"{"jsonrpc":"2.0","id":1,"method":7}"#, -32600),
        (r#"{"jsonrpc":"2.0","id":{"a":1},"method":"run.start"}"#, -32600),
        (r#"{"jsonrpc":"2.0","id":1,"method":"nope"}"#, -32601),
        (r#"{"jsonrpc":"2.0","id":1,"method":"run.start","params":[1]}"#, -32602),
        (r#"{"jsonrpc":"2.0","id":1,"method":"run.start","params":{}}"#, -32602),
        (
            r#"{"jsonrpc":"2.0","id":1,"method":"run.start","params":{"session_id":"x","prompt":"p"}}"#,
            -32602,
        ),
        (
            r#"{"jsonrpc":"2.0","id":1,"method":"run.start","params":{"session_id":1,"prompt":"p"}}"#,
            -32602,
        ),
        (
            r#"{"jsonrpc":"2.0","id":1,"method":"session.create","params":{"workspace":"/x","extra":1}}"#,
            -32602,
        ),
        (
            r#"{"jsonrpc":"2.0","id":1,"method":"approval.respond","params":{"session_id":"x","call_id":"c","decision":"perhaps"}}"#,
            -32602,
        ),
    ] {
        client.send_raw(raw).await;
        let response = client.response().await;
        assert_eq!(response["error"]["code"], code, "{raw} -> {response}");
        assert_eq!(response["jsonrpc"], "2.0");
        assert!(response["error"]["message"].is_string());
        assert!(response.get("result").is_none());
    }

    client.socket.send(Message::Binary(vec![1, 2, 3].into())).await.unwrap();
    assert_eq!(client.response().await["error"]["code"], -32700);

    // Domain failures carry the REST problem document as `data`.
    let missing = SessionId::new().to_string();
    let response = client.call(9, "run.start", json!({"session_id": missing, "prompt": "p"})).await;
    assert_eq!(response["error"]["code"], -32000);
    assert_eq!(response["error"]["data"]["code"], "session_not_found");
    assert_eq!(response["error"]["data"]["type"], "urn:harness:problem:session_not_found");

    // String ids are echoed verbatim.
    client.send_raw(r#"{"jsonrpc":"2.0","id":"abc","method":"nope"}"#).await;
    assert_eq!(client.response().await["id"], "abc");
}

#[tokio::test]
async fn notifications_are_not_answered_and_batches_are_answered_together() {
    let fixture = Fixture::new(Arc::new(ScriptedProvider::default()));
    let mut client = Client::connect(common::serve(fixture.app.clone()).await).await;

    // A request without an id is a notification: executed, never answered,
    // even when it fails.
    client.send_raw(r#"{"jsonrpc":"2.0","method":"nope"}"#).await;
    let workspace = serde_json::to_string(fixture.workspace()).unwrap();
    client
        .send_raw(format!(
            r#"{{"jsonrpc":"2.0","method":"session.create","params":{{"workspace":{workspace}}}}}"#
        ))
        .await;
    let created = client.events_until("session_created").await;
    assert_eq!(created.len(), 1);

    client
        .send_raw(
            json!([
                {"jsonrpc": "2.0", "id": 1, "method": "nope"},
                {"jsonrpc": "2.0", "method": "nope"},
                {"jsonrpc": "2.0", "id": 2, "method": "session.create", "params": {"workspace": fixture.workspace()}},
                7,
            ])
            .to_string(),
        )
        .await;
    let batch = client.response().await;
    let batch = batch.as_array().unwrap();
    assert_eq!(batch.len(), 3, "the notification has no entry: {batch:?}");
    assert_eq!(batch[0]["error"]["code"], -32601);
    assert_eq!(batch[1]["id"], 2);
    assert_eq!(batch[1]["result"]["status"], "idle");
    assert_eq!(batch[2]["error"]["code"], -32600);

    // A batch of only notifications yields no response at all; the next
    // message on the wire is the reply to the following call.
    client.send_raw(r#"[{"jsonrpc":"2.0","method":"nope"}]"#).await;
    let oversized: Vec<Value> =
        (0..17).map(|id| json!({"jsonrpc": "2.0", "id": id, "method": "nope"})).collect();
    client.send_raw(Value::Array(oversized).to_string()).await;
    let response = client.response().await;
    assert!(response.is_object(), "{response}");
    assert_eq!(response["error"]["code"], -32600);
}

#[tokio::test]
async fn oversized_messages_close_the_connection_without_disturbing_the_server() {
    let fixture = Fixture::with_config(
        Arc::new(ScriptedProvider::default()),
        ServerConfig { max_body_bytes: 256, ..ServerConfig::default() },
    );
    let address = common::serve(fixture.app.clone()).await;
    let mut client = Client::connect(address).await;
    let huge =
        json!({"jsonrpc": "2.0", "id": 1, "method": "nope", "params": {"x": "y".repeat(4096)}});
    client.send_raw(huge.to_string()).await;
    let closed = tokio::time::timeout(Duration::from_secs(10), client.socket.next()).await.unwrap();
    match closed {
        Some(Ok(Message::Close(Some(frame)))) => assert_eq!(u16::from(frame.code), 1009),
        other => panic!("expected a 1009 close frame, got {other:?}"),
    }

    let mut next = Client::connect(address).await;
    assert_eq!(next.call(1, "nope", json!({})).await["error"]["code"], -32601);
}

#[tokio::test]
async fn the_endpoint_negotiates_its_subprotocol_and_rejects_plain_requests() {
    let fixture = Fixture::new(Arc::new(ScriptedProvider::default()));
    let address = common::serve(fixture.app.clone()).await;

    let mut request = format!("ws://{address}/v1/ws").into_client_request().unwrap();
    request.headers_mut().insert("sec-websocket-protocol", "harness.v1".parse().unwrap());
    let (_, response) = connect_async(request).await.unwrap();
    assert_eq!(response.headers()["sec-websocket-protocol"], "harness.v1");

    let (status, error) = fixture.get("/v1/ws").await;
    assert_eq!(status, 426);
    assert_eq!(error["code"], "websocket_upgrade_required");
}

#[tokio::test]
async fn idle_connections_are_pinged() {
    let fixture = Fixture::with_config(
        Arc::new(ScriptedProvider::default()),
        ServerConfig { keep_alive_interval: Duration::from_millis(20), ..ServerConfig::default() },
    );
    let mut client = Client::connect(common::serve(fixture.app.clone()).await).await;
    let message = tokio::time::timeout(Duration::from_secs(5), client.socket.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(matches!(message, Message::Ping(_)), "{message:?}");
}
