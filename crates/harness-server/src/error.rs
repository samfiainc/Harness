use axum::{
    Json,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use harness_runtime::{RuntimeError, StoreError};
use serde::Serialize;
use serde_json::{Value, json};

/// An HTTP error with a stable machine-readable code and a human-readable message.
#[derive(Clone, Debug)]
pub struct ApiError {
    status: StatusCode,
    code: &'static str,
    message: String,
    details: Option<Value>,
}

impl ApiError {
    #[must_use]
    pub fn new(status: StatusCode, code: &'static str, message: impl Into<String>) -> Self {
        Self { status, code, message: message.into(), details: None }
    }

    #[must_use]
    pub fn with_details(mut self, details: Value) -> Self {
        self.details = Some(details);
        self
    }

    #[must_use]
    pub fn bad_request(code: &'static str, message: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, code, message)
    }

    pub(crate) fn internal(error: impl std::fmt::Display) -> Self {
        tracing::error!(%error, "request failed");
        Self::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal_error",
            "the server could not complete the request",
        )
    }

    #[must_use]
    pub fn status(&self) -> StatusCode {
        self.status
    }

    #[must_use]
    pub fn code(&self) -> &'static str {
        self.code
    }
}

impl From<StoreError> for ApiError {
    fn from(error: StoreError) -> Self {
        match error {
            StoreError::NotFound(id) => Self::new(
                StatusCode::NOT_FOUND,
                "session_not_found",
                format!("session {id} was not found"),
            ),
            other => Self::internal(other),
        }
    }
}

impl From<RuntimeError> for ApiError {
    fn from(error: RuntimeError) -> Self {
        match error {
            RuntimeError::Store(error) => error.into(),
            RuntimeError::InvalidState(status) => Self::new(
                StatusCode::CONFLICT,
                "invalid_session_state",
                format!("session cannot run while it is {status:?}"),
            ),
            RuntimeError::Workspace(message) => {
                Self::bad_request("invalid_workspace", format!("invalid workspace: {message}"))
            }
            RuntimeError::Provider(error) => Self::new(
                StatusCode::BAD_GATEWAY,
                "provider_error",
                format!("model provider failed: {error}"),
            ),
            RuntimeError::Cancelled => Self::new(
                StatusCode::CONFLICT,
                "run_cancelled",
                "the run was cancelled before it completed",
            ),
            other => Self::internal(other),
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let body = ErrorEnvelope {
            error: ErrorBody { code: self.code, message: self.message, details: self.details },
        };
        (self.status, Json(body)).into_response()
    }
}

pub(crate) fn resync_required(
    session_id: harness_core::SessionId,
    latest_sequence: u64,
) -> ApiError {
    ApiError::new(
        StatusCode::CONFLICT,
        "resync_required",
        "the replay cursor is outside the available event history",
    )
    .with_details(json!({
        "session_id": session_id,
        "latest_sequence": latest_sequence,
        "resume_from": latest_sequence,
    }))
}

#[derive(Serialize)]
struct ErrorEnvelope {
    error: ErrorBody,
}

#[derive(Serialize)]
struct ErrorBody {
    code: &'static str,
    message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    details: Option<Value>,
}
