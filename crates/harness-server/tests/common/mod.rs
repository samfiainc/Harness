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

    pub async fn store_is_empty(&self) -> bool {
        self.store.list().await.unwrap().is_empty()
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

/// One parsed server-sent event frame.
#[derive(Clone, Debug, Default)]
pub struct Frame {
    pub event: Option<String>,
    pub id: Option<String>,
    pub data: String,
    pub comment: Option<String>,
}

impl Frame {
    pub fn json(&self) -> Value {
        serde_json::from_str(&self.data)
            .unwrap_or_else(|error| panic!("frame data is not JSON ({error}): {self:?}"))
    }

    pub fn sequence(&self) -> u64 {
        self.json()["sequence"].as_u64().expect("event frame should carry a sequence")
    }

    pub fn is(&self, event: &str) -> bool {
        self.event.as_deref() == Some(event)
    }
}

/// Incremental SSE parser over a response body; tolerant of frames split
/// across or merged within body chunks.
pub struct SseReader {
    body: futures::stream::BoxStream<'static, Result<axum::body::Bytes, axum::Error>>,
    buffer: String,
}

impl SseReader {
    pub fn new(response: Response) -> Self {
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[CONTENT_TYPE], "text/event-stream");
        Self {
            body: futures::StreamExt::boxed(response.into_body().into_data_stream()),
            buffer: String::new(),
        }
    }

    /// The next frame including keep-alive comments, or `None` at end of stream.
    pub async fn next_any(&mut self) -> Option<Frame> {
        loop {
            if let Some(end) = self.buffer.find("\n\n") {
                let raw: String = self.buffer.drain(..end + 2).collect();
                let mut frame = Frame::default();
                for line in raw.lines() {
                    if let Some(comment) = line.strip_prefix(':') {
                        frame.comment = Some(comment.trim().to_owned());
                    } else if let Some(value) = line.strip_prefix("event: ") {
                        frame.event = Some(value.to_owned());
                    } else if let Some(value) = line.strip_prefix("id: ") {
                        frame.id = Some(value.to_owned());
                    } else if let Some(value) = line.strip_prefix("data: ") {
                        frame.data.push_str(value);
                    }
                }
                return Some(frame);
            }
            let chunk = tokio::time::timeout(
                Duration::from_secs(10),
                futures::StreamExt::next(&mut self.body),
            )
            .await
            .expect("timed out waiting for an SSE frame")?;
            self.buffer.push_str(std::str::from_utf8(&chunk.unwrap()).unwrap());
        }
    }

    /// The next non-comment frame, or `None` at end of stream.
    pub async fn try_next(&mut self) -> Option<Frame> {
        loop {
            let frame = self.next_any().await?;
            if frame.comment.is_none() {
                return Some(frame);
            }
        }
    }

    pub async fn next(&mut self) -> Frame {
        self.try_next().await.expect("SSE stream ended unexpectedly")
    }

    /// Frames up to and including the first one named `event`.
    pub async fn until(&mut self, event: &str) -> Vec<Frame> {
        let mut frames = Vec::new();
        loop {
            let frame = self.next().await;
            let done = frame.is(event);
            frames.push(frame);
            if done {
                return frames;
            }
        }
    }
}

/// Assert that event frames carry exactly the sequences `first..=last`, in order.
pub fn assert_contiguous(frames: &[Frame], first: u64, last: u64) {
    let sequences: Vec<u64> = frames.iter().map(Frame::sequence).collect();
    let expected: Vec<u64> = (first..=last).collect();
    assert_eq!(sequences, expected, "events must arrive exactly once and in order");
}

/// Serve `app` on an ephemeral loopback port for tests that need real sockets.
pub async fn serve(app: Router) -> std::net::SocketAddr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await });
    address
}
