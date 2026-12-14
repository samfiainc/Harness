//! The Streamable HTTP transport (MCP 2025-03-26 and later).
//!
//! Every client message is a POST. The server answers a request either with one JSON body or
//! with an event stream that ends with the response; both are handled. A session ID issued at
//! initialization is echoed on every later request, and when the server forgets the session
//! (HTTP 404) the transport transparently initializes a new one and retries. An optional GET
//! event stream carries messages the server initiates on its own.
//!
//! Authentication is limited to static headers from configuration. OAuth 2.1 authorization
//! (protected-resource metadata discovery, dynamic client registration, token refresh) is future
//! work; a 401 is reported with a hint rather than starting an authorization flow.

use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
    time::Duration,
};

use futures::StreamExt;
use reqwest::{
    Method, StatusCode,
    header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue},
};
use serde_json::{Value, json};
use tokio::{
    sync::{mpsc, watch},
    task::{AbortHandle, JoinSet},
    time,
};
use tokio_util::sync::CancellationToken;

use super::{
    Frame, FrameKind, Incoming, Transport, TransportGuard,
    events::{describe, sse_events},
    excerpt, lock,
};
use crate::{McpError, ServerNotification};

pub(crate) const SESSION_HEADER: &str = "mcp-session-id";
pub(crate) const PROTOCOL_VERSION_HEADER: &str = "mcp-protocol-version";
const LAST_EVENT_ID_HEADER: &str = "last-event-id";
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_STREAM_FAILURES: u32 = 5;
const MAX_STREAM_RETRY_DELAY: Duration = Duration::from_secs(30);
const MAX_ERROR_BODY_BYTES: usize = 512;

#[derive(Clone, Debug)]
pub(crate) struct HttpOptions {
    pub url: String,
    pub headers: BTreeMap<String, String>,
    pub max_message_bytes: usize,
    pub outbound_capacity: usize,
    pub inbound_capacity: usize,
    /// Budget for deliveries that produce no response to wait for (notifications, responses).
    pub request_timeout: Duration,
    /// Whether to open the optional GET stream for server-initiated messages.
    pub open_event_stream: bool,
}

pub(crate) struct HttpShared {
    client: reqwest::Client,
    url: reqwest::Url,
    session: Mutex<Option<String>>,
    negotiated_version: Mutex<Option<String>>,
    initialize_frame: Mutex<Option<Frame>>,
    initialized_frame: Mutex<Option<Frame>>,
    /// Serializes session re-establishment.
    renewal: tokio::sync::Mutex<()>,
    /// Incremented each time a session is established, so concurrent requests that all saw the
    /// old session expire renew it only once.
    epoch: watch::Sender<u64>,
    inbound: mpsc::Sender<Incoming>,
    max_message_bytes: usize,
    request_timeout: Duration,
}

enum PostFailure {
    SessionExpired,
    Error(McpError),
}

impl From<McpError> for PostFailure {
    fn from(error: McpError) -> Self {
        Self::Error(error)
    }
}

/// Build an HTTP client that sends the configured static headers on every request.
pub(crate) fn build_client(
    headers: &BTreeMap<String, String>,
) -> Result<reqwest::Client, McpError> {
    let mut default_headers = HeaderMap::new();
    for (name, value) in headers {
        let header_name = HeaderName::from_bytes(name.as_bytes())
            .map_err(|_| McpError::Configuration(format!("invalid HTTP header name {name:?}")))?;
        let mut header_value = HeaderValue::from_str(value).map_err(|_| {
            McpError::Configuration(format!("HTTP header {name:?} has an invalid value"))
        })?;
        header_value.set_sensitive(header_name == AUTHORIZATION);
        default_headers.insert(header_name, header_value);
    }
    reqwest::Client::builder()
        .default_headers(default_headers)
        .user_agent(concat!("harness-mcp/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(CONNECT_TIMEOUT)
        .build()
        .map_err(|error| McpError::Transport(describe(error)))
}

pub(crate) fn parse_url(url: &str) -> Result<reqwest::Url, McpError> {
    let parsed = reqwest::Url::parse(url)
        .map_err(|error| McpError::Configuration(format!("invalid MCP server URL: {error}")))?;
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
        return Err(McpError::Configuration(
            "MCP server URL must be an http:// or https:// URL with a host".into(),
        ));
    }
    Ok(parsed)
}

/// Start the transport. No request is made until the client sends `initialize`.
pub(crate) fn connect(options: HttpOptions) -> Result<Transport, McpError> {
    let client = build_client(&options.headers)?;
    let url = parse_url(&options.url)?;
    let cancel = CancellationToken::new();
    let (outbound, outbound_rx) = mpsc::channel(options.outbound_capacity);
    let (inbound_tx, inbound) = mpsc::channel(options.inbound_capacity);
    let shared = Arc::new(HttpShared {
        client,
        url,
        session: Mutex::new(None),
        negotiated_version: Mutex::new(None),
        initialize_frame: Mutex::new(None),
        initialized_frame: Mutex::new(None),
        renewal: tokio::sync::Mutex::new(()),
        epoch: watch::Sender::new(0),
        inbound: inbound_tx,
        max_message_bytes: options.max_message_bytes,
        request_timeout: options.request_timeout,
    });
    let task =
        tokio::spawn(run(shared.clone(), outbound_rx, cancel.clone(), options.open_event_stream));
    let mut guard = TransportGuard::new(cancel, vec![task]);
    guard.http = Some(shared);
    Ok(Transport { outbound, inbound, guard })
}

async fn run(
    shared: Arc<HttpShared>,
    mut outbound: mpsc::Receiver<Frame>,
    cancel: CancellationToken,
    open_event_stream: bool,
) {
    // Dropping the set (when this task ends or is aborted) aborts every delivery in flight.
    let mut deliveries = JoinSet::new();
    let mut in_flight: BTreeMap<u64, AbortHandle> = BTreeMap::new();
    let mut event_stream: Option<AbortHandle> = None;
    loop {
        let frame = tokio::select! {
            biased;
            () = cancel.cancelled() => return,
            Some(_) = deliveries.join_next(), if !deliveries.is_empty() => {
                in_flight.retain(|_, delivery| !delivery.is_finished());
                continue;
            }
            frame = outbound.recv() => match frame {
                Some(frame) => frame,
                None => return,
            },
        };
        match frame.kind {
            // Lifecycle messages are delivered in order, before anything else is sent.
            FrameKind::Initialize => {
                *lock(&shared.initialize_frame) = Some(frame.clone());
                shared.deliver_frame(frame).await;
            }
            FrameKind::Initialized => {
                *lock(&shared.initialized_frame) = Some(frame.clone());
                let delivered = match shared.post_with_renewal(&frame).await {
                    Ok(()) => true,
                    Err(error) => {
                        tracing::debug!(%error, "MCP server rejected notifications/initialized");
                        false
                    }
                };
                if delivered && open_event_stream && event_stream.is_none() {
                    event_stream = Some(deliveries.spawn(listen(shared.clone())));
                }
            }
            FrameKind::Request | FrameKind::Notification | FrameKind::Response => {
                // The client has stopped waiting, so stop holding the response stream open. The
                // cancellation notification itself is still delivered, as the spec requires.
                if let Some(delivery) = frame.cancels.and_then(|id| in_flight.remove(&id)) {
                    delivery.abort();
                }
                let id = frame.id;
                let delivery = deliveries.spawn(shared.clone().deliver_frame_owned(frame));
                if let Some(id) = id {
                    in_flight.insert(id, delivery);
                }
            }
        }
    }
}

impl HttpShared {
    async fn deliver_frame_owned(self: Arc<Self>, frame: Frame) {
        self.deliver_frame(frame).await;
    }

    /// POST one frame and report a failure against the request it carried, if any.
    async fn deliver_frame(&self, frame: Frame) {
        if let Err(error) = self.post_with_renewal(&frame).await {
            match frame.id {
                Some(id) => {
                    let _ = self.inbound.send(Incoming::RequestFailed { id, error }).await;
                }
                None => tracing::debug!(%error, kind = ?frame.kind, "MCP HTTP delivery failed"),
            }
        }
    }

    async fn post_with_renewal(&self, frame: &Frame) -> Result<(), McpError> {
        let epoch = *self.epoch.borrow();
        match self.post_once(frame, false).await {
            Ok(()) => Ok(()),
            Err(PostFailure::Error(error)) => Err(error),
            Err(PostFailure::SessionExpired) => {
                self.renew_session(epoch).await?;
                match self.post_once(frame, false).await {
                    Ok(()) => Ok(()),
                    Err(PostFailure::Error(error)) => Err(error),
                    Err(PostFailure::SessionExpired) => Err(McpError::Http {
                        status: StatusCode::NOT_FOUND.as_u16(),
                        message: "the server rejected a freshly created session".into(),
                    }),
                }
            }
        }
    }

    /// Replay the handshake after the server reported that the session no longer exists.
    async fn renew_session(&self, seen_epoch: u64) -> Result<(), McpError> {
        let _renewing = self.renewal.lock().await;
        if *self.epoch.borrow() != seen_epoch {
            return Ok(());
        }
        let (Some(initialize), initialized) =
            (lock(&self.initialize_frame).clone(), lock(&self.initialized_frame).clone())
        else {
            return Err(McpError::Protocol("MCP session expired before it was initialized".into()));
        };
        tracing::debug!("MCP HTTP session expired; initializing a new one");
        *lock(&self.session) = None;
        let flatten = |failure| match failure {
            PostFailure::Error(error) => error,
            PostFailure::SessionExpired => McpError::Http {
                status: StatusCode::NOT_FOUND.as_u16(),
                message: "the server rejected session re-initialization".into(),
            },
        };
        self.post_once(&initialize, true).await.map_err(flatten)?;
        if let Some(initialized) = initialized {
            self.post_once(&initialized, false).await.map_err(flatten)?;
        }
        self.epoch.send_modify(|epoch| *epoch += 1);
        // A new session may be a restarted server; prompt listeners to refresh what they cached.
        let refresh = json!({
            "jsonrpc": "2.0",
            "method": ServerNotification::TOOLS_LIST_CHANGED,
            "params": { "reason": "session re-established" }
        });
        let _ = self.inbound.send(Incoming::Message(refresh)).await;
        Ok(())
    }

    fn request(&self, method: Method) -> reqwest::RequestBuilder {
        let mut request = self.client.request(method, self.url.clone());
        if let Some(session) = lock(&self.session).clone() {
            request = request.header(SESSION_HEADER, session);
        }
        if let Some(version) = lock(&self.negotiated_version).clone() {
            request = request.header(PROTOCOL_VERSION_HEADER, version);
        }
        request
    }

    /// POST `frame` and forward everything the server sends back. When `suppress_response` is
    /// set, the response to `frame` itself is consumed here instead of being forwarded.
    async fn post_once(&self, frame: &Frame, suppress_response: bool) -> Result<(), PostFailure> {
        let is_initialize = frame.kind == FrameKind::Initialize;
        let had_session = lock(&self.session).is_some();
        let mut request = if is_initialize {
            self.client.post(self.url.clone())
        } else {
            self.request(Method::POST)
        }
        .header(CONTENT_TYPE, "application/json")
        .header(ACCEPT, "application/json, text/event-stream")
        .body(frame.bytes.clone());
        if frame.id.is_none() {
            request = request.timeout(self.request_timeout);
        }
        let response =
            request.send().await.map_err(|error| McpError::Transport(describe(error)))?;
        let status = response.status();
        if status == StatusCode::NOT_FOUND && had_session && !is_initialize {
            return Err(PostFailure::SessionExpired);
        }
        if !status.is_success() {
            return Err(http_error(response).await.into());
        }
        if is_initialize {
            let session = response
                .headers()
                .get(SESSION_HEADER)
                .and_then(|value| value.to_str().ok())
                .filter(|value| !value.is_empty())
                .map(str::to_owned);
            *lock(&self.session) = session;
        }
        let Some(id) = frame.id else { return Ok(()) };
        if status == StatusCode::ACCEPTED || status == StatusCode::NO_CONTENT {
            // The server will answer on the GET event stream instead.
            return Ok(());
        }

        let content_type = response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .map(|value| value.split(';').next().unwrap_or_default().trim().to_ascii_lowercase())
            .unwrap_or_default();
        match content_type.as_str() {
            "text/event-stream" => {
                let mut events = sse_events(response, self.max_message_bytes);
                while let Some(event) = events.next().await {
                    let event = event?;
                    if event.data.is_empty() || !matches!(event.event.as_str(), "" | "message") {
                        continue;
                    }
                    if self.forward(frame, id, event.data.as_bytes(), suppress_response).await? {
                        return Ok(());
                    }
                }
                Err(McpError::Transport(
                    "the server closed the response stream before answering the request".into(),
                )
                .into())
            }
            "application/json" => {
                let body = read_body(response, self.max_message_bytes).await?;
                if self.forward(frame, id, &body, suppress_response).await? {
                    Ok(())
                } else {
                    Err(McpError::Protocol(
                        "the server's JSON response did not answer the request".into(),
                    )
                    .into())
                }
            }
            other => Err(McpError::Protocol(format!(
                "the server answered with unsupported content type {other:?}; expected \
                 application/json or text/event-stream"
            ))
            .into()),
        }
    }

    /// Forward one received payload. Returns whether it contained the response to request `id`.
    async fn forward(
        &self,
        frame: &Frame,
        id: u64,
        payload: &[u8],
        suppress_response: bool,
    ) -> Result<bool, McpError> {
        let message: Value = match serde_json::from_slice(payload) {
            Ok(message) => message,
            Err(error) => {
                self.send(Incoming::Malformed(format!("{error}: {}", excerpt(payload)))).await?;
                return Ok(false);
            }
        };
        let answer = match &message {
            Value::Array(batch) => batch.iter().find(|item| answers(item, id)),
            single => Some(single).filter(|single| answers(single, id)),
        };
        let answered = answer.is_some();
        if let (FrameKind::Initialize, Some(answer)) = (frame.kind, answer) {
            let version = answer
                .pointer("/result/protocolVersion")
                .and_then(Value::as_str)
                .map(str::to_owned);
            *lock(&self.negotiated_version) = version;
        }
        if !(answered && suppress_response) {
            self.send(Incoming::Message(message)).await?;
        }
        Ok(answered)
    }

    async fn send(&self, incoming: Incoming) -> Result<(), McpError> {
        self.inbound
            .send(incoming)
            .await
            .map_err(|_| McpError::Closed("the client stopped listening".into()))
    }

    /// Tell the server the session is over. Best effort: servers may answer 405.
    pub(crate) async fn terminate(&self, limit: Duration) {
        if lock(&self.session).is_none() {
            return;
        }
        let _ = time::timeout(limit, self.request(Method::DELETE).send()).await;
    }
}

fn answers(message: &Value, id: u64) -> bool {
    message.get("method").is_none() && message.get("id").and_then(Value::as_u64) == Some(id)
}

/// Hold the optional GET stream open, resuming after interruptions and waiting for a new session
/// when the current one expires. Returns for good when the server does not offer the stream.
async fn listen(shared: Arc<HttpShared>) {
    let mut epoch = shared.epoch.subscribe();
    let mut last_event_id: Option<String> = None;
    let mut retry_delay = Duration::from_secs(1);
    let mut failures = 0_u32;
    'connect: loop {
        epoch.borrow_and_update();
        let mut request = shared.request(Method::GET).header(ACCEPT, "text/event-stream");
        if let Some(id) = &last_event_id {
            request = request.header(LAST_EVENT_ID_HEADER, id);
        }
        match request.send().await {
            Ok(response) if response.status() == StatusCode::NOT_FOUND => {
                // The session is gone. A request will notice and renew it.
                last_event_id = None;
                if epoch.changed().await.is_err() {
                    return;
                }
                continue;
            }
            Ok(response) if response.status().is_success() => {
                let mut events = sse_events(response, shared.max_message_bytes);
                loop {
                    let event = tokio::select! {
                        biased;
                        renewed = epoch.changed() => {
                            if renewed.is_err() {
                                return;
                            }
                            // This stream belongs to the session that was just replaced.
                            last_event_id = None;
                            failures = 0;
                            continue 'connect;
                        }
                        event = events.next() => event,
                    };
                    let Some(Ok(event)) = event else { break };
                    failures = 0;
                    if !event.id.is_empty() {
                        last_event_id = Some(event.id);
                    }
                    if let Some(retry) = event.retry {
                        retry_delay = retry.min(MAX_STREAM_RETRY_DELAY);
                    }
                    if event.data.is_empty() || !matches!(event.event.as_str(), "" | "message") {
                        continue;
                    }
                    let incoming = match serde_json::from_str(&event.data) {
                        Ok(message) => Incoming::Message(message),
                        Err(error) => Incoming::Malformed(format!(
                            "{error}: {}",
                            excerpt(event.data.as_bytes())
                        )),
                    };
                    if shared.send(incoming).await.is_err() {
                        return;
                    }
                }
            }
            // 405 Method Not Allowed (or anything else): the server offers no such stream.
            Ok(_) => return,
            Err(error) => tracing::debug!(error = %describe(error), "MCP event stream failed"),
        }
        failures += 1;
        if failures > MAX_STREAM_FAILURES {
            tracing::debug!("giving up on the MCP server event stream after repeated failures");
            return;
        }
        time::sleep(retry_delay.saturating_mul(failures).min(MAX_STREAM_RETRY_DELAY)).await;
    }
}

/// Read a response body, refusing to buffer more than `max_bytes`.
pub(crate) async fn read_body(
    response: reqwest::Response,
    max_bytes: usize,
) -> Result<Vec<u8>, McpError> {
    if let Some(length) = response.content_length() {
        let size = usize::try_from(length).unwrap_or(usize::MAX);
        if size > max_bytes {
            return Err(McpError::MessageTooLarge { size, max: max_bytes });
        }
    }
    let mut body = Vec::new();
    let mut chunks = response.bytes_stream();
    while let Some(chunk) = chunks.next().await {
        let chunk = chunk.map_err(|error| McpError::Transport(describe(error)))?;
        let size = body.len().saturating_add(chunk.len());
        if size > max_bytes {
            return Err(McpError::MessageTooLarge { size, max: max_bytes });
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// Turn a non-success response into an error carrying a bounded excerpt of its body.
pub(crate) async fn http_error(response: reqwest::Response) -> McpError {
    let status = response.status();
    let mut body = Vec::new();
    let mut chunks = response.bytes_stream();
    while body.len() < MAX_ERROR_BODY_BYTES {
        match chunks.next().await {
            Some(Ok(chunk)) => {
                let room = MAX_ERROR_BODY_BYTES - body.len();
                body.extend_from_slice(&chunk[..chunk.len().min(room)]);
            }
            _ => break,
        }
    }
    let detail = String::from_utf8_lossy(&body);
    let detail = detail.trim();
    let mut message = if detail.is_empty() {
        status.canonical_reason().unwrap_or("request failed").to_owned()
    } else {
        detail.to_owned()
    };
    if matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN) {
        message.push_str(
            " (check the `headers` or `bearer_token` configured for this server; OAuth sign-in is \
             not supported yet)",
        );
    }
    McpError::Http { status: status.as_u16(), message }
}
