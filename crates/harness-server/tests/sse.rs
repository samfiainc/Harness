use std::{fmt::Debug, sync::Arc, time::Duration};

use axum::{
    Router,
    body::{Body, Bytes},
    http::{Request, StatusCode, header::CONTENT_TYPE},
};
use futures::{Stream, StreamExt};
use harness_core::{RuntimeConfig, Session};
use harness_provider::{ScriptedProvider, text_response};
use harness_runtime::{Agent, MemoryStore, SessionStore};
use harness_server::Server;
use harness_tools::ToolRegistry;
use http_body_util::BodyExt;
use serde_json::Value;
use tempfile::TempDir;
use tokio_util::sync::CancellationToken;
use tower::ServiceExt;

struct Fixture {
    _workspace: TempDir,
    app: Router,
    agent: Agent,
    store: Arc<MemoryStore>,
}

impl Fixture {
    fn new(provider: Arc<ScriptedProvider>) -> Self {
        let workspace = TempDir::new().unwrap();
        let store = Arc::new(MemoryStore::new());
        let agent =
            Agent::new(provider, store.clone(), ToolRegistry::new(), RuntimeConfig::default());
        let app = Server::new(agent.clone()).router();
        Self { _workspace: workspace, app, agent, store }
    }

    async fn create_session(&self) -> Session {
        self.agent.create_session(self._workspace.path().to_path_buf()).await.unwrap()
    }
}

async fn run(agent: &Agent, session: &mut Session, prompt: &str) {
    agent.run(session, prompt, CancellationToken::new()).await.unwrap();
}

fn events_request(uri: String, last_event_id: Option<&str>) -> Request<Body> {
    let builder = Request::builder().uri(uri);
    let builder = match last_event_id {
        Some(value) => builder.header("last-event-id", value),
        None => builder,
    };
    builder.body(Body::empty()).unwrap()
}

fn event_stream(
    response: axum::response::Response,
) -> impl Stream<Item = Result<Bytes, axum::Error>> + Unpin {
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers().get(CONTENT_TYPE).unwrap(), "text/event-stream");
    StreamExt::boxed(response.into_body().into_data_stream())
}

async fn next_data<S, E>(stream: &mut S) -> String
where
    S: Stream<Item = Result<Bytes, E>> + Unpin,
    E: Debug,
{
    let frame = tokio::time::timeout(Duration::from_secs(5), stream.next())
        .await
        .expect("timed out waiting for SSE data")
        .expect("SSE stream ended unexpectedly")
        .unwrap();
    String::from_utf8(frame.to_vec()).unwrap()
}

fn data_json(frame: &str) -> Value {
    let data = frame
        .lines()
        .find_map(|line| line.strip_prefix("data: "))
        .expect("SSE frame should contain data");
    serde_json::from_str(data).unwrap()
}

#[tokio::test]
async fn replays_after_query_cursor_and_last_event_id_without_duplicates() {
    let provider = Arc::new(ScriptedProvider::new([text_response("done", Default::default())]));
    let fixture = Fixture::new(provider);
    let mut session = fixture.create_session().await;
    run(&fixture.agent, &mut session, "finish").await;
    let path = format!("/v1/sessions/{}/events", session.id);

    let response =
        fixture.app.clone().oneshot(events_request(format!("{path}?after=1"), None)).await.unwrap();
    let mut stream = event_stream(response);
    let frame = next_data(&mut stream).await;
    assert!(frame.starts_with("event: run_started\nid: 2\n"), "{frame}");
    assert_eq!(data_json(&frame)["sequence"], 2);

    let response =
        fixture.app.clone().oneshot(events_request(path.clone(), Some("2"))).await.unwrap();
    let mut stream = event_stream(response);
    let frame = next_data(&mut stream).await;
    assert!(frame.starts_with("event: message\nid: 3\n"), "{frame}");
    assert_eq!(data_json(&frame)["sequence"], 3);

    // An explicit query cursor takes precedence over the HTTP header.
    let response = fixture
        .app
        .clone()
        .oneshot(events_request(format!("{path}?after=3"), Some("1")))
        .await
        .unwrap();
    let mut stream = event_stream(response);
    let frame = next_data(&mut stream).await;
    assert_eq!(data_json(&frame)["sequence"], 4);
}

#[tokio::test]
async fn streams_events_admitted_after_the_replay_handoff() {
    let provider = Arc::new(ScriptedProvider::new([text_response("live", Default::default())]));
    let fixture = Fixture::new(provider);
    let mut session = fixture.create_session().await;

    let response = fixture
        .app
        .oneshot(events_request(format!("/v1/sessions/{}/events?after=1", session.id), None))
        .await
        .unwrap();
    let mut stream = event_stream(response);

    let agent = fixture.agent.clone();
    let running = tokio::spawn(async move {
        agent.run(&mut session, "live prompt", CancellationToken::new()).await.unwrap();
    });
    let first = next_data(&mut stream).await;
    assert!(first.starts_with("event: run_started\nid: 2\n"), "{first}");

    let mut terminal = None;
    for _ in 0..6 {
        let frame = next_data(&mut stream).await;
        if frame.starts_with("event: run_finished\n") {
            terminal = Some(frame);
            break;
        }
    }
    let terminal = terminal.expect("run_finished should be streamed");
    assert_eq!(data_json(&terminal)["kind"]["data"]["reason"], "completed");
    running.await.unwrap();
}

#[tokio::test]
async fn lag_emits_resync_and_recovers_from_durable_history() {
    let fixture = Fixture::new(Arc::new(ScriptedProvider::default()));
    let session = fixture.create_session().await;
    let response = fixture
        .app
        .clone()
        .oneshot(events_request(format!("/v1/sessions/{}/events?after=1", session.id), None))
        .await
        .unwrap();
    let mut stream = event_stream(response);

    // The runtime broadcast channel holds 1024 events. Overflow it through
    // unrelated sessions to exercise the lag path deterministically.
    for _ in 0..1_100 {
        fixture.create_session().await;
    }
    let frame = next_data(&mut stream).await;
    assert!(frame.starts_with("event: resync\n"), "{frame}");
    let notification = data_json(&frame);
    assert_eq!(notification["cursor"], 1);
    assert_eq!(notification["latest_sequence"], 1);
    assert_eq!(notification["reason"], "lagged");

    // The same stream remains usable after a resync notification.
    let agent = fixture.agent.clone();
    let mut resumed = fixture.store.load(session.id).await.unwrap();
    let cancellation = CancellationToken::new();
    let run_cancellation = cancellation.clone();
    let running = tokio::spawn(async move {
        let _ = agent.run(&mut resumed, "after resync", run_cancellation).await;
    });
    let next = next_data(&mut stream).await;
    assert!(next.starts_with("event: run_started\nid: 2\n"), "{next}");
    cancellation.cancel();
    running.await.unwrap();
}

#[tokio::test]
async fn invalid_or_unavailable_cursors_have_structured_errors() {
    let fixture = Fixture::new(Arc::new(ScriptedProvider::default()));
    let session = fixture.create_session().await;
    let path = format!("/v1/sessions/{}/events", session.id);

    let response = fixture
        .app
        .clone()
        .oneshot(events_request(format!("{path}?after=not-a-number"), None))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body = response.into_body().collect().await.unwrap().to_bytes();
    let error: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(error["error"]["code"], "invalid_cursor");

    let response = fixture
        .app
        .clone()
        .oneshot(events_request(format!("{path}?after=999"), None))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CONFLICT);
    let body = response.into_body().collect().await.unwrap().to_bytes();
    let error: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(error["error"]["code"], "resync_required");
    assert_eq!(error["error"]["details"]["latest_sequence"], 1);
    assert_eq!(error["error"]["details"]["resume_from"], 1);

    let response = fixture
        .app
        .oneshot(events_request(
            format!("/v1/sessions/{}/events", harness_core::SessionId::new()),
            None,
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    let body = response.into_body().collect().await.unwrap().to_bytes();
    let error: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(error["error"]["code"], "session_not_found");
}
