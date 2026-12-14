use std::{sync::Arc, time::Duration};

use async_trait::async_trait;
use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode, header::CONTENT_TYPE},
};
use futures::stream;
use harness_core::{EventKind, FinishReason, RuntimeConfig, Session};
use harness_provider::{
    CompletionRequest, ModelProvider, ProviderError, ProviderStream, ScriptedProvider,
    text_response,
};
use harness_runtime::{Agent, MemoryStore, SessionStore};
use harness_server::{Server, ServerConfig};
use harness_tools::ToolRegistry;
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;
use tower::ServiceExt;

struct Fixture {
    _workspace: TempDir,
    app: Router,
    agent: Agent,
    store: Arc<MemoryStore>,
}

impl Fixture {
    fn new(provider: Arc<dyn ModelProvider>) -> Self {
        Self::with_config(provider, ServerConfig::default())
    }

    fn with_config(provider: Arc<dyn ModelProvider>, config: ServerConfig) -> Self {
        let workspace = TempDir::new().unwrap();
        let store = Arc::new(MemoryStore::new());
        let agent =
            Agent::new(provider, store.clone(), ToolRegistry::new(), RuntimeConfig::default());
        let app = Server::with_config(agent.clone(), config).unwrap().router();
        Self { _workspace: workspace, app, agent, store }
    }

    fn workspace(&self) -> &std::path::Path {
        self._workspace.path()
    }

    async fn create_session(&self) -> Session {
        self.agent.create_session(self.workspace().to_path_buf()).await.unwrap()
    }
}

async fn response_json(response: axum::response::Response) -> (StatusCode, Value) {
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let value = serde_json::from_slice(&bytes).unwrap();
    (status, value)
}

fn json_request(method: &str, uri: &str, value: Value) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(uri)
        .header(CONTENT_TYPE, "application/json")
        .body(Body::from(serde_json::to_vec(&value).unwrap()))
        .unwrap()
}

async fn create_over_http(app: Router, workspace: &std::path::Path) -> Session {
    let response = app
        .oneshot(json_request("POST", "/v1/sessions", json!({"workspace": workspace})))
        .await
        .unwrap();
    let (status, body) = response_json(response).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    serde_json::from_value(body).unwrap()
}

#[tokio::test]
async fn health_create_list_and_show_use_versioned_json_contracts() {
    let provider = Arc::new(ScriptedProvider::default());
    let fixture = Fixture::new(provider);

    let response = fixture
        .app
        .clone()
        .oneshot(Request::builder().uri("/v1/health").body(Body::empty()).unwrap())
        .await
        .unwrap();
    let (status, health) = response_json(response).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(health, json!({"status": "ok", "version": "0.1.0"}));

    let session = create_over_http(fixture.app.clone(), fixture.workspace()).await;
    let response = fixture
        .app
        .clone()
        .oneshot(Request::builder().uri("/v1/sessions").body(Body::empty()).unwrap())
        .await
        .unwrap();
    let (status, list) = response_json(response).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(list["sessions"].as_array().unwrap().len(), 1);
    assert_eq!(list["sessions"][0]["id"], serde_json::to_value(session.id).unwrap());
    assert_eq!(list["sessions"][0]["message_count"], 0);

    let response = fixture
        .app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/v1/sessions/{}", session.id))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let (status, shown) = response_json(response).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        shown["workspace"],
        serde_json::to_value(fixture.workspace().canonicalize().unwrap()).unwrap()
    );
    assert_eq!(shown["next_sequence"], 2);
}

#[tokio::test]
async fn admission_runs_the_agent_and_persists_the_transcript() {
    let provider = Arc::new(ScriptedProvider::new([text_response(
        "Implemented.",
        harness_core::Usage { input_tokens: 4, output_tokens: 2, ..Default::default() },
    )]));
    let fixture = Fixture::new(provider.clone());
    let session = fixture.create_session().await;

    let response = fixture
        .app
        .oneshot(json_request(
            "POST",
            &format!("/v1/sessions/{}/admissions", session.id),
            json!({"prompt": "Implement the feature"}),
        ))
        .await
        .unwrap();
    let (status, admission) = response_json(response).await;
    assert_eq!(status, StatusCode::OK, "{admission}");
    assert_eq!(admission["reason"], "completed");
    assert_eq!(admission["response"], "Implemented.");
    assert_eq!(admission["steps"], 1);
    assert_eq!(admission["usage"]["input_tokens"], 4);
    assert_eq!(admission["usage"]["output_tokens"], 2);
    assert_eq!(provider.requests(), 1);

    let stored = fixture.store.load(session.id).await.unwrap();
    assert_eq!(stored.messages.len(), 2);
    assert_eq!(stored.title, "Implement the feature");
    let events = fixture.store.events(session.id).await.unwrap();
    assert!(matches!(
        events.last().unwrap().kind,
        EventKind::RunFinished { reason: FinishReason::Completed, .. }
    ));
}

#[tokio::test]
async fn errors_have_stable_json_envelopes() {
    let fixture = Fixture::new(Arc::new(ScriptedProvider::default()));

    let response = fixture
        .app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/sessions")
                .header(CONTENT_TYPE, "application/json")
                .body(Body::from("{not json"))
                .unwrap(),
        )
        .await
        .unwrap();
    let (status, error) = response_json(response).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(error["error"]["code"], "invalid_json");

    let response = fixture
        .app
        .clone()
        .oneshot(
            Request::builder().method("POST").uri("/v1/sessions").body(Body::from("{}")).unwrap(),
        )
        .await
        .unwrap();
    let (status, error) = response_json(response).await;
    assert_eq!(status, StatusCode::UNSUPPORTED_MEDIA_TYPE);
    assert_eq!(error["error"]["code"], "unsupported_media_type");

    let response = fixture
        .app
        .clone()
        .oneshot(Request::builder().uri("/v1/sessions/not-a-uuid").body(Body::empty()).unwrap())
        .await
        .unwrap();
    let (status, error) = response_json(response).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(error["error"]["code"], "invalid_session_id");

    let response = fixture
        .app
        .oneshot(Request::builder().uri("/v1/does-not-exist").body(Body::empty()).unwrap())
        .await
        .unwrap();
    let (status, error) = response_json(response).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(error["error"]["code"], "route_not_found");
}

#[tokio::test]
async fn body_size_and_prompt_validation_are_enforced() {
    let fixture = Fixture::with_config(
        Arc::new(ScriptedProvider::default()),
        ServerConfig { max_body_bytes: 64, ..ServerConfig::default() },
    );

    let response = fixture
        .app
        .clone()
        .oneshot(json_request(
            "POST",
            "/v1/sessions",
            json!({"workspace": format!("/{}", "x".repeat(100))}),
        ))
        .await
        .unwrap();
    let (status, error) = response_json(response).await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(error["error"]["code"], "payload_too_large");

    let session = fixture.create_session().await;
    let response = fixture
        .app
        .oneshot(json_request(
            "POST",
            &format!("/v1/sessions/{}/admissions", session.id),
            json!({"prompt": "  \n\t"}),
        ))
        .await
        .unwrap();
    let (status, error) = response_json(response).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(error["error"]["code"], "invalid_prompt");
}

struct PendingProvider {
    started: Notify,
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

#[tokio::test]
async fn admission_rejects_busy_sessions_and_excess_concurrency() {
    let provider = Arc::new(PendingProvider { started: Notify::new() });
    let fixture = Fixture::with_config(
        provider.clone(),
        ServerConfig {
            max_concurrent_runs: 1,
            request_timeout: Duration::from_secs(5),
            ..ServerConfig::default()
        },
    );
    let first = fixture.create_session().await;
    let second = fixture.create_session().await;

    let first_request = json_request(
        "POST",
        &format!("/v1/sessions/{}/admissions", first.id),
        json!({"prompt": "wait"}),
    );
    let app = fixture.app.clone();
    let pending = tokio::spawn(async move { app.oneshot(first_request).await });
    tokio::time::timeout(Duration::from_secs(1), provider.started.notified()).await.unwrap();

    let response = fixture
        .app
        .clone()
        .oneshot(json_request(
            "POST",
            &format!("/v1/sessions/{}/admissions", first.id),
            json!({"prompt": "busy"}),
        ))
        .await
        .unwrap();
    let (status, error) = response_json(response).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(error["error"]["code"], "session_busy");

    let response = fixture
        .app
        .oneshot(json_request(
            "POST",
            &format!("/v1/sessions/{}/admissions", second.id),
            json!({"prompt": "limited"}),
        ))
        .await
        .unwrap();
    let (status, error) = response_json(response).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(error["error"]["code"], "admission_limit_exceeded");

    pending.abort();
    wait_for_cancellation(&*fixture.store, first.id).await;
}

#[tokio::test]
async fn timed_out_admission_is_cancelled_durably() {
    let provider = Arc::new(PendingProvider { started: Notify::new() });
    let fixture = Fixture::with_config(
        provider,
        ServerConfig { request_timeout: Duration::from_millis(25), ..ServerConfig::default() },
    );
    let session = fixture.create_session().await;

    let response = fixture
        .app
        .oneshot(json_request(
            "POST",
            &format!("/v1/sessions/{}/admissions", session.id),
            json!({"prompt": "wait"}),
        ))
        .await
        .unwrap();
    let (status, error) = response_json(response).await;
    assert_eq!(status, StatusCode::GATEWAY_TIMEOUT);
    assert_eq!(error["error"]["code"], "request_timeout");
    wait_for_cancellation(&*fixture.store, session.id).await;
}

async fn wait_for_cancellation(store: &dyn SessionStore, session_id: harness_core::SessionId) {
    tokio::time::timeout(Duration::from_secs(1), async {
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
    .expect("timed-out run should persist cancellation");
}

#[test]
fn zero_limits_are_rejected_at_construction() {
    let agent = Agent::new(
        Arc::new(ScriptedProvider::default()),
        Arc::new(MemoryStore::new()),
        ToolRegistry::new(),
        RuntimeConfig::default(),
    );
    let result = Server::with_config(
        agent,
        ServerConfig { max_concurrent_runs: 0, ..ServerConfig::default() },
    );
    assert_eq!(result.err().unwrap().to_string(), "max_concurrent_runs must be greater than zero");
}
