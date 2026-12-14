//! In-process fake MCP servers shared by the integration tests.
#![allow(dead_code)]

use std::{
    collections::{BTreeMap, BTreeSet},
    convert::Infallible,
    net::SocketAddr,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};

use axum::{
    Router,
    body::Bytes,
    extract::State,
    http::{HeaderMap, StatusCode, header},
    response::{
        IntoResponse, Response,
        sse::{Event, Sse},
    },
    routing::{get, post},
};
use harness_mcp::{McpClient, McpConfig};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader},
    sync::{Notify, broadcast, mpsc},
    task::JoinHandle,
    time,
};

pub const WAIT: Duration = Duration::from_secs(5);

/// A scripted stdio-style server on one end of an in-memory pipe.
pub struct FakeServer<S> {
    reader: BufReader<tokio::io::ReadHalf<S>>,
    writer: tokio::io::WriteHalf<S>,
}

impl<S> FakeServer<S>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    pub fn new(stream: S) -> Self {
        let (reader, writer) = tokio::io::split(stream);
        Self { reader: BufReader::new(reader), writer }
    }

    pub async fn handshake(&mut self) {
        self.handshake_with(json!({
            "protocolVersion": "2025-06-18",
            "capabilities": {
                "tools": { "listChanged": true },
                "resources": {},
                "prompts": {},
                "logging": {}
            },
            "serverInfo": { "name": "fake-server", "version": "1.2.3" },
            "instructions": "Use the fake tools carefully."
        }))
        .await;
        let initialized = self.read().await;
        assert_eq!(initialized["method"], "notifications/initialized");
        assert!(initialized.get("id").is_none());
    }

    /// Answer `initialize` with `result` without waiting for the initialized notification.
    pub async fn handshake_with(&mut self, result: Value) {
        let request = self.read().await;
        assert_eq!(request["method"], "initialize");
        assert_eq!(request["params"]["protocolVersion"], "2025-06-18");
        assert_eq!(request["params"]["clientInfo"]["name"], "harness");
        assert!(request["params"]["capabilities"].is_object());
        self.respond(request["id"].clone(), result).await;
    }

    pub async fn read(&mut self) -> Value {
        let mut bytes = Vec::new();
        let read = time::timeout(WAIT, self.reader.read_until(b'\n', &mut bytes))
            .await
            .expect("fake server timed out waiting for client")
            .unwrap();
        assert_ne!(read, 0, "client closed its request stream");
        serde_json::from_slice(&bytes).unwrap()
    }

    /// Whether the client closed its side of the stream.
    pub async fn at_end(&mut self) -> bool {
        let mut bytes = Vec::new();
        matches!(time::timeout(WAIT, self.reader.read_until(b'\n', &mut bytes)).await, Ok(Ok(0)))
    }

    pub async fn request(&mut self, method: &str) -> Value {
        let request = self.read().await;
        assert_eq!(request["jsonrpc"], "2.0");
        assert_eq!(request["method"], method, "unexpected message {request}");
        request
    }

    pub async fn respond(&mut self, id: Value, result: Value) {
        self.send(json!({ "jsonrpc": "2.0", "id": id, "result": result })).await;
    }

    pub async fn notify(&mut self, method: &str, params: Value) {
        self.send(json!({ "jsonrpc": "2.0", "method": method, "params": params })).await;
    }

    pub async fn send(&mut self, message: Value) {
        self.send_raw(&serde_json::to_vec(&message).unwrap()).await;
    }

    pub async fn send_raw(&mut self, line: &[u8]) {
        self.writer.write_all(line).await.unwrap();
        self.writer.write_all(b"\n").await.unwrap();
        self.writer.flush().await.unwrap();
    }

    /// Write bytes with no line ending.
    pub async fn send_partial(&mut self, bytes: &[u8]) {
        self.writer.write_all(bytes).await.unwrap();
        self.writer.flush().await.unwrap();
    }

    pub async fn try_send_partial(&mut self, bytes: &[u8]) -> bool {
        self.writer.write_all(bytes).await.is_ok()
    }

    /// Write without panicking when the client has already gone away.
    pub async fn try_send_raw(&mut self, line: &[u8]) -> bool {
        self.writer.write_all(line).await.is_ok() && self.writer.write_all(b"\n").await.is_ok()
    }
}

pub fn test_config() -> McpConfig {
    McpConfig { request_timeout: Duration::from_secs(2), ..McpConfig::default() }
}

pub async fn connected(config: McpConfig) -> (McpClient, FakeServer<tokio::io::DuplexStream>) {
    let (client_stream, server_stream) = tokio::io::duplex(16 * 1024);
    let (client_reader, client_writer) = tokio::io::split(client_stream);
    let mut server = FakeServer::new(server_stream);
    let client = tokio::spawn(McpClient::connect(client_reader, client_writer, config));
    server.handshake().await;
    let client = client.await.unwrap().unwrap();
    (client, server)
}

pub fn text_result(text: &str) -> Value {
    json!({
        "content": [{ "type": "text", "text": text }],
        "structuredContent": { "ok": true },
        "isError": false
    })
}

pub fn tool_json(name: &str) -> Value {
    json!({
        "name": name,
        "description": format!("Fake {name} tool"),
        "inputSchema": {
            "type": "object",
            "properties": { "text": { "type": "string" } }
        }
    })
}

/// Poll `condition` until it holds, failing the test if it never does.
pub async fn eventually(what: &str, mut condition: impl FnMut() -> bool) {
    let deadline = time::Instant::now() + WAIT;
    while !condition() {
        assert!(time::Instant::now() < deadline, "timed out waiting until {what}");
        time::sleep(Duration::from_millis(10)).await;
    }
}

/// A line-oriented MCP server. It relies on the client writing `"jsonrpc"` then `"id"` first.
/// `$1` is a scratch directory. `$2` is a mode: `exit` leaves when stdin closes, `linger` ignores
/// stdin closing, and `die-after-list` exits right after answering `tools/list`.
pub const SH_SERVER: &str = r#"
echo "sh-server starting in $(pwd)" >&2
echo "$$" > "$1/pid"
echo start >> "$1/starts"
reply() { printf '{"jsonrpc":"2.0","id":%s,"result":%s}\n' "$1" "$2"; }
while IFS= read -r line; do
  id=$(printf '%s\n' "$line" | sed -n 's/^{"jsonrpc":"2.0","id":\([0-9][0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"initialize"'*)
      reply "$id" '{"protocolVersion":"2025-06-18","capabilities":{"tools":{}},"serverInfo":{"name":"sh-server","version":"1"}}' ;;
    *'"method":"tools/list"'*)
      reply "$id" '{"tools":[{"name":"echo","inputSchema":{"type":"object"}},{"name":"crash","inputSchema":{"type":"object"}}]}'
      if [ "$2" = "die-after-list" ]; then
        echo "fatal: dying after tools/list" >&2
        exit 1
      fi ;;
    *'"name":"crash"'*)
      echo "fatal: crashing on request" >&2
      exit 3 ;;
    *'"method":"tools/call"'*)
      reply "$id" "{\"content\":[{\"type\":\"text\",\"text\":\"manifest=${CARGO_MANIFEST_DIR:-unset} greeting=$GREETING cwd=$(pwd)\"}]}" ;;
    *'"method":"ping"'*)
      reply "$id" '{}' ;;
  esac
done
if [ "$2" = "linger" ]; then
  exec sleep 600
fi
echo "clean" > "$1/exited"
"#;

// ---------------------------------------------------------------------------------------------
// HTTP mock servers
// ---------------------------------------------------------------------------------------------

/// One HTTP request the mock server received.
#[derive(Clone, Debug)]
pub struct Recorded {
    pub http_method: String,
    pub headers: BTreeMap<String, String>,
    pub body: Value,
}

impl Recorded {
    pub fn rpc_method(&self) -> &str {
        self.body["method"].as_str().unwrap_or_default()
    }

    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).map(String::as_str)
    }
}

/// Behaviour switches and observations for [`MockHttpServer`] and [`MockSseServer`].
pub struct MockState {
    pub name: String,
    /// Answer requests with an event stream instead of a JSON body.
    pub respond_with_sse: AtomicBool,
    pub issue_sessions: AtomicBool,
    pub offer_event_stream: AtomicBool,
    /// When set, requests must carry exactly this `Authorization` header.
    pub required_authorization: Mutex<Option<String>>,
    pub protocol_version: Mutex<String>,
    pub tools: Mutex<Vec<Value>>,
    pub resources: Mutex<Vec<Value>>,
    pub sessions: Mutex<BTreeSet<String>>,
    pub sessions_created: AtomicU64,
    pub recorded: Mutex<Vec<Recorded>>,
    /// Messages pushed here are delivered on the server-initiated event stream.
    pub push: broadcast::Sender<Value>,
    /// How many server-initiated event streams are currently open.
    pub open_streams: AtomicU64,
}

impl MockState {
    pub fn new(name: &str) -> Arc<Self> {
        Arc::new(Self {
            name: name.to_owned(),
            respond_with_sse: AtomicBool::new(false),
            issue_sessions: AtomicBool::new(true),
            offer_event_stream: AtomicBool::new(true),
            required_authorization: Mutex::new(None),
            protocol_version: Mutex::new("2025-06-18".to_owned()),
            tools: Mutex::new(vec![tool_json("echo"), tool_json("slow"), tool_json("fail")]),
            resources: Mutex::new(vec![json!({
                "uri": "memo://greeting", "name": "greeting", "mimeType": "text/plain"
            })]),
            sessions: Mutex::new(BTreeSet::new()),
            sessions_created: AtomicU64::new(0),
            recorded: Mutex::new(Vec::new()),
            push: broadcast::channel(64).0,
            open_streams: AtomicU64::new(0),
        })
    }

    pub fn recorded(&self) -> Vec<Recorded> {
        self.recorded.lock().unwrap().clone()
    }

    pub fn rpc_methods(&self) -> Vec<String> {
        self.recorded().iter().map(|request| request.rpc_method().to_owned()).collect()
    }

    pub fn count(&self, rpc_method: &str) -> usize {
        self.recorded().iter().filter(|request| request.rpc_method() == rpc_method).count()
    }

    /// Make every existing session unknown, as a restarted server would.
    pub fn forget_sessions(&self) {
        self.sessions.lock().unwrap().clear();
    }

    pub fn set_tools(&self, names: &[&str]) {
        *self.tools.lock().unwrap() = names.iter().map(|name| tool_json(name)).collect();
    }

    fn record(&self, http_method: &str, headers: &HeaderMap, body: &[u8]) -> Recorded {
        let recorded = Recorded {
            http_method: http_method.to_owned(),
            headers: headers
                .iter()
                .map(|(name, value)| {
                    (name.as_str().to_owned(), value.to_str().unwrap_or_default().to_owned())
                })
                .collect(),
            body: serde_json::from_slice(body).unwrap_or(Value::Null),
        };
        self.recorded.lock().unwrap().push(recorded.clone());
        recorded
    }

    fn authorized(&self, headers: &HeaderMap) -> bool {
        match &*self.required_authorization.lock().unwrap() {
            Some(expected) => {
                headers.get(header::AUTHORIZATION).and_then(|value| value.to_str().ok())
                    == Some(expected.as_str())
            }
            None => true,
        }
    }

    /// Messages to send before the response, then the response itself.
    async fn answer(&self, request: &Value) -> (Vec<Value>, Value) {
        let id = request["id"].clone();
        let result = |result: Value| json!({ "jsonrpc": "2.0", "id": id, "result": result });
        let method = request["method"].as_str().unwrap_or_default();
        let response = match method {
            "initialize" => result(json!({
                "protocolVersion": *self.protocol_version.lock().unwrap(),
                "capabilities": { "tools": { "listChanged": true }, "resources": {} },
                "serverInfo": { "name": self.name, "version": "0.0.1" },
                "instructions": format!("instructions from {}", self.name)
            })),
            "ping" => result(json!({})),
            "tools/list" => result(json!({ "tools": *self.tools.lock().unwrap() })),
            "resources/list" => result(json!({ "resources": *self.resources.lock().unwrap() })),
            "resources/templates/list" => result(json!({ "resourceTemplates": [
                { "uriTemplate": "memo://{name}", "name": "memo" }
            ] })),
            "resources/read" => {
                let uri = request["params"]["uri"].as_str().unwrap_or_default();
                if uri == "memo://greeting" {
                    result(json!({ "contents": [
                        { "uri": uri, "mimeType": "text/plain", "text": format!("hello from {}", self.name) }
                    ] }))
                } else {
                    json!({ "jsonrpc": "2.0", "id": id, "error": {
                        "code": -32002, "message": format!("resource not found: {uri}")
                    } })
                }
            }
            "tools/call" => {
                let arguments = &request["params"]["arguments"];
                match request["params"]["name"].as_str().unwrap_or_default() {
                    "slow" => {
                        time::sleep(Duration::from_secs(60)).await;
                        result(text_result("finally"))
                    }
                    "fail" => result(json!({
                        "content": [{ "type": "text", "text": "it broke" }],
                        "isError": true
                    })),
                    "progress" => {
                        let token = request["params"]["_meta"]["progressToken"].clone();
                        let progress = json!({
                            "jsonrpc": "2.0",
                            "method": "notifications/progress",
                            "params": { "progressToken": token, "progress": 1, "total": 2 }
                        });
                        return (vec![progress], result(text_result("progressed")));
                    }
                    name => result(text_result(&format!(
                        "{}:{name}:{}",
                        self.name,
                        arguments["text"].as_str().unwrap_or_default()
                    ))),
                }
            }
            other => json!({ "jsonrpc": "2.0", "id": id, "error": {
                "code": -32601, "message": format!("method not found: {other}")
            } }),
        };
        (Vec::new(), response)
    }
}

/// A Streamable HTTP MCP server listening on a loopback port.
pub struct MockHttpServer {
    pub state: Arc<MockState>,
    pub address: SocketAddr,
    shutdown: Arc<Notify>,
    task: JoinHandle<()>,
}

impl MockHttpServer {
    pub async fn start(name: &str) -> Self {
        let state = MockState::new(name);
        let router = Router::new()
            .route("/mcp", post(streamable_post).get(streamable_get).delete(streamable_delete))
            .with_state(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let shutdown = Arc::new(Notify::new());
        let signal = shutdown.clone();
        let task = tokio::spawn(async move {
            axum::serve(listener, router)
                .with_graceful_shutdown(async move { signal.notified().await })
                .await
                .unwrap();
        });
        Self { state, address, shutdown, task }
    }

    pub fn url(&self) -> String {
        format!("http://{}/mcp", self.address)
    }

    /// Stop listening and close idle connections, as if the server had been shut down.
    pub fn stop(&self) {
        self.shutdown.notify_one();
    }
}

impl Drop for MockHttpServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn session_of(headers: &HeaderMap) -> Option<String> {
    headers.get("mcp-session-id").and_then(|value| value.to_str().ok()).map(str::to_owned)
}

/// `None` when the request may proceed, otherwise the rejection to send.
fn check_session(state: &MockState, headers: &HeaderMap) -> Option<Response> {
    if !state.issue_sessions.load(Ordering::SeqCst) {
        return None;
    }
    match session_of(headers) {
        None => Some((StatusCode::BAD_REQUEST, "missing Mcp-Session-Id").into_response()),
        Some(session) if !state.sessions.lock().unwrap().contains(&session) => {
            Some((StatusCode::NOT_FOUND, "unknown session").into_response())
        }
        Some(_) => None,
    }
}

async fn streamable_post(
    State(state): State<Arc<MockState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let recorded = state.record("POST", &headers, &body);
    if !state.authorized(&headers) {
        return (StatusCode::UNAUTHORIZED, "invalid or missing credentials").into_response();
    }
    let request = recorded.body;
    let is_initialize = request["method"] == "initialize";
    if !is_initialize {
        if let Some(rejection) = check_session(&state, &headers) {
            return rejection;
        }
    }
    if request.get("id").is_none() {
        return StatusCode::ACCEPTED.into_response();
    }
    let mut response_headers = HeaderMap::new();
    if is_initialize && state.issue_sessions.load(Ordering::SeqCst) {
        let session = format!("session-{}", state.sessions_created.fetch_add(1, Ordering::SeqCst));
        state.sessions.lock().unwrap().insert(session.clone());
        response_headers.insert("mcp-session-id", session.parse().unwrap());
    }
    if state.respond_with_sse.load(Ordering::SeqCst) {
        let stream = async_stream::stream! {
            // An SSE comment and an unrelated event type must both be ignored by clients.
            yield Ok::<_, Infallible>(Event::default().comment("stream open"));
            yield Ok(Event::default().event("keepalive").data("{}"));
            let (before, response) = state.answer(&request).await;
            for message in before {
                yield Ok(Event::default().data(message.to_string()));
            }
            yield Ok(Event::default().event("message").id("r1").data(response.to_string()));
        };
        (response_headers, Sse::new(stream)).into_response()
    } else {
        let (_, response) = state.answer(&request).await;
        (response_headers, axum::Json(response)).into_response()
    }
}

struct StreamCounter(Arc<MockState>);

impl Drop for StreamCounter {
    fn drop(&mut self) {
        self.0.open_streams.fetch_sub(1, Ordering::SeqCst);
    }
}

async fn streamable_get(State(state): State<Arc<MockState>>, headers: HeaderMap) -> Response {
    state.record("GET", &headers, b"null");
    if !state.offer_event_stream.load(Ordering::SeqCst) {
        return StatusCode::METHOD_NOT_ALLOWED.into_response();
    }
    if let Some(rejection) = check_session(&state, &headers) {
        return rejection;
    }
    let mut pushed = state.push.subscribe();
    state.open_streams.fetch_add(1, Ordering::SeqCst);
    let counter = StreamCounter(state.clone());
    let stream = async_stream::stream! {
        let _counter = counter;
        let mut sequence = 0_u64;
        while let Ok(message) = pushed.recv().await {
            sequence += 1;
            yield Ok::<_, Infallible>(
                Event::default().id(format!("e{sequence}")).data(message.to_string()),
            );
        }
    };
    Sse::new(stream).into_response()
}

async fn streamable_delete(State(state): State<Arc<MockState>>, headers: HeaderMap) -> Response {
    state.record("DELETE", &headers, b"null");
    if let Some(session) = session_of(&headers) {
        state.sessions.lock().unwrap().remove(&session);
    }
    StatusCode::OK.into_response()
}

/// A legacy HTTP+SSE MCP server (protocol 2024-11-05) listening on a loopback port.
pub struct MockSseServer {
    pub state: Arc<MockState>,
    pub address: SocketAddr,
    /// Dropping every stream sender ends the event stream, as a crashing server would.
    streams: Arc<Mutex<Vec<mpsc::Sender<Value>>>>,
    endpoint: Arc<Mutex<String>>,
    task: JoinHandle<()>,
}

#[derive(Clone)]
struct SseContext {
    state: Arc<MockState>,
    streams: Arc<Mutex<Vec<mpsc::Sender<Value>>>>,
    endpoint: Arc<Mutex<String>>,
}

impl MockSseServer {
    pub async fn start(name: &str) -> Self {
        let state = MockState::new(name);
        *state.protocol_version.lock().unwrap() = "2024-11-05".to_owned();
        let streams = Arc::new(Mutex::new(Vec::new()));
        let endpoint = Arc::new(Mutex::new("/messages?sessionId=legacy-1".to_owned()));
        let context = SseContext {
            state: state.clone(),
            streams: streams.clone(),
            endpoint: endpoint.clone(),
        };
        let router = Router::new()
            .route("/sse", get(legacy_stream))
            .route("/messages", post(legacy_post))
            .with_state(context);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let task = tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });
        Self { state, address, streams, endpoint, task }
    }

    pub fn url(&self) -> String {
        format!("http://{}/sse", self.address)
    }

    /// Change what the `endpoint` event announces to clients that connect afterwards.
    pub fn announce_endpoint(&self, endpoint: &str) {
        *self.endpoint.lock().unwrap() = endpoint.to_owned();
    }

    /// Send a server-initiated message on every open stream.
    pub async fn push(&self, message: Value) {
        let streams = self.streams.lock().unwrap().clone();
        for stream in streams {
            let _ = stream.send(message.clone()).await;
        }
    }

    /// End every open event stream.
    pub fn close_streams(&self) {
        self.streams.lock().unwrap().clear();
    }
}

impl Drop for MockSseServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn legacy_stream(State(context): State<SseContext>, headers: HeaderMap) -> Response {
    context.state.record("GET", &headers, b"null");
    if !context.state.authorized(&headers) {
        return (StatusCode::UNAUTHORIZED, "invalid or missing credentials").into_response();
    }
    let (sender, mut receiver) = mpsc::channel::<Value>(64);
    context.streams.lock().unwrap().push(sender);
    let endpoint = context.endpoint.lock().unwrap().clone();
    let stream = async_stream::stream! {
        yield Ok::<_, Infallible>(Event::default().event("endpoint").data(endpoint));
        while let Some(message) = receiver.recv().await {
            yield Ok(Event::default().event("message").data(message.to_string()));
        }
    };
    Sse::new(stream).into_response()
}

async fn legacy_post(
    State(context): State<SseContext>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let recorded = context.state.record("POST", &headers, &body);
    if !context.state.authorized(&headers) {
        return (StatusCode::UNAUTHORIZED, "invalid or missing credentials").into_response();
    }
    let request = recorded.body;
    if request.get("id").is_some() {
        let state = context.state.clone();
        let streams = context.streams.clone();
        tokio::spawn(async move {
            let (before, response) = state.answer(&request).await;
            let targets = streams.lock().unwrap().clone();
            for message in before.into_iter().chain([response]) {
                for stream in &targets {
                    let _ = stream.send(message.clone()).await;
                }
            }
        });
    }
    StatusCode::ACCEPTED.into_response()
}
