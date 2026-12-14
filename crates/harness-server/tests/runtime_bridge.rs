//! The server driving a real agent: approvals and steering reach live runs.

mod common;

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use async_trait::async_trait;
use axum::http::StatusCode;
use common::{json_request, request, response_json};
use futures::stream;
use harness_core::{Role, RuntimeConfig, ToolCall, Usage};
use harness_provider::{
    CompletionRequest, ModelProvider, ProviderError, ProviderStream, ScriptedProvider, StopReason,
    StreamEvent, text_response,
};
use harness_runtime::{Agent, MemoryStore, PermissionMode, Permissions, SessionStore};
use harness_server::{GatewayApprovals, InMemoryApprovalGateway, Server};
use harness_tools::standard_registry;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;
use tower::ServiceExt as _;

struct Bridge {
    workspace: TempDir,
    app: axum::Router,
    store: Arc<MemoryStore>,
    session: String,
}

impl Bridge {
    /// A server over an agent that asks before every edit.
    async fn new(provider: Arc<dyn ModelProvider>) -> Self {
        let workspace = TempDir::new().unwrap();
        let store = Arc::new(MemoryStore::new());
        let gateway = Arc::new(InMemoryApprovalGateway::new());
        let agent =
            Agent::new(provider, store.clone(), standard_registry(), RuntimeConfig::default())
                .with_permissions(Permissions::new(PermissionMode::Ask))
                .with_approval_handler(Arc::new(GatewayApprovals::new(gateway.clone())));
        let session = agent.create_session(workspace.path().to_path_buf()).await.unwrap();
        let server = Server::builder(agent).approval_gateway(gateway).build().unwrap();
        Self { workspace, app: server.router(), store, session: session.id.to_string() }
    }

    async fn get(&self, path: &str) -> (StatusCode, Value) {
        let uri = format!("/v1/sessions/{}{path}", self.session);
        response_json(self.app.clone().oneshot(request("GET", &uri)).await.unwrap()).await
    }

    async fn post(&self, path: &str, body: Value) -> (StatusCode, Value) {
        let uri = format!("/v1/sessions/{}{path}", self.session);
        response_json(self.app.clone().oneshot(json_request("POST", &uri, body)).await.unwrap())
            .await
    }

    /// POST and return only the status, for routes that answer without a body.
    async fn post_status(&self, path: &str, body: Value) -> StatusCode {
        let uri = format!("/v1/sessions/{}{path}", self.session);
        self.app.clone().oneshot(json_request("POST", &uri, body)).await.unwrap().status()
    }

    async fn start(&self, prompt: &str) -> String {
        let (status, run) = self.post("/runs", json!({ "prompt": prompt })).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{run}");
        run["run_id"].as_str().expect("the run has an id").to_owned()
    }

    /// Poll until `probe` yields a value, failing after a few seconds.
    async fn eventually<T>(&self, what: &str, mut probe: impl AsyncFnMut(&Self) -> Option<T>) -> T {
        for _ in 0..400 {
            if let Some(value) = probe(self).await {
                return value;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("timed out waiting for {what}");
    }

    async fn pending_approval(&self) -> String {
        self.eventually("a pending approval", async |bridge: &Self| {
            let (_, pending) = bridge.get("/approvals").await;
            pending["pending"][0].as_str().map(str::to_owned)
        })
        .await
    }

    async fn finished(&self, run: &str) -> Value {
        self.eventually("the run to finish", async |bridge: &Self| {
            let (_, view) = bridge.get(&format!("/runs/{run}")).await;
            (view["status"] != "running").then_some(view)
        })
        .await
    }
}

fn write_turn(path: &str) -> Vec<StreamEvent> {
    vec![
        StreamEvent::ToolCall(ToolCall::new("write_file", json!({"path": path, "content": "x"}))),
        StreamEvent::Done(StopReason::ToolUse),
    ]
}

#[tokio::test]
async fn an_api_client_approves_a_live_tool_call() {
    let provider = Arc::new(ScriptedProvider::new([
        write_turn("approved.txt"),
        text_response("Written.", Usage::default()),
    ]));
    let bridge = Bridge::new(provider).await;
    let run = bridge.start("write the file").await;

    let call = bridge.pending_approval().await;
    assert!(!bridge.workspace.path().join("approved.txt").exists(), "nothing runs before approval");
    let (status, receipt) =
        bridge.post(&format!("/approvals/{call}"), json!({"decision": "approve"})).await;
    assert_eq!(status, StatusCode::OK, "{receipt}");

    let view = bridge.finished(&run).await;
    assert_eq!(view["status"], "completed", "{view}");
    assert!(bridge.workspace.path().join("approved.txt").exists());
    let (_, pending) = bridge.get("/approvals").await;
    assert_eq!(pending["pending"], json!([]));
}

#[tokio::test]
async fn a_denial_with_a_reason_reaches_the_model() {
    let provider = Arc::new(ScriptedProvider::new([
        write_turn("denied.txt"),
        text_response("Understood.", Usage::default()),
    ]));
    let bridge = Bridge::new(provider).await;
    let run = bridge.start("write the file").await;

    let call = bridge.pending_approval().await;
    let body = json!({"decision": "deny", "reason": "write it under notes/ instead"});
    let (status, _) = bridge.post(&format!("/approvals/{call}"), body).await;
    assert_eq!(status, StatusCode::OK);
    bridge.finished(&run).await;

    assert!(!bridge.workspace.path().join("denied.txt").exists());
    let session = bridge.store.list().await.unwrap()[0].id;
    let transcript = bridge.store.load(session).await.unwrap().messages;
    let refusal = transcript.iter().find(|message| message.role == Role::Tool).unwrap().text();
    assert!(refusal.ends_with("write it under notes/ instead"), "{refusal}");
}

/// Blocks its first completion until released, so a test can steer mid-run.
struct Gated {
    release: Notify,
    calls: AtomicUsize,
    seen: Mutex<Vec<Vec<String>>>,
}

#[async_trait]
impl ModelProvider for Gated {
    fn id(&self) -> &str {
        "gated"
    }

    async fn complete(
        &self,
        request: CompletionRequest,
        _: CancellationToken,
    ) -> Result<ProviderStream, ProviderError> {
        let users = request
            .messages
            .iter()
            .filter(|message| message.role == Role::User)
            .map(harness_core::Message::text)
            .collect();
        self.seen.lock().unwrap().push(users);
        if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
            self.release.notified().await;
        }
        let events = text_response("ok", Usage::default());
        Ok(Box::pin(stream::iter(events.into_iter().map(Ok))))
    }
}

#[tokio::test]
async fn a_steering_message_is_delivered_to_the_running_agent() {
    let provider = Arc::new(Gated {
        release: Notify::new(),
        calls: AtomicUsize::new(0),
        seen: Mutex::default(),
    });
    let bridge = Bridge::new(provider.clone()).await;
    let run = bridge.start("start working").await;
    bridge
        .eventually("the first completion to begin", async |_: &Bridge| {
            (provider.calls.load(Ordering::SeqCst) > 0).then_some(())
        })
        .await;

    let status = bridge
        .post_status(&format!("/runs/{run}/steer"), json!({"message": "also update the docs"}))
        .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    provider.release.notify_one();

    let view = bridge.finished(&run).await;
    assert_eq!(view["status"], "completed", "{view}");
    let seen = provider.seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 2, "the queued message extends the run by one turn");
    assert_eq!(seen[1], ["start working", "also update the docs"]);

    // Once the run is over there is nothing left to steer.
    let status =
        bridge.post_status(&format!("/runs/{run}/steer"), json!({"message": "late"})).await;
    assert_ne!(status, StatusCode::ACCEPTED);
}
