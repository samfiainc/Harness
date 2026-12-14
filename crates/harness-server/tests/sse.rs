mod common;

use std::{
    sync::{
        Arc,
        atomic::{AtomicU8, Ordering},
    },
    time::Duration,
};

use async_trait::async_trait;
use axum::{
    body::Body,
    http::{Request, StatusCode},
};
use common::{Fixture, SseReader, assert_contiguous, request, response_json};
use harness_core::{Event, RuntimeConfig, Session, SessionId, Usage};
use harness_provider::{ScriptedProvider, StopReason, StreamEvent, text_response};
use harness_runtime::{Agent, MemoryStore, SessionStore, SessionSummary, StoreError};
use harness_server::{Server, ServerConfig};
use harness_tools::ToolRegistry;
use serde_json::Value;
use tempfile::TempDir;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;
use tower::ServiceExt;

fn stream_request(uri: &str, last_event_id: Option<&str>) -> Request<Body> {
    let builder = Request::builder().uri(uri);
    let builder = match last_event_id {
        Some(value) => builder.header("last-event-id", value),
        None => builder,
    };
    builder.body(Body::empty()).unwrap()
}

/// A completion made of `deltas` text events, i.e. `deltas + 4` runtime events per run.
fn chatty_response(deltas: usize) -> Vec<StreamEvent> {
    let mut events: Vec<StreamEvent> =
        (0..deltas).map(|index| StreamEvent::TextDelta(format!("{index} "))).collect();
    events.push(StreamEvent::Usage(Usage::default()));
    events.push(StreamEvent::Done(StopReason::EndTurn));
    events
}

async fn run(agent: &Agent, session: &mut Session, prompt: &str) {
    agent.run(session, prompt, CancellationToken::new()).await.unwrap();
}

async fn last_sequence(store: &dyn SessionStore, id: SessionId) -> u64 {
    store.events(id).await.unwrap().last().unwrap().sequence
}

#[tokio::test]
async fn frames_carry_typed_names_sequence_ids_and_the_event_as_data() {
    let provider = Arc::new(ScriptedProvider::new([text_response("done", Default::default())]));
    let fixture = Fixture::new(provider);
    let mut session = fixture.create_session().await;
    run(&fixture.agent, &mut session, "finish").await;
    let uri = format!("/v1/sessions/{}/stream", session.id);

    let mut reader = SseReader::new(fixture.send(request("GET", &uri)).await);
    let frames = reader.until("run_finished").await;
    let names: Vec<&str> = frames.iter().map(|frame| frame.event.as_deref().unwrap()).collect();
    assert_eq!(
        names,
        ["session_created", "run_started", "message", "text_delta", "message", "run_finished"]
    );
    for frame in &frames {
        assert_eq!(frame.id.as_deref(), Some(frame.sequence().to_string().as_str()));
        let event: Event = serde_json::from_str(&frame.data).unwrap();
        assert_eq!(event.session_id, session.id);
        assert_eq!(frame.json()["kind"]["type"], frame.event.as_deref().unwrap());
    }
    assert_contiguous(&frames, 1, 6);
}

#[tokio::test]
async fn resumes_after_last_event_id_and_the_query_cursor_wins() {
    let provider = Arc::new(ScriptedProvider::new([text_response("done", Default::default())]));
    let fixture = Fixture::new(provider);
    let mut session = fixture.create_session().await;
    run(&fixture.agent, &mut session, "finish").await;
    let uri = format!("/v1/sessions/{}/stream", session.id);

    let mut reader = SseReader::new(fixture.send(stream_request(&uri, Some("2"))).await);
    let frame = reader.next().await;
    assert!(frame.is("message"));
    assert_eq!(frame.id.as_deref(), Some("3"));

    let mut reader =
        SseReader::new(fixture.send(stream_request(&format!("{uri}?after=1"), None)).await);
    assert_eq!(reader.next().await.sequence(), 2);

    let mut reader =
        SseReader::new(fixture.send(stream_request(&format!("{uri}?after=3"), Some("1"))).await);
    assert_eq!(reader.next().await.sequence(), 4);

    // Resuming from the newest event replays nothing and then goes live.
    let latest = last_sequence(&*fixture.store, session.id).await;
    let mut reader =
        SseReader::new(fixture.send(stream_request(&uri, Some(&latest.to_string()))).await);
    let mut resumed = fixture.store.load(session.id).await.unwrap();
    let agent = fixture.agent.clone();
    tokio::spawn(async move {
        let _ = agent.run(&mut resumed, "again", CancellationToken::new()).await;
    });
    assert_eq!(reader.next().await.sequence(), latest + 1);
}

#[tokio::test]
async fn streams_events_emitted_after_the_connection_opened() {
    let provider = Arc::new(ScriptedProvider::new([text_response("live", Default::default())]));
    let fixture = Fixture::new(provider);
    let session = fixture.create_session().await;
    let uri = format!("/v1/sessions/{}/stream?after=1", session.id);
    let mut reader = SseReader::new(fixture.send(request("GET", &uri)).await);

    let (status, started) = fixture
        .post(&format!("/v1/sessions/{}/runs", session.id), serde_json::json!({"prompt": "go"}))
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{started}");
    let frames = reader.until("run_finished").await;
    assert_contiguous(&frames, 2, 1 + frames.len() as u64);
    assert!(frames[0].is("run_started"));
    assert_eq!(frames[0].json()["run_id"], started["run_id"]);
    assert_eq!(frames.last().unwrap().json()["kind"]["data"]["reason"], "completed");
}

/// Where the gated store pauses a history read relative to taking its snapshot.
const OPEN: u8 = 0;
const PAUSE_BEFORE_SNAPSHOT: u8 = 1;
const PAUSE_AFTER_SNAPSHOT: u8 = 2;

/// A store whose next `events` read can be frozen at a chosen point, to force
/// each interleaving of "read durable history" and "events committed meanwhile".
struct GatedStore {
    inner: MemoryStore,
    mode: AtomicU8,
    entered: Notify,
    release: Notify,
}

impl GatedStore {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            inner: MemoryStore::new(),
            mode: AtomicU8::new(OPEN),
            entered: Notify::new(),
            release: Notify::new(),
        })
    }
}

#[async_trait]
impl SessionStore for GatedStore {
    async fn save(&self, session: &Session) -> Result<(), StoreError> {
        self.inner.save(session).await
    }

    async fn append(&self, event: &Event) -> Result<(), StoreError> {
        self.inner.append(event).await
    }

    async fn load(&self, id: SessionId) -> Result<Session, StoreError> {
        self.inner.load(id).await
    }

    async fn events(&self, id: SessionId) -> Result<Vec<Event>, StoreError> {
        match self.mode.swap(OPEN, Ordering::SeqCst) {
            PAUSE_BEFORE_SNAPSHOT => {
                self.entered.notify_one();
                self.release.notified().await;
                self.inner.events(id).await
            }
            PAUSE_AFTER_SNAPSHOT => {
                let snapshot = self.inner.events(id).await;
                self.entered.notify_one();
                self.release.notified().await;
                snapshot
            }
            _ => self.inner.events(id).await,
        }
    }

    async fn list(&self) -> Result<Vec<SessionSummary>, StoreError> {
        self.inner.list().await
    }
}

/// Open a stream resuming after `resume_from` while a whole run is committed
/// during the replay-to-live handoff, frozen at `mode`.
async fn handoff_delivers_everything_once(mode: u8) {
    let workspace = TempDir::new().unwrap();
    let store = GatedStore::new();
    let provider = Arc::new(ScriptedProvider::new([
        chatty_response(5),
        chatty_response(40),
        chatty_response(3),
    ]));
    let agent = Agent::new(provider, store.clone(), ToolRegistry::new(), RuntimeConfig::default());
    let app = Server::new(agent.clone()).router();
    let mut session = agent.create_session(workspace.path().to_path_buf()).await.unwrap();
    run(&agent, &mut session, "history").await;
    let history_end = last_sequence(&*store, session.id).await;
    let resume_from = 3;

    store.mode.store(mode, Ordering::SeqCst);
    let uri = format!("/v1/sessions/{}/stream", session.id);
    let pending = tokio::spawn(app.oneshot(stream_request(&uri, Some(&resume_from.to_string()))));
    tokio::time::timeout(Duration::from_secs(5), store.entered.notified()).await.unwrap();

    // The subscription exists and the history read is frozen: this run lands
    // squarely inside the handoff window.
    run(&agent, &mut session, "during handoff").await;
    let handoff_end = last_sequence(&*store, session.id).await;
    assert!(handoff_end > history_end + 40);
    store.release.notify_one();
    let mut reader = SseReader::new(pending.await.unwrap().unwrap());

    // And one more run once the stream is purely live.
    run(&agent, &mut session, "after handoff").await;
    let end = last_sequence(&*store, session.id).await;

    let mut frames = Vec::new();
    while frames.last().map(common::Frame::sequence) != Some(end) {
        let frame = reader.next().await;
        assert!(!frame.is("resync") && !frame.is("stream_error"), "{frame:?}");
        frames.push(frame);
    }
    assert_contiguous(&frames, resume_from + 1, end);
}

#[tokio::test]
async fn events_committed_before_the_history_read_are_not_duplicated() {
    // History already contains the run, and the live channel holds it too.
    handoff_delivers_everything_once(PAUSE_BEFORE_SNAPSHOT).await;
}

#[tokio::test]
async fn events_committed_after_the_history_read_are_not_lost() {
    // History is stale; the run is only on the live channel.
    handoff_delivers_everything_once(PAUSE_AFTER_SNAPSHOT).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_resumes_during_a_run_never_gap_or_repeat() {
    let provider = Arc::new(ScriptedProvider::new([chatty_response(600)]));
    let fixture = Fixture::new(provider);
    let mut session = fixture.create_session().await;
    let id = session.id;
    let agent = fixture.agent.clone();
    let running = tokio::spawn(async move { run(&agent, &mut session, "talk a lot").await });

    // Connect repeatedly while events are being produced, each time resuming
    // from wherever the previous connection got to.
    let uri = format!("/v1/sessions/{id}/stream");
    let mut cursor = 0;
    let mut connections = 0;
    let mut finished = false;
    while !finished {
        let mut reader =
            SseReader::new(fixture.send(stream_request(&uri, Some(&cursor.to_string()))).await);
        connections += 1;
        for _ in 0..37 {
            let frame = reader.next().await;
            assert_eq!(frame.sequence(), cursor + 1, "connection {connections}");
            cursor += 1;
            if frame.is("run_finished") {
                finished = true;
                break;
            }
        }
    }
    running.await.unwrap();
    assert_eq!(cursor, last_sequence(&*fixture.store, id).await);
    assert!(connections > 10);
}

#[tokio::test]
async fn a_lagging_subscriber_is_backfilled_from_the_store() {
    // The runtime broadcast channel holds 1024 events; this run emits more
    // than that before the stream is polled even once.
    let provider = Arc::new(ScriptedProvider::new([
        chatty_response(1_500),
        text_response("after", Default::default()),
    ]));
    let fixture = Fixture::new(provider);
    let mut session = fixture.create_session().await;
    let uri = format!("/v1/sessions/{}/stream?after=1", session.id);
    let mut reader = SseReader::new(fixture.send(request("GET", &uri)).await);

    run(&fixture.agent, &mut session, "overflow the channel").await;
    let end = last_sequence(&*fixture.store, session.id).await;
    assert!(end > 1_500);

    let frames = reader.until("run_finished").await;
    assert!(frames.iter().all(|frame| !frame.is("resync")));
    assert_contiguous(&frames, 2, end);

    // The stream is still live after recovering.
    run(&fixture.agent, &mut session, "one more").await;
    assert_eq!(reader.next().await.sequence(), end + 1);
}

#[tokio::test]
async fn the_global_stream_multiplexes_sessions_in_per_session_order() {
    let provider = Arc::new(ScriptedProvider::new([text_response("hi", Default::default())]));
    let fixture = Fixture::new(provider);
    let before = fixture.create_session().await;
    let mut reader = SseReader::new(fixture.send(request("GET", "/v1/events")).await);

    let mut first = fixture.create_session().await;
    let second = fixture.create_session().await;
    run(&fixture.agent, &mut first, "hello").await;

    let frames = reader.until("run_finished").await;
    assert!(frames.iter().all(|frame| frame.id.is_none()), "global frames carry no id");
    let of = |id: SessionId| -> Vec<u64> {
        frames
            .iter()
            .filter(|frame| frame.json()["session_id"] == serde_json::to_value(id).unwrap())
            .map(common::Frame::sequence)
            .collect()
    };
    assert_eq!(of(first.id), (1..=6).collect::<Vec<u64>>());
    assert_eq!(of(second.id), [1]);
    assert!(of(before.id).is_empty(), "events from before the connection are not replayed");
    assert!(frames[0].is("session_created"));
}

#[tokio::test]
async fn the_global_stream_recovers_everything_after_lagging() {
    let fixture = Fixture::new(Arc::new(ScriptedProvider::default()));
    let mut reader = SseReader::new(fixture.send(request("GET", "/v1/events")).await);

    // 1100 one-event sessions overflow the 1024-slot channel before the first poll.
    let mut expected = Vec::new();
    for _ in 0..1_100 {
        expected.push(serde_json::to_value(fixture.create_session().await.id).unwrap());
    }
    let mut seen = Vec::new();
    while seen.len() < expected.len() {
        let frame = reader.next().await;
        assert!(frame.is("session_created"), "{frame:?}");
        assert_eq!(frame.sequence(), 1);
        seen.push(frame.json()["session_id"].clone());
    }
    let sort = |mut values: Vec<Value>| {
        values.sort_by_key(Value::to_string);
        values
    };
    assert_eq!(sort(seen), sort(expected), "each session's event arrives exactly once");

    // Nothing further is pending, and later events still flow.
    let next = fixture.create_session().await;
    let frame = reader.next().await;
    assert_eq!(frame.json()["session_id"], serde_json::to_value(next.id).unwrap());
}

#[tokio::test]
async fn idle_streams_send_keep_alive_comments() {
    let fixture = Fixture::with_config(
        Arc::new(ScriptedProvider::default()),
        ServerConfig { keep_alive_interval: Duration::from_millis(20), ..ServerConfig::default() },
    );
    let session = fixture.create_session().await;
    for uri in [format!("/v1/sessions/{}/stream?after=1", session.id), "/v1/events".to_owned()] {
        let mut reader = SseReader::new(fixture.send(request("GET", &uri)).await);
        let frame = reader.next_any().await.unwrap();
        assert_eq!(frame.comment.as_deref(), Some("keepalive"), "{uri}");
    }
}

#[tokio::test]
async fn invalid_or_unavailable_cursors_are_problem_documents() {
    let fixture = Fixture::new(Arc::new(ScriptedProvider::default()));
    let session = fixture.create_session().await;
    let uri = format!("/v1/sessions/{}/stream", session.id);

    let (status, error) = fixture.get(&format!("{uri}?after=not-a-number")).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(error["code"], "invalid_cursor");
    let (status, error) =
        response_json(fixture.send(stream_request(&uri, Some("abc"))).await).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(error["code"], "invalid_cursor");

    let (status, error) = fixture.get(&format!("{uri}?after=999")).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(error["code"], "resync_required");
    assert_eq!(error["details"]["latest_sequence"], 1);
    assert_eq!(error["details"]["resume_from"], 1);

    let (status, error) = fixture.get(&format!("/v1/sessions/{}/stream", SessionId::new())).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(error["code"], "session_not_found");
    let (status, error) = fixture.get("/v1/sessions/nope/stream").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(error["code"], "invalid_session_id");
}

#[tokio::test]
async fn durable_events_are_replayed_as_json_pages() {
    let provider = Arc::new(ScriptedProvider::new([text_response("done", Default::default())]));
    let fixture = Fixture::new(provider);
    let mut session = fixture.create_session().await;
    run(&fixture.agent, &mut session, "finish").await;
    let uri = format!("/v1/sessions/{}/events", session.id);

    let (status, all) = fixture.get(&uri).await;
    assert_eq!(status, StatusCode::OK, "{all}");
    assert_eq!(all["events"].as_array().unwrap().len(), 6);
    assert_eq!(all["latest_sequence"], 6);
    assert_eq!(all["next_after"], 6);
    assert_eq!(all["has_more"], false);

    let mut collected = Vec::new();
    let mut after = 0;
    loop {
        let (status, page) = fixture.get(&format!("{uri}?after={after}&limit=4")).await;
        assert_eq!(status, StatusCode::OK, "{page}");
        collected.extend(page["events"].as_array().unwrap().iter().cloned());
        after = page["next_after"].as_u64().unwrap();
        if page["has_more"] == false {
            break;
        }
    }
    assert_eq!(Value::Array(collected), all["events"]);

    // Polling from the head is an empty page that keeps the cursor.
    let (status, tail) = fixture.get(&format!("{uri}?after=6")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(tail["events"], serde_json::json!([]));
    assert_eq!(tail["next_after"], 6);

    for (query, status, code) in [
        ("after=7", StatusCode::CONFLICT, "resync_required"),
        ("after=x", StatusCode::BAD_REQUEST, "invalid_cursor"),
        ("limit=0", StatusCode::BAD_REQUEST, "invalid_query"),
        ("limit=x", StatusCode::BAD_REQUEST, "invalid_query"),
    ] {
        let (actual, error) = fixture.get(&format!("{uri}?{query}")).await;
        assert_eq!(actual, status, "{query}");
        assert_eq!(error["code"], code, "{query}");
    }
}

#[tokio::test]
async fn the_events_path_still_streams_for_event_source_clients() {
    let fixture = Fixture::new(Arc::new(ScriptedProvider::default()));
    let session = fixture.create_session().await;
    let request = Request::builder()
        .uri(format!("/v1/sessions/{}/events?after=0", session.id))
        .header("accept", "text/event-stream")
        .body(Body::empty())
        .unwrap();
    let mut reader = SseReader::new(fixture.send(request).await);
    let frame = reader.next().await;
    assert!(frame.is("session_created"));
    assert_eq!(frame.id.as_deref(), Some("1"));
}
