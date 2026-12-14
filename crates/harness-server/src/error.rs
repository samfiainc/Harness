use std::time::Duration;

use axum::{
    http::{
        HeaderMap, HeaderName, HeaderValue, StatusCode,
        header::{CONTENT_TYPE, RETRY_AFTER},
    },
    response::{IntoResponse, Response},
};
use harness_provider::ProviderErrorKind;
use harness_runtime::{ExportError, RuntimeError, StoreError};
use serde::Serialize;
use serde_json::{Value, json};

/// The media type of every error body produced by this crate (RFC 9457).
pub const PROBLEM_CONTENT_TYPE: &str = "application/problem+json";

const PROBLEM_TYPE_PREFIX: &str = "urn:harness:problem:";

/// An API failure rendered as an RFC 9457 problem-details document.
///
/// `code` is the stable, machine-readable discriminator clients should branch
/// on; `detail` is for humans and may change between releases. Details never
/// contain credentials: provider and storage failures are reduced to a generic
/// description and logged server-side instead.
#[derive(Clone, Debug)]
pub struct ApiError {
    status: StatusCode,
    code: &'static str,
    detail: String,
    details: Option<Value>,
    headers: Vec<(HeaderName, HeaderValue)>,
}

impl ApiError {
    #[must_use]
    pub fn new(status: StatusCode, code: &'static str, detail: impl Into<String>) -> Self {
        Self { status, code, detail: detail.into(), details: None, headers: Vec::new() }
    }

    /// Attach structured, code-specific extension members under `details`.
    #[must_use]
    pub fn with_details(mut self, details: Value) -> Self {
        self.details = Some(details);
        self
    }

    /// Attach a response header such as `WWW-Authenticate`.
    #[must_use]
    pub fn with_header(mut self, name: HeaderName, value: HeaderValue) -> Self {
        self.headers.push((name, value));
        self
    }

    /// Attach `Retry-After`, rounded up to whole seconds (at least one).
    #[must_use]
    pub fn with_retry_after(self, delay: Duration) -> Self {
        let seconds = delay.as_secs().saturating_add(u64::from(delay.subsec_nanos() > 0)).max(1);
        self.with_header(RETRY_AFTER, HeaderValue::from(seconds))
    }

    #[must_use]
    pub fn bad_request(code: &'static str, detail: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, code, detail)
    }

    pub(crate) fn not_found(code: &'static str, detail: impl Into<String>) -> Self {
        Self::new(StatusCode::NOT_FOUND, code, detail)
    }

    pub(crate) fn conflict(code: &'static str, detail: impl Into<String>) -> Self {
        Self::new(StatusCode::CONFLICT, code, detail)
    }

    pub(crate) fn unprocessable(code: &'static str, detail: impl Into<String>) -> Self {
        Self::new(StatusCode::UNPROCESSABLE_ENTITY, code, detail)
    }

    pub(crate) fn internal(error: impl std::fmt::Display) -> Self {
        tracing::error!(%error, "request failed");
        Self::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal_error",
            "the server could not complete the request",
        )
    }

    pub(crate) fn session_not_found(id: harness_core::SessionId) -> Self {
        Self::not_found("session_not_found", format!("session {id} was not found"))
    }

    pub(crate) fn shutting_down() -> Self {
        Self::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "server_shutting_down",
            "the server is shutting down and is not accepting new work",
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

    #[must_use]
    pub fn detail(&self) -> &str {
        &self.detail
    }

    #[must_use]
    pub fn headers(&self) -> HeaderMap {
        self.headers.iter().cloned().collect()
    }

    /// The problem-details document for this error.
    #[must_use]
    pub fn problem(&self) -> ProblemDetails {
        ProblemDetails {
            problem_type: format!("{PROBLEM_TYPE_PREFIX}{}", self.code),
            title: self.status.canonical_reason().unwrap_or("Error"),
            status: self.status.as_u16(),
            code: self.code,
            detail: self.detail.clone(),
            details: self.details.clone(),
        }
    }

    /// The problem document as a JSON value, for embedding in other protocols.
    #[must_use]
    pub fn problem_json(&self) -> Value {
        let problem = self.problem();
        let mut value = json!({
            "type": problem.problem_type,
            "title": problem.title,
            "status": problem.status,
            "code": problem.code,
            "detail": problem.detail,
        });
        if let (Some(details), Some(object)) = (problem.details, value.as_object_mut()) {
            object.insert("details".into(), details);
        }
        value
    }
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{} ({}): {}", self.code, self.status.as_u16(), self.detail)
    }
}

impl std::error::Error for ApiError {}

/// The RFC 9457 wire shape shared by every failing response.
#[derive(Clone, Debug, Serialize)]
pub struct ProblemDetails {
    /// A URI identifying the problem class: `urn:harness:problem:{code}`.
    #[serde(rename = "type")]
    pub problem_type: String,
    /// The HTTP reason phrase for `status`.
    pub title: &'static str,
    pub status: u16,
    /// Stable machine-readable error code.
    pub code: &'static str,
    /// Human-readable explanation of this occurrence.
    pub detail: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub details: Option<Value>,
}

impl From<StoreError> for ApiError {
    fn from(error: StoreError) -> Self {
        match error {
            StoreError::NotFound(id) => Self::session_not_found(id),
            // Another process is running this session. Say so without
            // naming the holder, which is that machine's business.
            StoreError::Locked { session, .. } => Self::conflict(
                "session_locked",
                format!("session {session} is in use by another process"),
            ),
            other => Self::internal(other),
        }
    }
}

impl From<RuntimeError> for ApiError {
    fn from(error: RuntimeError) -> Self {
        match error {
            RuntimeError::Store(error) => error.into(),
            RuntimeError::InvalidState(status) => Self::conflict(
                "invalid_session_state",
                format!("session cannot run while it is {status:?}"),
            ),
            RuntimeError::Workspace(message) => {
                Self::bad_request("invalid_workspace", format!("invalid workspace: {message}"))
            }
            RuntimeError::Provider(error) => {
                // Provider messages can embed request URLs or upstream bodies, which
                // may carry credentials. Log them; expose only the failure class.
                tracing::warn!(%error, "model provider failed");
                let api_error = Self::new(
                    StatusCode::BAD_GATEWAY,
                    "provider_error",
                    "the model provider failed to complete the request",
                )
                .with_details(json!({
                    "kind": provider_kind(error.kind),
                    "retryable": error.retryable(),
                }));
                match error.retry_after {
                    Some(delay) => api_error.with_retry_after(delay),
                    None => api_error,
                }
            }
            RuntimeError::Cancelled => {
                Self::conflict("run_cancelled", "the run was cancelled before it completed")
            }
            other => Self::internal(other),
        }
    }
}

fn provider_kind(kind: ProviderErrorKind) -> &'static str {
    match kind {
        ProviderErrorKind::Authentication => "authentication",
        ProviderErrorKind::RateLimited => "rate_limited",
        ProviderErrorKind::InvalidRequest => "invalid_request",
        ProviderErrorKind::Network => "network",
        ProviderErrorKind::Server => "server",
        ProviderErrorKind::Cancelled => "cancelled",
        ProviderErrorKind::Protocol => "protocol",
    }
}

impl From<ExportError> for ApiError {
    fn from(error: ExportError) -> Self {
        Self::internal(error)
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let body = match serde_json::to_vec(&self.problem()) {
            Ok(body) => body,
            Err(error) => {
                tracing::error!(%error, code = self.code, "problem serialization failed");
                br#"{"type":"urn:harness:problem:internal_error","title":"Internal Server Error","status":500,"code":"internal_error","detail":"the server could not complete the request"}"#.to_vec()
            }
        };
        let mut response = (self.status, body).into_response();
        response.headers_mut().insert(CONTENT_TYPE, HeaderValue::from_static(PROBLEM_CONTENT_TYPE));
        for (name, value) in self.headers {
            response.headers_mut().insert(name, value);
        }
        response
    }
}

pub(crate) fn resync_required(
    session_id: harness_core::SessionId,
    latest_sequence: u64,
) -> ApiError {
    ApiError::conflict(
        "resync_required",
        "the replay cursor is outside the available event history",
    )
    .with_details(json!({
        "session_id": session_id,
        "latest_sequence": latest_sequence,
        "resume_from": latest_sequence,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn problems_carry_type_title_status_code_and_detail() {
        let error = ApiError::conflict("session_busy", "busy").with_details(json!({"a": 1}));
        let value = serde_json::to_value(error.problem()).unwrap();
        assert_eq!(
            value,
            json!({
                "type": "urn:harness:problem:session_busy",
                "title": "Conflict",
                "status": 409,
                "code": "session_busy",
                "detail": "busy",
                "details": {"a": 1},
            })
        );
        assert_eq!(error.problem_json(), value);
    }

    #[test]
    fn responses_use_the_problem_media_type_and_extra_headers() {
        let response = ApiError::new(StatusCode::TOO_MANY_REQUESTS, "run_limit_exceeded", "later")
            .with_retry_after(Duration::from_millis(1_200))
            .into_response();
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(response.headers()[CONTENT_TYPE], PROBLEM_CONTENT_TYPE);
        assert_eq!(response.headers()[RETRY_AFTER], "2");
    }

    #[test]
    fn retry_after_is_never_zero() {
        let error = ApiError::internal("x").with_retry_after(Duration::ZERO);
        assert_eq!(error.headers()[RETRY_AFTER], "1");
    }

    #[test]
    fn provider_failures_do_not_echo_upstream_messages() {
        let secret = ["sk", "live", "fragment"].join("-");
        let provider_error = harness_provider::ProviderError::new(
            ProviderErrorKind::Protocol,
            format!("GET https://example.invalid/?key={secret} failed"),
        );
        let error = ApiError::from(RuntimeError::Provider(provider_error));
        let rendered = error.problem_json().to_string();
        assert_eq!(error.code(), "provider_error");
        assert!(!rendered.contains(&secret), "{rendered}");
    }
}
