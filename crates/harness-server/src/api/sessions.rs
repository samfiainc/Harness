use std::path::{Path as FsPath, PathBuf};

use axum::{
    Json,
    extract::{
        Query, State,
        rejection::{JsonRejection, QueryRejection},
    },
    http::{StatusCode, header::LOCATION},
    response::IntoResponse,
};
use chrono::{DateTime, Utc};
use harness_core::{Session, SessionId, SessionStatus};
use harness_runtime::{SessionSummary, StoreError};
use serde::{Deserialize, Serialize};

use super::{ApiPath, json, page_size, query, session_id};
use crate::{ApiError, Server};

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CreateSessionRequest {
    pub(crate) workspace: PathBuf,
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct ListQuery {
    limit: Option<u64>,
    cursor: Option<String>,
    status: Option<String>,
    workspace: Option<String>,
}

#[derive(Serialize)]
pub(crate) struct SessionListResponse {
    sessions: Vec<SessionSummaryResponse>,
    /// Pass as `cursor` to fetch the next page; `null` on the last page.
    next_cursor: Option<String>,
}

#[derive(Serialize)]
struct SessionSummaryResponse {
    id: SessionId,
    title: String,
    status: SessionStatus,
    updated_at: DateTime<Utc>,
    message_count: usize,
}

/// Keyset position in the listing order: most recently updated first, ties
/// broken by descending id. Rendered as `<updated_at micros>.<session uuid>`.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
struct ListCursor {
    updated_at_micros: i64,
    id: SessionId,
}

impl ListCursor {
    fn of(summary: &SessionSummary) -> Self {
        Self { updated_at_micros: summary.updated_at.timestamp_micros(), id: summary.id }
    }

    fn parse(value: &str) -> Result<Self, ApiError> {
        let invalid = || ApiError::bad_request("invalid_cursor", "cursor is not a session cursor");
        let (micros, id) = value.split_once('.').ok_or_else(invalid)?;
        Ok(Self {
            updated_at_micros: micros.parse().map_err(|_| invalid())?,
            id: id.parse().map_err(|_| invalid())?,
        })
    }

    fn render(self) -> String {
        format!("{}.{}", self.updated_at_micros, self.id.into_uuid().simple())
    }
}

fn parse_status(value: &str) -> Result<SessionStatus, ApiError> {
    serde_json::from_value(serde_json::Value::String(value.to_owned())).map_err(|_| {
        ApiError::bad_request(
            "invalid_query",
            "status must be one of idle, running, waiting_for_approval, failed",
        )
    })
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
    params: Result<Query<ListQuery>, QueryRejection>,
) -> Result<Json<SessionListResponse>, ApiError> {
    let params = query(params)?;
    let limit = page_size(params.limit)?;
    let after = params.cursor.as_deref().map(ListCursor::parse).transpose()?;
    let status = params.status.as_deref().map(parse_status).transpose()?;
    let workspace = match params.workspace.as_deref() {
        Some("") => {
            return Err(ApiError::bad_request("invalid_query", "workspace must not be empty"));
        }
        Some(path) => Some(WorkspaceFilter::new(path).await),
        None => None,
    };

    let mut summaries = server.store().list().await?;
    summaries.sort_by_key(|summary| std::cmp::Reverse(ListCursor::of(summary)));

    let mut sessions = Vec::with_capacity(limit.min(summaries.len()));
    let mut next_cursor = None;
    for summary in summaries {
        let position = ListCursor::of(&summary);
        if after.is_some_and(|after| position >= after)
            || status.is_some_and(|status| summary.status != status)
            || server.is_deleted(summary.id)
        {
            continue;
        }
        if let Some(filter) = &workspace {
            // Summaries do not carry the workspace, so matching needs the snapshot.
            match server.store().load(summary.id).await {
                Ok(session) if filter.matches(&session.workspace) => {}
                Ok(_) | Err(StoreError::NotFound(_)) => continue,
                Err(error) => return Err(error.into()),
            }
        }
        if sessions.len() == limit {
            // One more match exists, so the page that was just filled is not the last.
            next_cursor = sessions.last().map(|(cursor, _): &(ListCursor, _)| cursor.render());
            break;
        }
        sessions.push((
            position,
            SessionSummaryResponse {
                id: summary.id,
                title: summary.title,
                status: summary.status,
                updated_at: summary.updated_at,
                message_count: summary.message_count,
            },
        ));
    }
    let sessions = sessions.into_iter().map(|(_, session)| session).collect();
    Ok(Json(SessionListResponse { sessions, next_cursor }))
}

/// Matches a session workspace against a requested path, both as given and
/// with symlinks resolved (sessions store the canonical workspace root).
struct WorkspaceFilter {
    raw: PathBuf,
    canonical: Option<PathBuf>,
}

impl WorkspaceFilter {
    async fn new(path: &str) -> Self {
        let raw = PathBuf::from(path);
        let canonical = tokio::fs::canonicalize(&raw)
            .await
            .ok()
            .map(|canonical| dunce::simplified(&canonical).to_path_buf());
        Self { raw, canonical }
    }

    fn matches(&self, workspace: &FsPath) -> bool {
        workspace == self.raw || self.canonical.as_deref() == Some(workspace)
    }
}

pub(crate) async fn show(
    State(server): State<Server>,
    ApiPath(id): ApiPath<String>,
) -> Result<Json<Session>, ApiError> {
    Ok(Json(server.load_session(session_id(&id)?).await?))
}

pub(crate) async fn delete(
    State(server): State<Server>,
    ApiPath(id): ApiPath<String>,
) -> Result<StatusCode, ApiError> {
    let id = session_id(&id)?;
    server.load_session(id).await?;
    if server.runs().active_run(id).is_some() {
        return Err(ApiError::conflict(
            "session_busy",
            "the session has an active run; cancel it before deleting the session",
        ));
    }
    server.deleter().delete(id).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cursors_round_trip_and_reject_garbage() {
        let cursor = ListCursor { updated_at_micros: -5, id: SessionId::new() };
        assert_eq!(ListCursor::parse(&cursor.render()).unwrap(), cursor);
        for bad in ["", ".", "1", "x.y", "1.not-a-uuid", "9999999999999999999999.x"] {
            assert_eq!(ListCursor::parse(bad).unwrap_err().code(), "invalid_cursor", "{bad}");
        }
    }

    #[test]
    fn statuses_parse_from_their_wire_names() {
        assert_eq!(
            parse_status("waiting_for_approval").unwrap(),
            SessionStatus::WaitingForApproval
        );
        assert_eq!(parse_status("Idle").unwrap_err().code(), "invalid_query");
    }
}
