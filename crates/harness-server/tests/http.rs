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
        serde_json::to_value(dunce::canonicalize(fixture.workspace()).unwrap()).unwrap()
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
    assert_eq!(error["code"], "invalid_json");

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
    assert_eq!(error["code"], "unsupported_media_type");

    let response = fixture
        .app
        .clone()
        .oneshot(Request::builder().uri("/v1/sessions/not-a-uuid").body(Body::empty()).unwrap())
        .await
        .unwrap();
    let (status, error) = response_json(response).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(error["code"], "invalid_session_id");

    let response = fixture
        .app
        .oneshot(Request::builder().uri("/v1/does-not-exist").body(Body::empty()).unwrap())
        .await
        .unwrap();
    let (status, error) = response_json(response).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(error["code"], "route_not_found");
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
    assert_eq!(error["code"], "payload_too_large");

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
    assert_eq!(error["code"], "invalid_prompt");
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
            admission_timeout: Duration::from_secs(5),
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
    assert_eq!(error["code"], "session_busy");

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
    assert_eq!(error["code"], "run_limit_exceeded");

    pending.abort();
    wait_for_cancellation(&*fixture.store, first.id).await;
}

#[tokio::test]
async fn timed_out_admission_is_cancelled_durably() {
    let provider = Arc::new(PendingProvider { started: Notify::new() });
    let fixture = Fixture::with_config(
        provider,
        ServerConfig { admission_timeout: Duration::from_millis(25), ..ServerConfig::default() },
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
    assert_eq!(error["code"], "request_timeout");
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

async fn get_json(app: &Router, uri: &str) -> (StatusCode, Value) {
    let response = app
        .clone()
        .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
        .await
        .unwrap();
    response_json(response).await
}

async fn post_json(app: &Router, uri: &str, body: Value) -> (StatusCode, Value) {
    response_json(app.clone().oneshot(json_request("POST", uri, body)).await.unwrap()).await
}

async fn wait_for_run(app: &Router, session: &Session, run_id: &str) -> Value {
    let uri = format!("/v1/sessions/{}/runs/{run_id}", session.id);
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let (status, run) = get_json(app, &uri).await;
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

#[tokio::test]
async fn runs_start_asynchronously_and_report_their_outcome() {
    let provider = Arc::new(ScriptedProvider::new([text_response(
        "All done.",
        harness_core::Usage { input_tokens: 3, output_tokens: 2, ..Default::default() },
    )]));
    let fixture = Fixture::new(provider);
    let session = fixture.create_session().await;

    let response = fixture
        .app
        .clone()
        .oneshot(json_request(
            "POST",
            &format!("/v1/sessions/{}/runs", session.id),
            json!({"prompt": "go"}),
        ))
        .await
        .unwrap();
    let location = response.headers()["location"].to_str().unwrap().to_owned();
    let (status, run) = response_json(response).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{run}");
    assert_eq!(run["status"], "running");
    assert_eq!(run["session_id"], serde_json::to_value(session.id).unwrap());
    let run_id = run["run_id"].as_str().unwrap().to_owned();
    assert_eq!(location, format!("/v1/sessions/{}/runs/{run_id}", session.id.into_uuid()));

    let finished = wait_for_run(&fixture.app, &session, &run_id).await;
    assert_eq!(finished["status"], "completed");
    assert_eq!(finished["reason"], "completed");
    assert_eq!(finished["response"], "All done.");
    assert_eq!(finished["steps"], 1);
    assert_eq!(finished["usage"]["input_tokens"], 3);
    assert!(finished["finished_at"].is_string());

    // The run id is the one recorded in the durable event log.
    let events = fixture.store.events(session.id).await.unwrap();
    let started = events.iter().find(|e| matches!(e.kind, EventKind::RunStarted { .. })).unwrap();
    assert_eq!(serde_json::to_value(started.run_id.unwrap()).unwrap(), run["run_id"]);

    // The location header is itself a valid resource.
    let (status, same) = get_json(&fixture.app, &location).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(same["run_id"], run["run_id"]);
}

#[tokio::test]
async fn a_second_run_conflicts_and_cancel_ends_the_first_durably() {
    let provider = Arc::new(PendingProvider { started: Notify::new() });
    let fixture = Fixture::new(provider.clone());
    let session = fixture.create_session().await;
    let runs = format!("/v1/sessions/{}/runs", session.id);

    let (status, run) = post_json(&fixture.app, &runs, json!({"prompt": "wait"})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{run}");
    let run_id = run["run_id"].as_str().unwrap().to_owned();
    tokio::time::timeout(Duration::from_secs(1), provider.started.notified()).await.unwrap();

    let (status, error) = post_json(&fixture.app, &runs, json!({"prompt": "again"})).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(error["code"], "session_busy");

    let cancel = format!("{runs}/{run_id}/cancel");
    let (status, cancelling) = post_json(&fixture.app, &cancel, json!({})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{cancelling}");
    assert_eq!(cancelling["cancel_requested"], true);

    let finished = wait_for_run(&fixture.app, &session, &run_id).await;
    assert_eq!(finished["status"], "cancelled");
    assert_eq!(finished["reason"], "cancelled");
    assert_eq!(finished["error"]["code"], "run_cancelled");
    wait_for_cancellation(&*fixture.store, session.id).await;

    let (status, error) = post_json(&fixture.app, &cancel, json!({})).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(error["code"], "run_not_active");
    assert_eq!(error["details"]["status"], "cancelled");

    // The session is free again once the run has ended.
    let (status, _) = post_json(&fixture.app, &runs, json!({"prompt": "next"})).await;
    assert_eq!(status, StatusCode::ACCEPTED);
}

#[tokio::test]
async fn run_concurrency_limit_returns_429_with_retry_after() {
    let provider = Arc::new(PendingProvider { started: Notify::new() });
    let fixture = Fixture::with_config(
        provider,
        ServerConfig {
            max_concurrent_runs: 1,
            run_retry_after: Duration::from_secs(7),
            ..ServerConfig::default()
        },
    );
    let first = fixture.create_session().await;
    let second = fixture.create_session().await;
    let (status, run) =
        post_json(&fixture.app, &format!("/v1/sessions/{}/runs", first.id), json!({"prompt": "a"}))
            .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{run}");

    let response = fixture
        .app
        .clone()
        .oneshot(json_request(
            "POST",
            &format!("/v1/sessions/{}/runs", second.id),
            json!({"prompt": "b"}),
        ))
        .await
        .unwrap();
    assert_eq!(response.headers()["retry-after"], "7");
    assert_eq!(response.headers()[CONTENT_TYPE], "application/problem+json");
    let (status, error) = response_json(response).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(error["code"], "run_limit_exceeded");
    assert_eq!(error["status"], 429);

    let cancel =
        format!("/v1/sessions/{}/runs/{}/cancel", first.id, run["run_id"].as_str().unwrap());
    post_json(&fixture.app, &cancel, json!({})).await;
    wait_for_cancellation(&*fixture.store, first.id).await;
}

#[tokio::test]
async fn failed_and_unknown_runs_are_reported_without_leaking_provider_text() {
    let provider = Arc::new(ScriptedProvider::default());
    let fixture = Fixture::new(provider);
    let session = fixture.create_session().await;
    let runs = format!("/v1/sessions/{}/runs", session.id);

    // The scripted provider has no responses, so the run fails after starting.
    let (status, run) = post_json(&fixture.app, &runs, json!({"prompt": "fail"})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{run}");
    let finished = wait_for_run(&fixture.app, &session, run["run_id"].as_str().unwrap()).await;
    assert_eq!(finished["status"], "failed");
    assert_eq!(finished["error"]["code"], "provider_error");
    assert_eq!(finished["error"]["details"]["kind"], "protocol");
    assert!(!finished.to_string().contains("scripted provider has no response"));

    let unknown = harness_core::RunId::new();
    let (status, error) = get_json(&fixture.app, &format!("{runs}/{unknown}")).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(error["code"], "run_not_found");
    let (status, error) =
        post_json(&fixture.app, &format!("{runs}/{unknown}/cancel"), json!({})).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(error["code"], "run_not_found");
    let (status, error) = get_json(&fixture.app, &format!("{runs}/nope")).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(error["code"], "invalid_run_id");

    let missing = harness_core::SessionId::new();
    let (status, error) =
        post_json(&fixture.app, &format!("/v1/sessions/{missing}/runs"), json!({"prompt": "x"}))
            .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(error["code"], "session_not_found");
    let (status, error) = post_json(&fixture.app, &runs, json!({"prompt": " "})).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(error["code"], "invalid_prompt");
}

#[tokio::test]
async fn runs_from_an_earlier_process_are_answered_from_the_event_log() {
    let provider = Arc::new(ScriptedProvider::new([text_response("old", Default::default())]));
    let fixture = Fixture::new(provider);
    let mut session = fixture.create_session().await;
    // Run directly on the agent: this server instance never tracked the run.
    let report =
        fixture.agent.run(&mut session, "earlier", CancellationToken::new()).await.unwrap();

    let uri = format!("/v1/sessions/{}/runs/{}", session.id, report.run_id);
    let (status, run) = get_json(&fixture.app, &uri).await;
    assert_eq!(status, StatusCode::OK, "{run}");
    assert_eq!(run["status"], "completed");
    assert_eq!(run["response"], "old");
    assert_eq!(run["steps"], 1);

    let (status, error) = post_json(&fixture.app, &format!("{uri}/cancel"), json!({})).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(error["code"], "run_not_active");
}

#[tokio::test]
async fn version_and_method_errors_are_problem_documents() {
    let fixture = Fixture::new(Arc::new(ScriptedProvider::default()));
    let (status, version) = get_json(&fixture.app, "/v1/version").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(version["name"], "harness-server");
    assert_eq!(version["api_version"], "v1");
    assert_eq!(version["version"], env!("CARGO_PKG_VERSION"));

    let response = fixture
        .app
        .clone()
        .oneshot(Request::builder().method("DELETE").uri("/v1/health").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(response.headers()[CONTENT_TYPE], "application/problem+json");
    let (status, error) = response_json(response).await;
    assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(error["code"], "method_not_allowed");
    assert_eq!(error["type"], "urn:harness:problem:method_not_allowed");
    assert_eq!(error["title"], "Method Not Allowed");
}

#[tokio::test]
async fn standard_and_admission_routes_have_independent_time_limits() {
    let provider = Arc::new(PendingProvider { started: Notify::new() });
    let fixture = Fixture::with_config(
        provider.clone(),
        ServerConfig {
            request_timeout: Duration::from_secs(30),
            admission_timeout: Duration::from_millis(25),
            ..ServerConfig::default()
        },
    );
    let session = fixture.create_session().await;

    // The asynchronous route answers immediately and is not bound by the run's duration.
    let (status, run) = post_json(
        &fixture.app,
        &format!("/v1/sessions/{}/runs", session.id),
        json!({"prompt": "x"}),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{run}");
    tokio::time::timeout(Duration::from_secs(1), provider.started.notified()).await.unwrap();
    tokio::time::sleep(Duration::from_millis(60)).await;
    let (_, still) = get_json(
        &fixture.app,
        &format!("/v1/sessions/{}/runs/{}", session.id, run["run_id"].as_str().unwrap()),
    )
    .await;
    assert_eq!(still["status"], "running", "an async run outlives every request timeout");

    // The synchronous route on another session is cut off by its own, shorter limit.
    let other = fixture.create_session().await;
    let response = fixture
        .app
        .clone()
        .oneshot(json_request(
            "POST",
            &format!("/v1/sessions/{}/admissions", other.id),
            json!({"prompt": "wait"}),
        ))
        .await
        .unwrap();
    assert_eq!(response.headers()[CONTENT_TYPE], "application/problem+json");
    let (status, error) = response_json(response).await;
    assert_eq!(status, StatusCode::GATEWAY_TIMEOUT);
    assert_eq!(error["code"], "request_timeout");
    wait_for_cancellation(&*fixture.store, other.id).await;

    let cancel =
        format!("/v1/sessions/{}/runs/{}/cancel", session.id, run["run_id"].as_str().unwrap());
    post_json(&fixture.app, &cancel, json!({})).await;
    wait_for_cancellation(&*fixture.store, session.id).await;
}

#[tokio::test]
async fn a_run_rejected_before_it_starts_reports_why_and_frees_the_session() {
    let provider = Arc::new(ScriptedProvider::new([text_response("ok", Default::default())]));
    let fixture = Fixture::new(provider);
    let mut session = fixture.create_session().await;
    let runs = format!("/v1/sessions/{}/runs", session.id);

    // A snapshot left "running" by a crashed process: the runtime refuses to run it.
    session.status = harness_core::SessionStatus::Running;
    fixture.store.save(&session).await.unwrap();
    let (status, error) = post_json(&fixture.app, &runs, json!({"prompt": "go"})).await;
    assert_eq!(status, StatusCode::CONFLICT, "{error}");
    assert_eq!(error["code"], "invalid_session_state");
    assert_eq!(fixture.store.events(session.id).await.unwrap().len(), 1, "no run was recorded");

    // The failed attempt did not leave the session marked busy in the server.
    session.status = harness_core::SessionStatus::Idle;
    fixture.store.save(&session).await.unwrap();
    let (status, run) = post_json(&fixture.app, &runs, json!({"prompt": "go"})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{run}");
    let finished = wait_for_run(&fixture.app, &session, run["run_id"].as_str().unwrap()).await;
    assert_eq!(finished["status"], "completed");
}
