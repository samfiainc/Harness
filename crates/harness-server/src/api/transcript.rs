//! Read-only views of a session's transcript, plus forking.

use axum::{
    Json,
    extract::{Query, State, rejection::QueryRejection},
    http::{
        HeaderMap, HeaderValue, StatusCode,
        header::{CONTENT_TYPE, LOCATION},
    },
    response::{IntoResponse, Response},
};
use harness_core::{Event, Message, Session, SessionId, SessionStatus};
use harness_runtime::{ExportOptions, NoRedaction, export_json, export_markdown, fork_session};
use serde::{Deserialize, Serialize};

use super::{ApiPath, page_size, query, session_id};
use crate::{ApiError, Server, feed::validate_cursor, sse::replay_cursor};

#[derive(Debug, Default, Deserialize)]
pub(crate) struct MessagesQuery {
    limit: Option<u64>,
    cursor: Option<String>,
}

#[derive(Serialize)]
pub(crate) struct MessagesResponse {
    messages: Vec<Message>,
    /// Total number of messages in the session when the page was read.
    total: usize,
    /// Pass as `cursor` to fetch the next page; `null` once the end is reached.
    next_cursor: Option<String>,
}

/// Messages in transcript order. The cursor is the number of messages already
/// consumed, so it stays valid as the transcript grows.
pub(crate) async fn messages(
    State(server): State<Server>,
    ApiPath(id): ApiPath<String>,
    params: Result<Query<MessagesQuery>, QueryRejection>,
) -> Result<Json<MessagesResponse>, ApiError> {
    let id = session_id(&id)?;
    let params = query(params)?;
    let limit = page_size(params.limit)?;
    let offset = match params.cursor.as_deref() {
        None => 0,
        Some(cursor) => cursor.parse::<usize>().map_err(|_| {
            ApiError::bad_request("invalid_cursor", "cursor is not a message cursor")
        })?,
    };
    let session = server.load_session(id).await?;
    let total = session.messages.len();
    if offset > total {
        return Err(ApiError::bad_request(
            "invalid_cursor",
            "cursor is beyond the end of the transcript",
        ));
    }
    let end = offset.saturating_add(limit).min(total);
    let messages = session.messages.into_iter().skip(offset).take(end - offset).collect();
    let next_cursor = (end < total).then(|| end.to_string());
    Ok(Json(MessagesResponse { messages, total, next_cursor }))
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct EventsQuery {
    pub(crate) after: Option<String>,
    pub(crate) limit: Option<u64>,
}

#[derive(Serialize)]
pub(crate) struct EventsResponse {
    events: Vec<Event>,
    /// Sequence of the newest durable event when the page was read.
    latest_sequence: u64,
    /// Pass as `after` to continue; equals the request's `after` for an empty page.
    next_after: u64,
    /// Whether more events were already available beyond this page.
    has_more: bool,
}

/// Durable events with a sequence greater than `after`, oldest first.
pub(crate) async fn events(
    State(server): State<Server>,
    ApiPath(id): ApiPath<String>,
    params: Result<Query<EventsQuery>, QueryRejection>,
) -> Result<Json<EventsResponse>, ApiError> {
    let id = session_id(&id)?;
    let params = query(params)?;
    let limit = page_size(params.limit)?;
    let after = replay_cursor(params.after.as_deref(), &HeaderMap::new())?;
    let history = server.session_events(id).await?;
    validate_cursor(id, after, &history)?;
    let latest_sequence = history.last().map_or(0, |event| event.sequence);
    let events: Vec<Event> =
        history.into_iter().filter(|event| event.sequence > after).take(limit).collect();
    let next_after = events.last().map_or(after, |event| event.sequence);
    let has_more = next_after < latest_sequence;
    Ok(Json(EventsResponse { events, latest_sequence, next_after, has_more }))
}

#[derive(Serialize)]
pub(crate) struct ForkResponse {
    session: Session,
    source_session_id: SessionId,
}

/// Copy a session and its history into a new, independent session.
pub(crate) async fn fork(
    State(server): State<Server>,
    ApiPath(id): ApiPath<String>,
) -> Result<impl IntoResponse, ApiError> {
    let id = session_id(&id)?;
    server.load_session(id).await?;
    if server.runs().active_run(id).is_some() {
        return Err(ApiError::conflict(
            "session_busy",
            "the session has an active run; fork it once the run has finished",
        ));
    }
    let mut forked = fork_session(server.store().as_ref(), id).await?;
    if matches!(forked.session.status, SessionStatus::Running | SessionStatus::WaitingForApproval) {
        // No run is executing in the copy, whatever the source snapshot claimed
        // (for example after a crash). Leave the fork ready to accept a prompt.
        forked.session.status = SessionStatus::Idle;
        server.store().save(&forked.session).await?;
    }
    let location = format!("/v1/sessions/{}", forked.session.id.into_uuid());
    let body =
        ForkResponse { session: forked.session, source_session_id: forked.source_session_id };
    Ok((StatusCode::CREATED, [(LOCATION, location)], Json(body)))
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct ExportQuery {
    format: Option<String>,
    include_events: Option<bool>,
}

/// Render the whole transcript as JSON or Markdown. Nothing is externalised
/// into side files: the response is self-contained.
pub(crate) async fn export(
    State(server): State<Server>,
    ApiPath(id): ApiPath<String>,
    params: Result<Query<ExportQuery>, QueryRejection>,
) -> Result<Response, ApiError> {
    let id = session_id(&id)?;
    let params = query(params)?;
    let markdown = match params.format.as_deref() {
        None | Some("json") => false,
        Some("markdown") => true,
        Some(_) => {
            return Err(ApiError::bad_request(
                "invalid_export_format",
                "format must be json or markdown",
            ));
        }
    };
    let session = server.load_session(id).await?;
    let include_events = params.include_events.unwrap_or(false);
    let events = if include_events { server.session_events(id).await? } else { Vec::new() };
    let options = ExportOptions { include_events, max_inline_bytes: usize::MAX };
    let (export, content_type) = if markdown {
        (export_markdown(&session, &events, options, &NoRedaction)?, "text/markdown; charset=utf-8")
    } else {
        (export_json(&session, &events, options, &NoRedaction)?, "application/json")
    };
    let mut response = export.content.into_response();
    response.headers_mut().insert(CONTENT_TYPE, HeaderValue::from_static(content_type));
    Ok(response)
}
