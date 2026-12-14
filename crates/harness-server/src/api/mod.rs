//! REST handlers and the request-parsing helpers they share.

pub(crate) mod control;
pub(crate) mod runs;
pub(crate) mod sessions;
pub(crate) mod transcript;

use axum::{
    Json,
    extract::{
        FromRequestParts, Path, Query,
        rejection::{JsonRejection, QueryRejection},
    },
    http::{StatusCode, request::Parts},
};
use harness_core::{RunId, SessionId};
use serde::de::DeserializeOwned;

use crate::ApiError;

pub(crate) const DEFAULT_PAGE_SIZE: usize = 50;
pub(crate) const MAX_PAGE_SIZE: usize = 200;

/// Path parameters, with undecodable paths reported as a problem document
/// instead of the framework's plain-text rejection.
pub(crate) struct ApiPath<T>(pub(crate) T);

impl<S, T> FromRequestParts<S> for ApiPath<T>
where
    S: Send + Sync,
    T: DeserializeOwned + Send,
{
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        match Path::<T>::from_request_parts(parts, state).await {
            Ok(Path(value)) => Ok(Self(value)),
            Err(rejection) => {
                tracing::debug!(%rejection, "path parameters rejected");
                Err(ApiError::bad_request(
                    "invalid_path",
                    "the request path contains a segment that could not be decoded",
                ))
            }
        }
    }
}

pub(crate) fn session_id(value: &str) -> Result<SessionId, ApiError> {
    value
        .parse()
        .map_err(|_| ApiError::bad_request("invalid_session_id", "invalid session identifier"))
}

pub(crate) fn run_id(value: &str) -> Result<RunId, ApiError> {
    value.parse().map_err(|_| ApiError::bad_request("invalid_run_id", "invalid run identifier"))
}

/// Unwrap a JSON body, mapping every extractor rejection to a stable code.
pub(crate) fn json<T>(body: Result<Json<T>, JsonRejection>) -> Result<T, ApiError> {
    match body {
        Ok(Json(value)) => Ok(value),
        Err(rejection) => {
            let status = rejection.status();
            let code = match status {
                StatusCode::PAYLOAD_TOO_LARGE => "payload_too_large",
                StatusCode::UNSUPPORTED_MEDIA_TYPE => "unsupported_media_type",
                StatusCode::UNPROCESSABLE_ENTITY => "invalid_request",
                StatusCode::BAD_REQUEST => "invalid_json",
                _ => return Err(ApiError::internal(rejection.body_text())),
            };
            Err(ApiError::new(status, code, rejection.body_text()))
        }
    }
}

pub(crate) fn query<T>(query: Result<Query<T>, QueryRejection>) -> Result<T, ApiError> {
    match query {
        Ok(Query(value)) => Ok(value),
        Err(rejection) => Err(ApiError::bad_request("invalid_query", rejection.body_text())),
    }
}

/// Resolve a `limit` parameter: absent means the default, zero is rejected and
/// anything above the maximum is clamped.
pub(crate) fn page_size(limit: Option<u64>) -> Result<usize, ApiError> {
    match limit {
        None => Ok(DEFAULT_PAGE_SIZE),
        Some(0) => Err(ApiError::bad_request("invalid_query", "limit must be at least 1")),
        Some(limit) => Ok(usize::try_from(limit).unwrap_or(MAX_PAGE_SIZE).min(MAX_PAGE_SIZE)),
    }
}
