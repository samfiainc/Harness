//! Server-sent event streams.
//!
//! Frames carry the serialized [`harness_core::Event`] as `data`, its kind as
//! the SSE `event` name and, on per-session streams, its sequence as `id`, so
//! a reconnecting `EventSource` resumes exactly where it stopped by sending
//! `Last-Event-ID`.

use std::convert::Infallible;

use axum::{
    extract::{Query, State, rejection::QueryRejection},
    http::{HeaderMap, StatusCode, header::ACCEPT},
    response::{
        IntoResponse, Response, Sse,
        sse::{Event as SseEvent, KeepAlive},
    },
};
use futures::Stream;
use harness_core::Event;
use serde::Deserialize;
use serde_json::json;

use crate::{
    ApiError, Server,
    api::{self, ApiPath, query, session_id},
    feed::{FeedItem, GlobalFeed, SessionFeed, event_name},
};

#[derive(Debug, Default, Deserialize)]
pub(crate) struct StreamQuery {
    after: Option<String>,
}

/// `GET /v1/sessions/{session_id}/stream`
pub(crate) async fn session_stream(
    State(server): State<Server>,
    ApiPath(id): ApiPath<String>,
    headers: HeaderMap,
    params: Result<Query<StreamQuery>, QueryRejection>,
) -> Result<Response, ApiError> {
    let id = session_id(&id)?;
    let params = query(params)?;
    let cursor = replay_cursor(params.after.as_deref(), &headers)?;
    let mut feed = SessionFeed::open(&server, id, cursor).await?;
    let closed = server.streams_closed().clone();
    let stream = async_stream::stream! {
        loop {
            let item = tokio::select! {
                biased;
                // Shutting down: deliver what was already emitted, then end.
                () = closed.cancelled() => feed.next_buffered().await,
                item = feed.next() => item,
            };
            let Some(item) = item else { break };
            let last = matches!(item, FeedItem::Unavailable { .. });
            yield Ok(frame(item, true));
            if last {
                break;
            }
        }
    };
    Ok(respond(&server, stream))
}

/// `GET /v1/events`: live events of every session.
pub(crate) async fn global_stream(State(server): State<Server>) -> Response {
    let mut feed = GlobalFeed::open(&server);
    let closed = server.streams_closed().clone();
    let stream = async_stream::stream! {
        loop {
            let item = tokio::select! {
                biased;
                () = closed.cancelled() => feed.next_buffered().await,
                item = feed.next() => item,
            };
            let Some(item) = item else { break };
            let last = matches!(item, FeedItem::Unavailable { .. });
            // Sequences are per session, so they cannot serve as the id of a
            // multiplexed stream; this stream is live-only and has no ids.
            yield Ok(frame(item, false));
            if last {
                break;
            }
        }
    };
    respond(&server, stream)
}

/// `GET /v1/sessions/{session_id}/events`: a page of durable events as JSON.
/// Clients that ask for `text/event-stream` get the live stream instead, which
/// is what this path served before `/stream` existed.
pub(crate) async fn session_events(
    state: State<Server>,
    path: ApiPath<String>,
    headers: HeaderMap,
    params: Result<Query<api::transcript::EventsQuery>, QueryRejection>,
) -> Result<Response, ApiError> {
    if !wants_event_stream(&headers) {
        return api::transcript::events(state, path, params).await.map(IntoResponse::into_response);
    }
    let after = query(params)?.after;
    session_stream(state, path, headers, Ok(Query(StreamQuery { after }))).await
}

fn wants_event_stream(headers: &HeaderMap) -> bool {
    headers
        .get_all(ACCEPT)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .any(|media| {
            media
                .split(';')
                .next()
                .is_some_and(|m| m.trim().eq_ignore_ascii_case("text/event-stream"))
        })
}

fn respond(
    server: &Server,
    stream: impl Stream<Item = Result<SseEvent, Infallible>> + Send + 'static,
) -> Response {
    let keep_alive =
        KeepAlive::new().interval(server.config().keep_alive_interval).text("keepalive");
    (StatusCode::OK, Sse::new(stream).keep_alive(keep_alive)).into_response()
}

/// The explicit `after` parameter wins over `Last-Event-ID`; neither means zero.
pub(crate) fn replay_cursor(after: Option<&str>, headers: &HeaderMap) -> Result<u64, ApiError> {
    let invalid = || {
        ApiError::bad_request(
            "invalid_cursor",
            "replay cursor must be a non-negative event sequence",
        )
    };
    let value = match after {
        Some(value) => Some(value),
        None => match headers.get("last-event-id") {
            Some(value) => Some(value.to_str().map_err(|_| invalid())?),
            None => None,
        },
    };
    value.map_or(Ok(0), |value| value.trim().parse::<u64>().map_err(|_| invalid()))
}

fn frame(item: FeedItem, with_id: bool) -> SseEvent {
    match item {
        FeedItem::Event(event) => event_frame(&event, with_id),
        FeedItem::Resync { session_id, cursor, latest_sequence } => {
            SseEvent::default().event("resync").data(
                json!({
                    "session_id": session_id,
                    "cursor": cursor,
                    "latest_sequence": latest_sequence,
                    "reason": "history_reset",
                })
                .to_string(),
            )
        }
        FeedItem::Unavailable { cursor } => {
            let problem = ApiError::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "event_history_unavailable",
                "durable event history is temporarily unavailable; reconnect to resume",
            )
            .with_details(json!({ "cursor": cursor }));
            SseEvent::default().event("stream_error").data(problem.problem_json().to_string())
        }
    }
}

fn event_frame(event: &Event, with_id: bool) -> SseEvent {
    match serde_json::to_string(event) {
        Ok(data) => {
            let frame = SseEvent::default().event(event_name(&event.kind)).data(data);
            if with_id { frame.id(event.sequence.to_string()) } else { frame }
        }
        Err(error) => {
            tracing::error!(%error, "event serialization failed");
            let problem = ApiError::internal("event serialization failed");
            SseEvent::default().event("stream_error").data(problem.problem_json().to_string())
        }
    }
}

#[cfg(test)]
mod tests {
    use axum::http::HeaderValue;

    use super::*;

    fn headers(pairs: &[(&'static str, &'static str)]) -> HeaderMap {
        pairs
            .iter()
            .map(|(name, value)| (name.parse().unwrap(), HeaderValue::from_static(value)))
            .collect::<HeaderMap>()
    }

    #[test]
    fn the_query_cursor_takes_precedence_over_last_event_id() {
        let last = headers(&[("last-event-id", "7")]);
        assert_eq!(replay_cursor(None, &HeaderMap::new()).unwrap(), 0);
        assert_eq!(replay_cursor(None, &last).unwrap(), 7);
        assert_eq!(replay_cursor(Some("3"), &last).unwrap(), 3);
        for bad in ["", "-1", "1.5", "abc", "18446744073709551616"] {
            assert_eq!(replay_cursor(Some(bad), &last).unwrap_err().code(), "invalid_cursor");
        }
        let garbage = headers(&[("last-event-id", "ses:4")]);
        assert_eq!(replay_cursor(None, &garbage).unwrap_err().code(), "invalid_cursor");
    }

    #[test]
    fn event_stream_negotiation_reads_the_accept_header() {
        assert!(wants_event_stream(&headers(&[("accept", "text/event-stream")])));
        assert!(wants_event_stream(&headers(&[(
            "accept",
            "application/json, Text/Event-Stream;q=0.9"
        )])));
        assert!(!wants_event_stream(&headers(&[("accept", "application/json")])));
        assert!(!wants_event_stream(&headers(&[("accept", "*/*")])));
        assert!(!wants_event_stream(&HeaderMap::new()));
    }
}
