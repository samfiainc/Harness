//! `GET /v1/ws`: one bidirectional JSON-RPC 2.0 connection for IDE clients.
//!
//! Requests: `session.create`, `run.start`, `run.cancel`, `run.steer` and
//! `approval.respond`. The server pushes every runtime event as an `event`
//! notification whose `params` is the serialized event, with the same
//! per-session ordering and completeness guarantees as the SSE streams.

use std::path::PathBuf;

use axum::{
    extract::{
        State,
        ws::rejection::WebSocketUpgradeRejection,
        ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade, close_code},
    },
    http::{HeaderValue, StatusCode, header::UPGRADE},
    response::{IntoResponse, Response},
};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Map, Value, json};

use crate::{
    ApiError, ApprovalVerdict, Server,
    api::{self, control::ApprovalRequest},
    feed::{FeedItem, GlobalFeed},
};

/// The WebSocket subprotocol clients may request.
pub const WS_PROTOCOL: &str = "harness.v1";

const PARSE_ERROR: i64 = -32700;
const INVALID_REQUEST: i64 = -32600;
const METHOD_NOT_FOUND: i64 = -32601;
const INVALID_PARAMS: i64 = -32602;
const INTERNAL_ERROR: i64 = -32603;
/// Implementation-defined server error: the request was valid but failed.
/// `error.data` is the same problem document the REST API would return.
const REQUEST_FAILED: i64 = -32000;
const MAX_BATCH: usize = 16;

pub(crate) async fn upgrade(
    State(server): State<Server>,
    upgrade: Result<WebSocketUpgrade, WebSocketUpgradeRejection>,
) -> Response {
    let Ok(upgrade) = upgrade else {
        return ApiError::new(
            StatusCode::UPGRADE_REQUIRED,
            "websocket_upgrade_required",
            "this endpoint only accepts WebSocket upgrade requests",
        )
        .with_header(UPGRADE, HeaderValue::from_static("websocket"))
        .into_response();
    };
    if server.streams_closed().is_cancelled() {
        return ApiError::shutting_down().into_response();
    }
    let limit = server.config().max_body_bytes;
    upgrade
        .protocols([WS_PROTOCOL])
        .max_message_size(limit)
        .max_frame_size(limit)
        .on_upgrade(move |socket| connection(server, socket))
}

async fn connection(server: Server, mut socket: WebSocket) {
    let mut feed = GlobalFeed::open(&server);
    let closed = server.streams_closed().clone();
    let mut ping = tokio::time::interval(server.config().keep_alive_interval);
    ping.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    ping.reset();

    let close_code = loop {
        // Every branch is cancel-safe. A slow client applies backpressure to the
        // send below; meanwhile the feed lags and later backfills from the store,
        // so memory stays bounded and no event is dropped.
        let outgoing = tokio::select! {
            biased;
            // Shutting down: deliver what was already emitted, then say goodbye.
            () = closed.cancelled() => match feed.next_buffered().await {
                Some(item) => match outgoing_for(item) {
                    Ok(outgoing) => outgoing,
                    Err(code) => break code,
                },
                None => break close_code::AWAY,
            },
            incoming = socket.recv() => match incoming {
                Some(Ok(Message::Text(text))) => handle_text(&server, text.as_str()).await,
                Some(Ok(Message::Binary(_))) => {
                    Some(failure(Value::Null, PARSE_ERROR, "binary frames are not supported", None))
                }
                Some(Ok(Message::Ping(_) | Message::Pong(_))) => None,
                Some(Ok(Message::Close(_))) | None => return,
                Some(Err(error)) => {
                    // Typically an oversized message or a malformed frame. Tell the
                    // client why before dropping the connection, if it still listens.
                    tracing::debug!(%error, "websocket receive failed");
                    let oversized = error.to_string().contains("too long");
                    break if oversized { close_code::SIZE } else { close_code::PROTOCOL };
                }
            },
            item = feed.next() => match item {
                Some(item) => match outgoing_for(item) {
                    Ok(outgoing) => outgoing,
                    Err(code) => break code,
                },
                None => break close_code::ERROR,
            },
            _ = ping.tick() => {
                if socket.send(Message::Ping(Default::default())).await.is_err() {
                    return;
                }
                None
            }
        };
        if let Some(outgoing) = outgoing {
            if socket.send(Message::Text(outgoing.to_string().into())).await.is_err() {
                return;
            }
        }
    };
    let frame = CloseFrame { code: close_code, reason: "".into() };
    let _ = socket.send(Message::Close(Some(frame))).await;
}

/// The notification for a feed item, or the close code that ends the connection.
fn outgoing_for(item: FeedItem) -> Result<Option<Value>, u16> {
    match item {
        FeedItem::Event(event) => match serde_json::to_value(&event) {
            Ok(params) => Ok(Some(notification("event", params))),
            Err(error) => {
                tracing::error!(%error, "event serialization failed");
                Ok(None)
            }
        },
        FeedItem::Resync { session_id, cursor, latest_sequence } => Ok(Some(notification(
            "resync",
            json!({
                "session_id": session_id,
                "cursor": cursor,
                "latest_sequence": latest_sequence,
                "reason": "history_reset",
            }),
        ))),
        // Continuity is lost; the client must reconnect and re-read state.
        FeedItem::Unavailable { .. } => Err(close_code::ERROR),
    }
}

fn notification(method: &str, params: Value) -> Value {
    json!({"jsonrpc": "2.0", "method": method, "params": params})
}

fn success(id: Value, result: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "result": result})
}

fn failure(id: Value, code: i64, message: &str, data: Option<Value>) -> Value {
    let mut error = json!({"code": code, "message": message});
    if let (Some(data), Some(object)) = (data, error.as_object_mut()) {
        object.insert("data".into(), data);
    }
    json!({"jsonrpc": "2.0", "id": id, "error": error})
}

/// Process one text frame: a single request or a batch. `None` means the
/// frame contained only notifications, which are never answered.
pub(crate) async fn handle_text(server: &Server, text: &str) -> Option<Value> {
    let value: Value = match serde_json::from_str(text) {
        Ok(value) => value,
        Err(_) => return Some(failure(Value::Null, PARSE_ERROR, "invalid JSON", None)),
    };
    match value {
        Value::Array(batch) if batch.is_empty() => {
            Some(failure(Value::Null, INVALID_REQUEST, "empty batch", None))
        }
        Value::Array(batch) if batch.len() > MAX_BATCH => Some(failure(
            Value::Null,
            INVALID_REQUEST,
            "batch exceeds the maximum of 16 requests",
            None,
        )),
        Value::Array(batch) => {
            let mut responses = Vec::with_capacity(batch.len());
            for request in batch {
                if let Some(response) = handle_request(server, request).await {
                    responses.push(response);
                }
            }
            (!responses.is_empty()).then_some(Value::Array(responses))
        }
        request => handle_request(server, request).await,
    }
}

async fn handle_request(server: &Server, request: Value) -> Option<Value> {
    let Value::Object(mut request) = request else {
        return Some(failure(Value::Null, INVALID_REQUEST, "request must be an object", None));
    };
    // A request without an `id` member is a notification and gets no reply.
    let id = request.remove("id");
    let reply_id = id.clone().unwrap_or(Value::Null);
    if !matches!(id, None | Some(Value::String(_) | Value::Number(_) | Value::Null)) {
        return Some(failure(Value::Null, INVALID_REQUEST, "id must be a string or number", None));
    }
    if request.get("jsonrpc") != Some(&Value::String("2.0".into())) {
        return Some(failure(reply_id, INVALID_REQUEST, "jsonrpc must be \"2.0\"", None));
    }
    let Some(Value::String(method)) = request.remove("method") else {
        return Some(failure(reply_id, INVALID_REQUEST, "method must be a string", None));
    };
    let params = match request.remove("params") {
        None => Map::new(),
        Some(Value::Object(params)) => params,
        Some(_) => {
            return id.map(|id| failure(id, INVALID_PARAMS, "params must be an object", None));
        }
    };

    let outcome = dispatch(server, &method, params).await;
    let id = id?;
    Some(match outcome {
        Ok(result) => success(id, result),
        Err(RpcError::MethodNotFound) => failure(id, METHOD_NOT_FOUND, "method not found", None),
        Err(RpcError::InvalidParams(message)) => failure(id, INVALID_PARAMS, &message, None),
        Err(RpcError::Api(error)) => {
            let code = match error.status() {
                StatusCode::BAD_REQUEST | StatusCode::UNPROCESSABLE_ENTITY => INVALID_PARAMS,
                StatusCode::INTERNAL_SERVER_ERROR => INTERNAL_ERROR,
                _ => REQUEST_FAILED,
            };
            failure(id, code, error.detail(), Some(error.problem_json()))
        }
    })
}

enum RpcError {
    MethodNotFound,
    InvalidParams(String),
    Api(ApiError),
}

impl From<ApiError> for RpcError {
    fn from(error: ApiError) -> Self {
        Self::Api(error)
    }
}

fn params<T: DeserializeOwned>(params: Map<String, Value>) -> Result<T, RpcError> {
    serde_json::from_value(Value::Object(params))
        .map_err(|error| RpcError::InvalidParams(format!("invalid params: {error}")))
}

fn result<T: serde::Serialize>(value: T) -> Result<Value, RpcError> {
    serde_json::to_value(value).map_err(|error| RpcError::Api(ApiError::internal(error)))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SessionCreateParams {
    workspace: PathBuf,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RunStartParams {
    session_id: String,
    prompt: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RunParams {
    session_id: String,
    run_id: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RunSteerParams {
    session_id: String,
    run_id: String,
    message: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ApprovalParams {
    session_id: String,
    call_id: String,
    decision: ApprovalVerdict,
    #[serde(default)]
    reason: Option<String>,
}

async fn dispatch(
    server: &Server,
    method: &str,
    raw: Map<String, Value>,
) -> Result<Value, RpcError> {
    match method {
        "session.create" => {
            let request: SessionCreateParams = params(raw)?;
            result(server.create_session(request.workspace).await?)
        }
        "run.start" => {
            let request: RunStartParams = params(raw)?;
            let session_id = api::session_id(&request.session_id)?;
            result(server.begin_run(session_id, request.prompt).await?)
        }
        "run.cancel" => {
            let request: RunParams = params(raw)?;
            let session_id = api::session_id(&request.session_id)?;
            result(server.cancel_run(session_id, api::run_id(&request.run_id)?).await?)
        }
        "run.steer" => {
            let request: RunSteerParams = params(raw)?;
            let session_id = api::session_id(&request.session_id)?;
            let run_id = api::run_id(&request.run_id)?;
            server.steer_run(session_id, run_id, request.message).await?;
            Ok(json!({"accepted": true}))
        }
        "approval.respond" => {
            let request: ApprovalParams = params(raw)?;
            let session_id = api::session_id(&request.session_id)?;
            let call_id = api::control::call_id(&request.call_id)?;
            let body = ApprovalRequest { decision: request.decision, reason: request.reason };
            result(server.respond_to_approval(session_id, call_id, body).await?)
        }
        _ => Err(RpcError::MethodNotFound),
    }
}
