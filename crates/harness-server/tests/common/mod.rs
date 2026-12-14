//! Shared fixture for the integration tests: a scripted provider, an
//! in-memory store and the router under test.
#![allow(dead_code)]

use std::{path::Path, sync::Arc, time::Duration};

use async_trait::async_trait;
use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode, header::CONTENT_TYPE},
    response::Response,
};
use futures::stream;
use harness_core::{EventKind, FinishReason, RuntimeConfig, Session, SessionId};
use harness_provider::{CompletionRequest, ModelProvider, ProviderError, ProviderStream};
use harness_runtime::{Agent, MemoryStore, SessionStore};
use harness_server::{Server, ServerConfig};
use harness_tools::ToolRegistry;
use http_body_util::BodyExt;
use serde_json::Value;
use tempfile::TempDir;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;
use tower::ServiceExt;

pub struct Fixture {
    workspace: TempDir,
    pub app: Router,
    pub server: Server,
    pub agent: Agent,
    pub store: Arc<MemoryStore>,
}

impl Fixture {
    pub fn new(provider: Arc<dyn ModelProvider>) -> Self {
        Self::with_config(provider, ServerConfig::default())
    }

    pub fn with_config(provider: Arc<dyn ModelProvider>, config: ServerConfig) -> Self {
        Self::build(provider, |builder| builder.config(config))
    }

    pub fn build(
        provider: Arc<dyn ModelProvider>,
        configure: impl FnOnce(harness_server::ServerBuilder) -> harness_server::ServerBuilder,
    ) -> Self {
        let workspace = TempDir::new().unwrap();
        let store = Arc::new(MemoryStore::new());
        let agent =
            Agent::new(provider, store.clone(), ToolRegistry::new(), RuntimeConfig::default());
        let server = configure(Server::builder(agent.clone())).build().unwrap();
        let app = server.router();
        Self { workspace, app, server, agent, store }
    }

    pub fn workspace(&self) -> &Path {
        self.workspace.path()
    }

    pub async fn create_session(&self) -> Session {
        self.agent.create_session(self.workspace().to_path_buf()).await.unwrap()
    }

    pub async fn get(&self, uri: &str) -> (StatusCode, Value) {
        response_json(self.send(request("GET", uri)).await).await
    }

    pub async fn post(&self, uri: &str, body: Value) -> (StatusCode, Value) {
        response_json(self.send(json_request("POST", uri, body)).await).await
    }

    pub async fn send(&self, request: Request<Body>) -> Response {
        self.app.clone().oneshot(request).await.unwrap()
    }

    /// Poll a run until it leaves the `running` state.
    pub async fn wait_for_run(&self, session_id: SessionId, run_id: &str) -> Value {
        let uri = format!("/v1/sessions/{session_id}/runs/{run_id}");
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let (status, run) = self.get(&uri).await;
                assert_eq!(status, StatusCode::OK, "{run}");
                if run["status"] != "running" {
                    return run;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("run should reach a terminal state")
    }
}

pub fn request(method: &str, uri: &str) -> Request<Body> {
    Request::builder().method(method).uri(uri).body(Body::empty()).unwrap()
}

pub fn json_request(method: &str, uri: &str, value: Value) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(uri)
        .header(CONTENT_TYPE, "application/json")
        .body(Body::from(serde_json::to_vec(&value).unwrap()))
        .unwrap()
}

pub async fn response_text(response: Response) -> (StatusCode, String) {
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (status, String::from_utf8(bytes.to_vec()).unwrap())
}

pub async fn response_json(response: Response) -> (StatusCode, Value) {
    let (status, text) = response_text(response).await;
    let value = serde_json::from_str(&text)
        .unwrap_or_else(|error| panic!("body is not JSON ({error}): {text:?}"));
    (status, value)
}

/// A provider whose completions never produce an event, for cancellation tests.
pub struct PendingProvider {
    pub started: Notify,
}

impl PendingProvider {
    pub fn new() -> Arc<Self> {
        Arc::new(Self { started: Notify::new() })
    }

    pub async fn wait_started(&self) {
        tokio::time::timeout(Duration::from_secs(5), self.started.notified())
            .await
            .expect("provider should have been called");
    }
}

#[async_trait]
impl ModelProvider for PendingProvider {
    fn id(&self) -> &str {
        "pending"
    }

    async fn complete(
        &self,
        _: CompletionRequest,
        _: CancellationToken,
    ) -> Result<ProviderStream, ProviderError> {
        self.started.notify_one();
        Ok(Box::pin(stream::pending()))
    }
}

pub async fn wait_for_cancellation(store: &dyn SessionStore, session_id: SessionId) {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let events = store.events(session_id).await.unwrap();
            if events.iter().any(|event| {
                matches!(event.kind, EventKind::RunFinished { reason: FinishReason::Cancelled, .. })
            }) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("cancelled run should persist its terminal event");
}
