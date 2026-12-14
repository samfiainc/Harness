use std::{convert::Infallible, time::Duration};

use axum::{
    extract::{Path, Query, State, rejection::QueryRejection},
    http::HeaderMap,
    response::{
        Sse,
        sse::{Event as SseEvent, KeepAlive},
    },
};
use harness_core::{Event, EventKind, SessionId};
use harness_runtime::StoreError;
use serde::Deserialize;
use serde_json::json;
use tokio::sync::broadcast::error::RecvError;

use crate::{ApiError, Server, error::resync_required};

const KEEP_ALIVE_INTERVAL: Duration = Duration::from_secs(15);

#[derive(Debug, Deserialize)]
pub(crate) struct EventQuery {
    after: Option<String>,
}

pub(crate) async fn stream_events(
    State(server): State<Server>,
    Path(session_id): Path<String>,
    headers: HeaderMap,
    query: Result<Query<EventQuery>, QueryRejection>,
) -> Result<Sse<impl futures::Stream<Item = Result<SseEvent, Infallible>>>, ApiError> {
    let session_id = parse_session_id(&session_id)?;
    let Query(query) = query
        .map_err(|rejection| ApiError::bad_request("invalid_event_query", rejection.body_text()))?;
    let cursor = replay_cursor(query.after.as_deref(), &headers)?;

    // Subscribe first so events committed while history is read arrive on the live
    // receiver. The cursor checks below remove any duplicates from this handoff.
    let mut receiver = server.agent().subscribe();
    let history = server.session_events(session_id).await?;
    validate_cursor(session_id, cursor, &history)?;
    let replay = history.into_iter().filter(|event| event.sequence > cursor).collect::<Vec<_>>();
    let store = server.store().clone();

    let stream = async_stream::stream! {
        let mut cursor = cursor;
        for event in replay {
            cursor = event.sequence;
            yield Ok(runtime_event(event));
        }

        loop {
            match receiver.recv().await {
                Ok(event) if event.session_id != session_id || event.sequence <= cursor => {}
                Ok(event) if event.sequence == cursor + 1 => {
                    cursor = event.sequence;
                    yield Ok(runtime_event(event));
                }
                Ok(event) => {
                    tracing::warn!(
                        %session_id,
                        expected = cursor + 1,
                        actual = event.sequence,
                        "live event sequence gap; resynchronizing from durable history"
                    );
                    match store.events(session_id).await {
                        Ok(history) => {
                            for message in resynchronize(&history, &mut cursor, session_id, "sequence_gap") {
                                yield Ok(message);
                            }
                        }
                        Err(error) => {
                            yield Ok(stream_error(session_id, cursor, &error));
                            break;
                        }
                    }
                }
                Err(RecvError::Lagged(skipped)) => {
                    tracing::warn!(%session_id, skipped, "event subscriber lagged; resynchronizing");
                    match store.events(session_id).await {
                        Ok(history) => {
                            for message in resynchronize(&history, &mut cursor, session_id, "lagged") {
                                yield Ok(message);
                            }
                        }
                        Err(error) => {
                            yield Ok(stream_error(session_id, cursor, &error));
                            break;
                        }
                    }
                }
                Err(RecvError::Closed) => break,
            }
        }
    };

    Ok(Sse::new(stream)
        .keep_alive(KeepAlive::new().interval(KEEP_ALIVE_INTERVAL).text("keepalive")))
}

fn replay_cursor(after: Option<&str>, headers: &HeaderMap) -> Result<u64, ApiError> {
    let value = match after {
        Some(value) => Some(value),
        None => headers
            .get("last-event-id")
            .map(|value| {
                value.to_str().map_err(|_| {
                    ApiError::bad_request(
                        "invalid_cursor",
                        "Last-Event-ID must be an event sequence",
                    )
                })
            })
            .transpose()?,
    };
    value.map_or(Ok(0), |value| {
        value.parse::<u64>().map_err(|_| {
            ApiError::bad_request(
                "invalid_cursor",
                "replay cursor must be a non-negative event sequence",
            )
        })
    })
}

fn validate_cursor(session_id: SessionId, cursor: u64, history: &[Event]) -> Result<(), ApiError> {
    let latest_sequence = history.last().map_or(0, |event| event.sequence);
    let before_history = history
        .first()
        .is_some_and(|first| cursor.checked_add(1).is_some_and(|next| next < first.sequence));
    if cursor > latest_sequence || before_history {
        return Err(resync_required(session_id, latest_sequence));
    }
    Ok(())
}

fn resynchronize(
    history: &[Event],
    cursor: &mut u64,
    session_id: SessionId,
    reason: &'static str,
) -> Vec<SseEvent> {
    let previous_cursor = *cursor;
    let latest_sequence = history.last().map_or(0, |event| event.sequence);
    let notification = json!({
        "session_id": session_id,
        "cursor": previous_cursor,
        "latest_sequence": latest_sequence,
        "reason": reason,
    });
    let mut messages = vec![SseEvent::default().event("resync").data(notification.to_string())];

    // A reset store may have moved its newest cursor backwards. In that case,
    // replay its new history from the beginning instead of skipping it forever.
    if latest_sequence < *cursor {
        *cursor = 0;
    }
    for event in history {
        if event.sequence <= *cursor {
            continue;
        }
        *cursor = event.sequence;
        messages.push(runtime_event(event.clone()));
    }
    messages
}

fn runtime_event(event: Event) -> SseEvent {
    let name = event_name(&event.kind);
    match serde_json::to_string(&event) {
        Ok(data) => SseEvent::default().event(name).id(event.sequence.to_string()).data(data),
        Err(error) => SseEvent::default().event("error").data(
            json!({
                "error": {
                    "code": "event_serialization_failed",
                    "message": error.to_string(),
                }
            })
            .to_string(),
        ),
    }
}

fn stream_error(session_id: SessionId, cursor: u64, error: &StoreError) -> SseEvent {
    tracing::error!(%session_id, cursor, %error, "event resynchronization failed");
    SseEvent::default().event("error").data(
        json!({
            "error": {
                "code": "event_history_unavailable",
                "message": "durable event history is temporarily unavailable",
            },
            "session_id": session_id,
            "cursor": cursor,
        })
        .to_string(),
    )
}

fn parse_session_id(value: &str) -> Result<SessionId, ApiError> {
    value
        .parse()
        .map_err(|_| ApiError::bad_request("invalid_session_id", "invalid session identifier"))
}

fn event_name(kind: &EventKind) -> &'static str {
    match kind {
        EventKind::SessionCreated { .. } => "session_created",
        EventKind::RunStarted { .. } => "run_started",
        EventKind::RunFinished { .. } => "run_finished",
        EventKind::RunCancelled => "run_cancelled",
        EventKind::Message(_) => "message",
        EventKind::TextDelta { .. } => "text_delta",
        EventKind::ReasoningDelta { .. } => "reasoning_delta",
        EventKind::ToolCallStarted(_) => "tool_call_started",
        EventKind::ToolCallFinished(_) => "tool_call_finished",
        EventKind::ApprovalRequested { .. } => "approval_requested",
        EventKind::ApprovalResolved { .. } => "approval_resolved",
        EventKind::Warning { .. } => "warning",
        EventKind::Error { .. } => "error",
        EventKind::Checkpoint { .. } => "checkpoint",
    }
}
