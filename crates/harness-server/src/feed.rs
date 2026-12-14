//! Ordered, gap-free event delivery on top of the runtime's lossy broadcast.
//!
//! The runtime appends every event to the durable store *before* broadcasting
//! it, and broadcast receivers drop events when they fall behind. A feed
//! therefore treats the broadcast as a low-latency hint and the store as the
//! source of truth: whenever it notices a gap (a skipped sequence number or a
//! `Lagged` notification) it re-reads the store and continues from its cursor.
//! Subscribers consequently observe each event exactly once and in order.
//!
//! `next` is cancel-safe on both feeds, so they can be polled from `select!`.

use std::{
    collections::{HashMap, VecDeque},
    sync::Arc,
};

use chrono::{DateTime, Duration, Utc};
use harness_core::{Event, EventKind, SessionId};
use harness_runtime::SessionStore;
use tokio::sync::broadcast::{
    self,
    error::{RecvError, TryRecvError},
};

use crate::{ApiError, Server, error::resync_required};

/// Sessions whose position a [`GlobalFeed`] remembers at once.
const MAX_TRACKED_SESSIONS: usize = 16_384;

/// What a feed yields.
#[derive(Debug)]
pub(crate) enum FeedItem {
    Event(Event),
    /// Durable history moved backwards (the store was reset); the feed restarts
    /// from the beginning of the new history.
    Resync {
        session_id: SessionId,
        cursor: u64,
        latest_sequence: u64,
    },
    /// The store could not be read, so continuity can no longer be guaranteed.
    /// This is the last item; clients should reconnect with their cursor.
    Unavailable {
        cursor: Option<u64>,
    },
}

/// The SSE `event:` name and JSON-RPC notification kind for an event.
pub(crate) fn event_name(kind: &EventKind) -> &'static str {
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

/// Reject cursors that do not name a position inside `history`.
pub(crate) fn validate_cursor(
    session_id: SessionId,
    cursor: u64,
    history: &[Event],
) -> Result<(), ApiError> {
    let latest_sequence = history.last().map_or(0, |event| event.sequence);
    let before_history = history
        .first()
        .is_some_and(|first| cursor.checked_add(1).is_some_and(|next| next < first.sequence));
    if cursor > latest_sequence || before_history {
        return Err(resync_required(session_id, latest_sequence));
    }
    Ok(())
}

/// Receive from the broadcast, either waiting for the next event or, when
/// `wait` is false, returning `None` as soon as the channel is empty.
async fn receive(
    receiver: &mut broadcast::Receiver<Event>,
    wait: bool,
) -> Option<Result<Event, RecvError>> {
    if wait {
        return Some(receiver.recv().await);
    }
    match receiver.try_recv() {
        Ok(event) => Some(Ok(event)),
        Err(TryRecvError::Empty) => None,
        Err(TryRecvError::Lagged(skipped)) => Some(Err(RecvError::Lagged(skipped))),
        Err(TryRecvError::Closed) => Some(Err(RecvError::Closed)),
    }
}

/// Every event of one session after a cursor: durable replay, then live.
pub(crate) struct SessionFeed {
    store: Arc<dyn SessionStore>,
    receiver: broadcast::Receiver<Event>,
    session_id: SessionId,
    /// Sequence of the last event handed to `backlog` (and so to the consumer).
    cursor: u64,
    backlog: VecDeque<FeedItem>,
    needs_backfill: bool,
    closed: bool,
}

impl SessionFeed {
    /// Start after sequence `cursor` (zero replays the whole session).
    pub(crate) async fn open(
        server: &Server,
        session_id: SessionId,
        cursor: u64,
    ) -> Result<Self, ApiError> {
        // Subscribe first: anything committed while history is being read then
        // also arrives on the receiver, and the cursor check removes the overlap.
        let receiver = server.agent().subscribe();
        let history = server.session_events(session_id).await?;
        validate_cursor(session_id, cursor, &history)?;
        let mut feed = Self {
            store: server.store().clone(),
            receiver,
            session_id,
            cursor,
            backlog: VecDeque::new(),
            needs_backfill: false,
            closed: false,
        };
        feed.enqueue(history);
        Ok(feed)
    }

    fn enqueue(&mut self, history: Vec<Event>) {
        let latest_sequence = history.last().map_or(0, |event| event.sequence);
        if latest_sequence < self.cursor {
            self.backlog.push_back(FeedItem::Resync {
                session_id: self.session_id,
                cursor: self.cursor,
                latest_sequence,
            });
            self.cursor = 0;
        }
        for event in history {
            if event.sequence > self.cursor {
                self.cursor = event.sequence;
                self.backlog.push_back(FeedItem::Event(event));
            }
        }
    }

    async fn backfill(&mut self) {
        // The flag survives cancellation of the store read, so a dropped
        // `next` future cannot lose the knowledge that events were missed.
        match self.store.events(self.session_id).await {
            Ok(history) => self.enqueue(history),
            Err(error) => {
                tracing::error!(session_id = %self.session_id, %error, "event backfill failed");
                self.backlog.push_back(FeedItem::Unavailable { cursor: Some(self.cursor) });
                self.closed = true;
            }
        }
        self.needs_backfill = false;
    }

    /// The next item, or `None` once the feed has ended.
    pub(crate) async fn next(&mut self) -> Option<FeedItem> {
        self.step(true).await
    }

    /// The next item that has already been emitted, or `None` when the feed is
    /// caught up. Used to flush a stream that is about to be closed.
    pub(crate) async fn next_buffered(&mut self) -> Option<FeedItem> {
        self.step(false).await
    }

    async fn step(&mut self, wait: bool) -> Option<FeedItem> {
        loop {
            if let Some(item) = self.backlog.pop_front() {
                return Some(item);
            }
            if self.closed {
                return None;
            }
            if self.needs_backfill {
                self.backfill().await;
                continue;
            }
            match receive(&mut self.receiver, wait).await? {
                Ok(event) if event.session_id != self.session_id => {}
                Ok(event) if event.sequence <= self.cursor => {}
                Ok(event) if event.sequence == self.cursor + 1 => {
                    self.cursor = event.sequence;
                    return Some(FeedItem::Event(event));
                }
                Ok(_) | Err(RecvError::Lagged(_)) => self.needs_backfill = true,
                Err(RecvError::Closed) => self.closed = true,
            }
        }
    }
}

/// Live events of every session, from the moment the feed is opened.
///
/// There is no global sequence, so the feed cannot replay the past; it does
/// guarantee per-session order and completeness from its opening onwards.
pub(crate) struct GlobalFeed {
    server: Server,
    receiver: broadcast::Receiver<Event>,
    cursors: HashMap<SessionId, u64>,
    /// Events of not-yet-seen sessions older than this are not this feed's concern.
    horizon: DateTime<Utc>,
    backlog: VecDeque<FeedItem>,
    backfill_all: bool,
    backfill_one: Option<SessionId>,
    closed: bool,
}

impl GlobalFeed {
    pub(crate) fn open(server: &Server) -> Self {
        let receiver = server.agent().subscribe();
        Self {
            server: server.clone(),
            receiver,
            cursors: HashMap::new(),
            // An event is timestamped just before it is stored and broadcast, so
            // one stamped slightly before now may still be ahead on the channel.
            horizon: Utc::now() - Duration::seconds(1),
            backlog: VecDeque::new(),
            backfill_all: false,
            backfill_one: None,
            closed: false,
        }
    }

    fn remember(&mut self, session_id: SessionId, sequence: u64) {
        if self.cursors.len() >= MAX_TRACKED_SESSIONS && !self.cursors.contains_key(&session_id) {
            // Forgetting a session only costs gap detection for it until its
            // next event; it can never cause a duplicate or a reordering.
            if let Some(evicted) = self.cursors.keys().next().copied() {
                self.cursors.remove(&evicted);
            }
        }
        self.cursors.insert(session_id, sequence);
    }

    fn fail(&mut self) {
        self.backlog.push_back(FeedItem::Unavailable { cursor: None });
        self.closed = true;
    }

    /// Queue what `session_id` has beyond this feed's position in it.
    async fn catch_up(&mut self, session_id: SessionId) -> Result<(), ()> {
        let history = match self.server.store().events(session_id).await {
            Ok(history) => history,
            Err(harness_runtime::StoreError::NotFound(_)) => return Ok(()),
            Err(error) => {
                tracing::error!(%session_id, %error, "event backfill failed");
                return Err(());
            }
        };
        let known = self.cursors.get(&session_id).copied();
        let latest_sequence = history.last().map_or(0, |event| event.sequence);
        let mut cursor = match known {
            Some(cursor) if latest_sequence < cursor => {
                self.backlog.push_back(FeedItem::Resync { session_id, cursor, latest_sequence });
                Some(0)
            }
            other => other,
        };
        for event in history {
            let wanted = match cursor {
                Some(cursor) => event.sequence > cursor,
                None => event.timestamp >= self.horizon,
            };
            if wanted {
                cursor = Some(event.sequence);
                self.backlog.push_back(FeedItem::Event(event));
            }
        }
        if let Some(cursor) = cursor {
            self.remember(session_id, cursor);
        }
        Ok(())
    }

    async fn catch_up_everything(&mut self) -> Result<(), ()> {
        let summaries = self.server.store().list().await.map_err(|error| {
            tracing::error!(%error, "session listing for event backfill failed");
        })?;
        for summary in summaries {
            let relevant =
                self.cursors.contains_key(&summary.id) || summary.updated_at >= self.horizon;
            if relevant && !self.server.is_deleted(summary.id) {
                self.catch_up(summary.id).await?;
            }
        }
        Ok(())
    }

    pub(crate) async fn next(&mut self) -> Option<FeedItem> {
        self.step(true).await
    }

    /// See [`SessionFeed::next_buffered`].
    pub(crate) async fn next_buffered(&mut self) -> Option<FeedItem> {
        self.step(false).await
    }

    async fn step(&mut self, wait: bool) -> Option<FeedItem> {
        loop {
            if let Some(item) = self.backlog.pop_front() {
                return Some(item);
            }
            if self.closed {
                return None;
            }
            // The flags are cleared only after the catch-up completed, so a
            // cancelled `next` repeats it. Repeating is idempotent because the
            // cursors advance together with the backlog.
            if self.backfill_all {
                if self.catch_up_everything().await.is_err() {
                    self.fail();
                }
                self.backfill_all = false;
                self.backfill_one = None;
                continue;
            }
            if let Some(session_id) = self.backfill_one {
                if self.catch_up(session_id).await.is_err() {
                    self.fail();
                }
                self.backfill_one = None;
                continue;
            }
            match receive(&mut self.receiver, wait).await? {
                Ok(event) if self.server.is_deleted(event.session_id) => {}
                Ok(event) => match self.cursors.get(&event.session_id).copied() {
                    Some(cursor) if event.sequence <= cursor => {}
                    Some(cursor) if event.sequence > cursor + 1 => {
                        self.backfill_one = Some(event.session_id);
                    }
                    _ => {
                        self.remember(event.session_id, event.sequence);
                        return Some(FeedItem::Event(event));
                    }
                },
                Err(RecvError::Lagged(_)) => self.backfill_all = true,
                Err(RecvError::Closed) => self.closed = true,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn events(session_id: SessionId, sequences: std::ops::RangeInclusive<u64>) -> Vec<Event> {
        sequences
            .map(|sequence| Event::new(session_id, sequence, EventKind::RunCancelled))
            .collect()
    }

    #[test]
    fn cursors_must_point_inside_the_available_history() {
        let id = SessionId::new();
        let history = events(id, 3..=5);
        for ok in [2, 3, 5] {
            assert!(validate_cursor(id, ok, &history).is_ok(), "{ok}");
        }
        for bad in [0, 1, 6, u64::MAX] {
            let error = validate_cursor(id, bad, &history).unwrap_err();
            assert_eq!(error.code(), "resync_required", "{bad}");
        }
        assert!(validate_cursor(id, 0, &[]).is_ok());
        assert!(validate_cursor(id, 1, &[]).is_err());
    }

    #[test]
    fn every_event_kind_has_a_distinct_name() {
        let message = harness_core::Message::user("x");
        let id = message.id;
        let kinds = [
            EventKind::SessionCreated {
                title: "t".into(),
                workspace: "/".into(),
                model: "m".into(),
            },
            EventKind::RunStarted { model: "m".into() },
            EventKind::RunFinished {
                reason: harness_core::FinishReason::Completed,
                usage: harness_core::Usage::default(),
            },
            EventKind::RunCancelled,
            EventKind::Message(message),
            EventKind::TextDelta { message_id: id, delta: "d".into() },
            EventKind::ReasoningDelta { message_id: id, delta: "d".into() },
            EventKind::ApprovalRequested { call_id: "c".into(), reason: "r".into() },
            EventKind::ApprovalResolved { call_id: "c".into(), approved: true },
            EventKind::Warning { message: "w".into() },
            EventKind::Error { message: "e".into(), recoverable: false },
            EventKind::Checkpoint { label: "l".into() },
        ];
        let names: std::collections::HashSet<_> = kinds.iter().map(event_name).collect();
        assert_eq!(names.len(), kinds.len());
        // Names match the serialized `kind.type` tag so clients need one vocabulary.
        for kind in &kinds {
            assert_eq!(serde_json::to_value(kind).unwrap()["type"], event_name(kind));
        }
    }
}
