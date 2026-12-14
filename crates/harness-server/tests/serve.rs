mod common;

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use async_trait::async_trait;
use common::{Fixture, PendingProvider, wait_for_cancellation};
use futures::StreamExt;
use harness_core::{Event, EventKind, RuntimeConfig, Session, SessionId};
use harness_provider::ScriptedProvider;
use harness_runtime::{Agent, MemoryStore, SessionStore, SessionSummary, StoreError};
use harness_server::{AuthToken, ServeError, Server, ServerConfig, ShutdownReport};
use harness_tools::ToolRegistry;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::net::TcpListener;
use tokio_tungstenite::{connect_async, tungstenite::Message};

async fn loopback() -> TcpListener {
    TcpListener::bind("127.0.0.1:0").await.unwrap()
}

fn config(grace: Duration) -> ServerConfig {
    ServerConfig {
        bind_addr: "127.0.0.1:0".parse().unwrap(),
        shutdown_grace: grace,
        ..ServerConfig::default()
    }
}

#[tokio::test]
async fn bind_reports_the_real_address_and_shutdown_stops_listening() {
    let fixture =
        Fixture::with_config(Arc::new(ScriptedProvider::default()), config(Duration::from_secs(5)));
    let handle = fixture.server.bind().await.unwrap();
    let address = handle.local_addr();
    assert!(address.ip().is_loopback());
    assert_ne!(address.port(), 0, "the handle exposes the port the OS assigned");
    assert_eq!(handle.url(), format!("http://{address}"));

    let client = reqwest::Client::new();
    let health: Value = client
        .get(format!("{}/v1/health", handle.url()))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(health["status"], "ok");

    let report = handle.shutdown().await.unwrap();
    assert_eq!(
        report,
        ShutdownReport { cancelled_runs: 0, runs_drained: true, connections_drained: true }
    );
    let refused = reqwest::Client::new().get(format!("http://{address}/v1/health")).send().await;
    assert!(refused.is_err(), "the listener is closed after shutdown");
}

#[tokio::test]
async fn shutdown_cancels_runs_durably_and_lets_streams_see_the_end() {
    let provider = PendingProvider::new();
    let fixture = Fixture::with_config(provider.clone(), config(Duration::from_secs(5)));
    let session = fixture.create_session().await;
    let handle = fixture.server.spawn(loopback().await).unwrap();
    let base = handle.url();
    let client = reqwest::Client::new();

    let run: Value = client
        .post(format!("{base}/v1/sessions/{}/runs", session.id))
        .json(&json!({"prompt": "work forever"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(run["status"], "running", "{run}");
    provider.wait_started().await;

    // One SSE subscriber and one WebSocket client are connected during shutdown.
    let stream =
        client.get(format!("{base}/v1/sessions/{}/stream", session.id)).send().await.unwrap();
    assert_eq!(stream.status(), 200);
    let mut body = stream.bytes_stream();
    let (mut socket, _) =
        connect_async(format!("ws://{}/v1/ws", handle.local_addr())).await.unwrap();

    let started = Instant::now();
    let report = handle.shutdown().await.unwrap();
    assert_eq!(
        report,
        ShutdownReport { cancelled_runs: 1, runs_drained: true, connections_drained: true }
    );
    assert!(started.elapsed() < Duration::from_secs(5), "a cooperative drain is prompt");

    // Durable: the terminal event is in the store, and the session is idle again.
    wait_for_cancellation(&*fixture.store, session.id).await;
    assert_eq!(
        fixture.store.load(session.id).await.unwrap().status,
        harness_core::SessionStatus::Idle
    );

    // The SSE subscriber received the cancellation before its stream ended cleanly.
    let mut received = String::new();
    while let Some(chunk) = body.next().await {
        received.push_str(std::str::from_utf8(&chunk.unwrap()).unwrap());
    }
    assert!(received.contains("event: run_finished"), "{received}");
    assert!(received.contains(r#""reason":"cancelled""#), "{received}");

    // The WebSocket client saw the same event and then a "going away" close.
    let mut saw_finish = false;
    let mut close_code = None;
    while let Some(message) = socket.next().await {
        match message.unwrap() {
            Message::Text(text) => saw_finish |= text.as_str().contains("run_finished"),
            Message::Close(frame) => close_code = frame.map(|frame| u16::from(frame.code)),
            _ => {}
        }
    }
    assert!(saw_finish);
    assert_eq!(close_code, Some(1001));
}

#[tokio::test]
async fn new_runs_are_refused_once_shutdown_has_begun() {
    let fixture =
        Fixture::with_config(Arc::new(ScriptedProvider::default()), config(Duration::from_secs(5)));
    let session = fixture.create_session().await;
    let handle = fixture.server.spawn(loopback().await).unwrap();
    handle.shutdown().await.unwrap();

    // The router outlives the listener (for example when embedded elsewhere).
    let (status, error) =
        fixture.post(&format!("/v1/sessions/{}/runs", session.id), json!({"prompt": "x"})).await;
    assert_eq!(status, 503);
    assert_eq!(error["code"], "server_shutting_down");
}

/// A store that never finishes persisting a run's terminal event.
struct StuckStore {
    inner: MemoryStore,
    stuck: AtomicBool,
}

#[async_trait]
impl SessionStore for StuckStore {
    async fn save(&self, session: &Session) -> Result<(), StoreError> {
        self.inner.save(session).await
    }

    async fn append(&self, event: &Event) -> Result<(), StoreError> {
        if matches!(event.kind, EventKind::RunFinished { .. }) {
            self.stuck.store(true, Ordering::SeqCst);
            std::future::pending::<()>().await;
        }
        self.inner.append(event).await
    }

    async fn load(&self, id: SessionId) -> Result<Session, StoreError> {
        self.inner.load(id).await
    }

    async fn events(&self, id: SessionId) -> Result<Vec<Event>, StoreError> {
        self.inner.events(id).await
    }

    async fn list(&self) -> Result<Vec<SessionSummary>, StoreError> {
        self.inner.list().await
    }
}

#[tokio::test]
async fn the_wait_for_runs_is_bounded_by_the_grace_period() {
    let workspace = TempDir::new().unwrap();
    let store = Arc::new(StuckStore { inner: MemoryStore::new(), stuck: AtomicBool::new(false) });
    let provider = PendingProvider::new();
    let agent =
        Agent::new(provider.clone(), store.clone(), ToolRegistry::new(), RuntimeConfig::default());
    let server = Server::with_config(agent.clone(), config(Duration::from_millis(100))).unwrap();
    let session = agent.create_session(workspace.path().to_path_buf()).await.unwrap();
    let handle = server.spawn(loopback().await).unwrap();

    let response = reqwest::Client::new()
        .post(format!("{}/v1/sessions/{}/runs", handle.url(), session.id))
        .json(&json!({"prompt": "never ends"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 202);
    provider.wait_started().await;

    let started = Instant::now();
    let report = handle.shutdown().await.unwrap();
    assert_eq!(report.cancelled_runs, 1);
    assert!(!report.runs_drained, "the run could not finish durably in time");
    assert!(store.stuck.load(Ordering::SeqCst), "cancellation did reach the run");
    assert!(started.elapsed() < Duration::from_secs(5), "shutdown must not hang");
}

#[tokio::test]
async fn serve_runs_until_the_supplied_signal_resolves() {
    let fixture =
        Fixture::with_config(Arc::new(ScriptedProvider::default()), config(Duration::from_secs(5)));
    let listener = loopback().await;
    let address = listener.local_addr().unwrap();
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let server = fixture.server.clone();
    let serving = tokio::spawn(async move {
        server
            .serve(listener, async {
                let _ = stopped.await;
            })
            .await
    });

    let health = reqwest::get(format!("http://{address}/v1/health")).await.unwrap();
    assert_eq!(health.status(), 200);
    assert!(!serving.is_finished());
    stop.send(()).unwrap();
    let report =
        tokio::time::timeout(Duration::from_secs(5), serving).await.unwrap().unwrap().unwrap();
    assert!(report.runs_drained && report.connections_drained);
}

#[tokio::test]
async fn non_loopback_addresses_require_an_auth_token() {
    let fixture = Fixture::new(Arc::new(ScriptedProvider::default()));
    let listener = TcpListener::bind("0.0.0.0:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let error = fixture.server.spawn(listener).unwrap_err();
    assert!(matches!(error, ServeError::InsecureBind(refused) if refused == address));
    assert!(error.to_string().contains("without an auth token"), "{error}");

    let error = fixture.server.serve(TcpListener::bind("0.0.0.0:0").await.unwrap(), async {}).await;
    assert!(matches!(error, Err(ServeError::InsecureBind(_))));

    let exposed = Fixture::with_config(
        Arc::new(ScriptedProvider::default()),
        ServerConfig { bind_addr: "0.0.0.0:0".parse().unwrap(), ..ServerConfig::default() },
    );
    assert!(matches!(exposed.server.bind().await, Err(ServeError::InsecureBind(_))));

    // With a token the same bind is allowed, and the token is enforced.
    let secret = ["serve", "test", "token", "0123456789abcdef"].join("-");
    let secured = Fixture::with_config(
        Arc::new(ScriptedProvider::default()),
        ServerConfig {
            bind_addr: "0.0.0.0:0".parse().unwrap(),
            auth_token: Some(AuthToken::new(&secret).unwrap()),
            ..ServerConfig::default()
        },
    );
    let handle = secured.server.bind().await.unwrap();
    let url = format!("http://127.0.0.1:{}/v1/sessions", handle.local_addr().port());
    let client = reqwest::Client::new();
    assert_eq!(client.get(&url).send().await.unwrap().status(), 401);
    assert_eq!(client.get(&url).bearer_auth(&secret).send().await.unwrap().status(), 200);
    handle.shutdown().await.unwrap();
}

#[tokio::test]
async fn binding_an_address_in_use_is_reported_with_the_address() {
    let taken = loopback().await;
    let address = taken.local_addr().unwrap();
    let fixture = Fixture::with_config(
        Arc::new(ScriptedProvider::default()),
        ServerConfig { bind_addr: address, ..ServerConfig::default() },
    );
    let error = fixture.server.bind().await.unwrap_err();
    assert!(matches!(&error, ServeError::Bind { address: failed, .. } if *failed == address));
    assert!(error.to_string().contains(&address.to_string()));
}
