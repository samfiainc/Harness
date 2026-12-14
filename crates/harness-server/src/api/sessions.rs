use std::path::PathBuf;

use axum::{
    Json,
    extract::{Path, State, rejection::JsonRejection},
    http::{StatusCode, header::LOCATION},
    response::IntoResponse,
};
use harness_core::{Session, SessionId, SessionStatus};
use serde::{Deserialize, Serialize};

use super::{json, session_id};
use crate::{ApiError, Server};

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CreateSessionRequest {
    pub(crate) workspace: PathBuf,
}

#[derive(Serialize)]
pub(crate) struct SessionListResponse {
    sessions: Vec<SessionSummaryResponse>,
}

#[derive(Serialize)]
struct SessionSummaryResponse {
    id: SessionId,
    title: String,
    status: SessionStatus,
    updated_at: chrono::DateTime<chrono::Utc>,
    message_count: usize,
}

pub(crate) async fn create(
    State(server): State<Server>,
    request: Result<Json<CreateSessionRequest>, JsonRejection>,
) -> Result<impl IntoResponse, ApiError> {
    let request = json(request)?;
    let session = server.create_session(request.workspace).await?;
    let location = format!("/v1/sessions/{}", session.id.into_uuid());
    Ok((StatusCode::CREATED, [(LOCATION, location)], Json(session)))
}

pub(crate) async fn list(
    State(server): State<Server>,
) -> Result<Json<SessionListResponse>, ApiError> {
    let sessions = server
        .store()
        .list()
        .await?
        .into_iter()
        .filter(|session| !server.is_deleted(session.id))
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

pub(crate) async fn show(
    State(server): State<Server>,
    Path(id): Path<String>,
) -> Result<Json<Session>, ApiError> {
    Ok(Json(server.load_session(session_id(&id)?).await?))
}
