use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{Arc, Mutex, Weak},
    time::Duration,
};

use axum::{
    Json, Router,
    error_handling::HandleErrorLayer,
    extract::{DefaultBodyLimit, Path, State, rejection::JsonRejection},
    http::StatusCode,
    response::IntoResponse,
    routing::{get, post},
};
use harness_core::{FinishReason, RunId, Session, SessionId, Usage};
use harness_runtime::{Agent, RunReport, SessionStore};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::sync::{Mutex as AsyncMutex, Semaphore};
use tokio_util::sync::CancellationToken;
use tower::{BoxError, ServiceBuilder, timeout::TimeoutLayer};

use crate::ApiError;

const DEFAULT_MAX_BODY_BYTES: usize = 64 * 1024;
const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(120);
const DEFAULT_MAX_CONCURRENT_RUNS: usize = 4;

/// Resource limits applied at the HTTP and admission boundaries.
#[derive(Clone, Copy, Debug)]
pub struct ServerConfig {
    pub max_body_bytes: usize,
    pub request_timeout: Duration,
    pub max_concurrent_runs: usize,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            max_body_bytes: DEFAULT_MAX_BODY_BYTES,
            request_timeout: DEFAULT_REQUEST_TIMEOUT,
            max_concurrent_runs: DEFAULT_MAX_CONCURRENT_RUNS,
        }
    }
}

#[derive(Clone, Debug, Eq, Error, PartialEq)]
#[error("{field} must be greater than zero")]
pub struct ServerConfigError {
    field: &'static str,
}

/// A clonable handle used to construct an HTTP router over one runtime agent.
#[derive(Clone)]
pub struct Server {
    pub(crate) agent: Agent,
    pub(crate) store: Arc<dyn SessionStore>,
    session_locks: Arc<Mutex<HashMap<SessionId, Weak<AsyncMutex<()>>>>>,
    admissions: Arc<Semaphore>,
    config: ServerConfig,
}

impl Server {
    #[must_use]
    pub fn new(agent: Agent) -> Self {
        Self::with_config(agent, ServerConfig::default()).expect("default server config is valid")
    }

    pub fn with_config(agent: Agent, config: ServerConfig) -> Result<Self, ServerConfigError> {
        if config.max_body_bytes == 0 {
            return Err(ServerConfigError { field: "max_body_bytes" });
        }
        if config.request_timeout.is_zero() {
            return Err(ServerConfigError { field: "request_timeout" });
        }
        if config.max_concurrent_runs == 0 {
            return Err(ServerConfigError { field: "max_concurrent_runs" });
        }
        let store = agent.store().clone();
        Ok(Self {
            agent,
            store,
            session_locks: Arc::new(Mutex::new(HashMap::new())),
            admissions: Arc::new(Semaphore::new(config.max_concurrent_runs)),
            config,
        })
    }

    /// Build a router whose public API is rooted at `/v1`.
    pub fn router(&self) -> Router {
        Router::new()
            .route("/v1/health", get(health))
            .route("/v1/sessions", post(create_session).get(list_sessions))
            .route("/v1/sessions/{session_id}", get(show_session))
            .route("/v1/sessions/{session_id}/admissions", post(admit))
            .route("/v1/sessions/{session_id}/events", get(crate::events::stream_events))
            .fallback(not_found)
            .layer(
                ServiceBuilder::new()
                    .layer(HandleErrorLayer::new(handle_middleware_error))
                    .layer(TimeoutLayer::new(self.config.request_timeout)),
            )
            .layer(DefaultBodyLimit::max(self.config.max_body_bytes))
            .with_state(self.clone())
    }

    fn session_lock(&self, id: SessionId) -> Arc<AsyncMutex<()>> {
        let mut locks = self.session_locks.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        locks.retain(|_, lock| lock.strong_count() > 0);
        if let Some(lock) = locks.get(&id).and_then(Weak::upgrade) {
            return lock;
        }
        let lock = Arc::new(AsyncMutex::new(()));
        locks.insert(id, Arc::downgrade(&lock));
        lock
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateSessionRequest {
    workspace: PathBuf,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AdmissionRequest {
    pub prompt: String,
}

#[derive(Debug, Serialize)]
pub struct AdmissionResponse {
    pub session_id: SessionId,
    pub run_id: RunId,
    pub reason: FinishReason,
    pub usage: Usage,
    pub steps: usize,
    pub response: String,
}

impl AdmissionResponse {
    fn new(session_id: SessionId, report: RunReport) -> Self {
        Self {
            session_id,
            run_id: report.run_id,
            reason: report.reason,
            usage: report.usage,
            steps: report.steps,
            response: report.response,
        }
    }
}

#[derive(Serialize)]
struct HealthResponse {
    status: &'static str,
    version: &'static str,
}

#[derive(Serialize)]
struct SessionListResponse {
    sessions: Vec<SessionSummaryResponse>,
}

#[derive(Serialize)]
struct SessionSummaryResponse {
    id: SessionId,
    title: String,
    status: harness_core::SessionStatus,
    updated_at: chrono::DateTime<chrono::Utc>,
    message_count: usize,
}

async fn health() -> Json<HealthResponse> {
    Json(HealthResponse { status: "ok", version: env!("CARGO_PKG_VERSION") })
}

async fn create_session(
    State(server): State<Server>,
    request: Result<Json<CreateSessionRequest>, JsonRejection>,
) -> Result<impl IntoResponse, ApiError> {
    let Json(request) = request.map_err(json_rejection)?;
    let session = server.agent.create_session(request.workspace).await?;
    Ok((StatusCode::CREATED, Json(session)))
}

async fn list_sessions(
    State(server): State<Server>,
) -> Result<Json<SessionListResponse>, ApiError> {
    let sessions = server
        .store
        .list()
        .await?
        .into_iter()
        .map(|session| SessionSummaryResponse {
            id: session.id,
            title: session.title,
            status: session.status,
            updated_at: session.updated_at,
            message_count: session.message_count,
        })
        .collect();
    Ok(Json(SessionListResponse { sessions }))
}

async fn show_session(
    State(server): State<Server>,
    Path(session_id): Path<String>,
) -> Result<Json<Session>, ApiError> {
    let session_id = parse_session_id(&session_id)?;
    Ok(Json(server.store.load(session_id).await?))
}

async fn admit(
    State(server): State<Server>,
    Path(session_id): Path<String>,
    request: Result<Json<AdmissionRequest>, JsonRejection>,
) -> Result<Json<AdmissionResponse>, ApiError> {
    let session_id = parse_session_id(&session_id)?;
    let Json(request) = request.map_err(json_rejection)?;
    if request.prompt.trim().is_empty() {
        return Err(ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "invalid_prompt",
            "prompt must contain non-whitespace characters",
        ));
    }

    let mut session = server.store.load(session_id).await?;
    let session_guard = server.session_lock(session_id).try_lock_owned().map_err(|_| {
        ApiError::new(
            StatusCode::CONFLICT,
            "session_busy",
            "another admission is already running for this session",
        )
    })?;
    let admission_permit = server.admissions.clone().try_acquire_owned().map_err(|_| {
        ApiError::new(
            StatusCode::TOO_MANY_REQUESTS,
            "admission_limit_exceeded",
            "the concurrent run limit has been reached; retry later",
        )
    })?;

    let cancellation = CancellationToken::new();
    let run_cancellation = cancellation.clone();
    let cancel_on_drop = CancelOnDrop(cancellation);
    let agent = server.agent.clone();
    let prompt = request.prompt;
    let run = tokio::spawn(async move {
        // Keep admission ownership until the runtime reaches its durable terminal
        // state, even if the HTTP handler is dropped after a request timeout.
        let _session_guard = session_guard;
        let _admission_permit = admission_permit;
        agent.run(&mut session, prompt, run_cancellation).await
    });
    let report = run
        .await
        .map_err(|error| ApiError::internal(format!("admission task failed: {error}")))??;
    drop(cancel_on_drop);
    Ok(Json(AdmissionResponse::new(session_id, report)))
}

struct CancelOnDrop(CancellationToken);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

fn parse_session_id(value: &str) -> Result<SessionId, ApiError> {
    value
        .parse()
        .map_err(|_| ApiError::bad_request("invalid_session_id", "invalid session identifier"))
}

fn json_rejection(rejection: JsonRejection) -> ApiError {
    let status = rejection.status();
    let code = match status {
        StatusCode::PAYLOAD_TOO_LARGE => "payload_too_large",
        StatusCode::UNSUPPORTED_MEDIA_TYPE => "unsupported_media_type",
        StatusCode::UNPROCESSABLE_ENTITY => "invalid_request",
        _ => "invalid_json",
    };
    ApiError::new(status, code, rejection.body_text())
}

async fn not_found() -> ApiError {
    ApiError::new(StatusCode::NOT_FOUND, "route_not_found", "the requested route does not exist")
}

async fn handle_middleware_error(error: BoxError) -> ApiError {
    if error.is::<tower::timeout::error::Elapsed>() {
        ApiError::new(
            StatusCode::GATEWAY_TIMEOUT,
            "request_timeout",
            "the request exceeded the server time limit",
        )
    } else {
        ApiError::internal(error)
    }
}
