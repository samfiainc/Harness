//! Bookkeeping for runs started through this server.
//!
//! The manager enforces "one active run per session" and the global
//! concurrency limit, owns each run's cancellation token, and keeps a bounded
//! set of finished run reports. Anything older is reconstructed from the
//! durable event log by [`run_from_events`].

use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::Duration,
};

use chrono::{DateTime, Utc};
use harness_core::{Event, EventKind, FinishReason, Role, RunId, SessionId, Usage};
use harness_runtime::RunReport;
use serde::Serialize;
use serde_json::Value;
use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore};
use tokio_util::sync::CancellationToken;

use crate::ApiError;

/// Lifecycle of a run as observed through the API.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RunStatus {
    /// Executing in this server process.
    Running,
    /// Reached a normal terminal state (see `reason`).
    Completed,
    /// Ended by a provider, tool or internal failure (see `error`).
    Failed,
    /// Ended because cancellation was requested.
    Cancelled,
    /// Started according to the event log but never finished, and no longer
    /// executing here: the process that owned it stopped.
    Interrupted,
}

impl RunStatus {
    #[must_use]
    pub fn is_terminal(self) -> bool {
        self != Self::Running
    }

    fn from_reason(reason: FinishReason) -> Self {
        match reason {
            FinishReason::Completed | FinishReason::MaxSteps | FinishReason::MaxTokens => {
                Self::Completed
            }
            FinishReason::Cancelled => Self::Cancelled,
            FinishReason::ProviderError | FinishReason::ToolError => Self::Failed,
        }
    }
}

/// The `Run` resource returned by the REST and JSON-RPC APIs.
#[derive(Clone, Debug, Serialize)]
pub struct RunView {
    pub run_id: RunId,
    pub session_id: SessionId,
    pub status: RunStatus,
    /// Cancellation was requested but the run has not reached a terminal state.
    pub cancel_requested: bool,
    pub started_at: DateTime<Utc>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<DateTime<Utc>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<FinishReason>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usage: Option<Usage>,
    /// Number of model completions the run performed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub steps: Option<usize>,
    /// Final assistant text.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub response: Option<String>,
    /// Problem details describing why the run failed or was cancelled.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<Value>,
}

impl RunView {
    fn running(session_id: SessionId, run_id: RunId, started_at: DateTime<Utc>) -> Self {
        Self {
            run_id,
            session_id,
            status: RunStatus::Running,
            cancel_requested: false,
            started_at,
            finished_at: None,
            reason: None,
            usage: None,
            steps: None,
            response: None,
            error: None,
        }
    }

    fn finish(&mut self, outcome: &Result<RunReport, ApiError>) {
        self.finished_at = Some(Utc::now());
        self.cancel_requested = false;
        match outcome {
            Ok(report) => {
                self.status = RunStatus::from_reason(report.reason);
                self.reason = Some(report.reason);
                self.usage = Some(report.usage);
                self.steps = Some(report.steps);
                self.response = Some(report.response.clone());
            }
            Err(error) if error.code() == "run_cancelled" => {
                self.status = RunStatus::Cancelled;
                self.reason = Some(FinishReason::Cancelled);
                self.error = Some(error.problem_json());
            }
            Err(error) => {
                self.status = RunStatus::Failed;
                if error.code() == "provider_error" {
                    self.reason = Some(FinishReason::ProviderError);
                }
                self.error = Some(error.problem_json());
            }
        }
    }
}

/// Ownership of one admitted run: dropping it without calling
/// [`RunManager::finished`] would leak the session's busy flag, so the run
/// task always ends by handing it back.
pub(crate) struct Admission {
    pub(crate) cancel: CancellationToken,
    pub(crate) _permit: OwnedSemaphorePermit,
}

pub(crate) enum CancelOutcome {
    /// Cancellation was signalled (or had been already); the run is still active.
    Requested(RunView),
    /// The run exists but has already reached a terminal state.
    AlreadyFinished(RunView),
    /// No such run is known in memory for that session.
    Unknown,
}

struct Active {
    cancel: CancellationToken,
    run_id: Option<RunId>,
}

#[derive(Default)]
struct State {
    active: HashMap<SessionId, Active>,
    records: HashMap<RunId, RunView>,
    finished: VecDeque<RunId>,
    draining: bool,
}

pub(crate) struct RunManager {
    state: Mutex<State>,
    permits: Arc<Semaphore>,
    idle: Notify,
    max_retained: usize,
    retry_after: Duration,
}

impl RunManager {
    pub(crate) fn new(max_concurrent: usize, max_retained: usize, retry_after: Duration) -> Self {
        Self {
            state: Mutex::new(State::default()),
            permits: Arc::new(Semaphore::new(max_concurrent)),
            idle: Notify::new(),
            max_retained,
            retry_after,
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Reserve the session and a concurrency slot, or explain why not.
    pub(crate) fn admit(&self, session_id: SessionId) -> Result<Admission, ApiError> {
        let mut state = self.state();
        if state.draining {
            return Err(ApiError::shutting_down());
        }
        if state.active.contains_key(&session_id) {
            return Err(ApiError::conflict(
                "session_busy",
                "another run is already active for this session",
            ));
        }
        let permit = self.permits.clone().try_acquire_owned().map_err(|_| {
            ApiError::new(
                axum::http::StatusCode::TOO_MANY_REQUESTS,
                "run_limit_exceeded",
                "the concurrent run limit has been reached; retry later",
            )
            .with_retry_after(self.retry_after)
        })?;
        let cancel = CancellationToken::new();
        state.active.insert(session_id, Active { cancel: cancel.clone(), run_id: None });
        Ok(Admission { cancel, _permit: permit })
    }

    /// Record that the admitted run for `session_id` was assigned `run_id`.
    pub(crate) fn started(
        &self,
        session_id: SessionId,
        run_id: RunId,
        started_at: DateTime<Utc>,
    ) -> RunView {
        let mut state = self.state();
        let mut view = RunView::running(session_id, run_id, started_at);
        if let Some(active) = state.active.get_mut(&session_id) {
            active.run_id = Some(run_id);
            view.cancel_requested = active.cancel.is_cancelled();
        }
        state.records.insert(run_id, view.clone());
        view
    }

    /// Release the session and store the terminal report. `run_id` is `None`
    /// when the run failed before the runtime assigned one.
    pub(crate) fn finished(
        &self,
        session_id: SessionId,
        run_id: Option<RunId>,
        outcome: &Result<RunReport, ApiError>,
    ) {
        let mut state = self.state();
        state.active.remove(&session_id);
        if let Some(run_id) = run_id {
            let started_at = Utc::now();
            let view = state
                .records
                .entry(run_id)
                .or_insert_with(|| RunView::running(session_id, run_id, started_at));
            view.finish(outcome);
            state.finished.push_back(run_id);
            while state.finished.len() > self.max_retained {
                if let Some(evicted) = state.finished.pop_front() {
                    state.records.remove(&evicted);
                }
            }
        }
        let idle = state.active.is_empty();
        drop(state);
        if idle {
            self.idle.notify_waiters();
        }
    }

    pub(crate) fn get(&self, session_id: SessionId, run_id: RunId) -> Option<RunView> {
        let state = self.state();
        let mut view =
            state.records.get(&run_id).filter(|v| v.session_id == session_id).cloned()?;
        if view.status == RunStatus::Running {
            view.cancel_requested =
                state.active.get(&session_id).is_some_and(|active| active.cancel.is_cancelled());
        }
        Some(view)
    }

    /// The run currently executing for `session_id`, if this server owns one.
    /// The inner option is `None` until the runtime has assigned the run id.
    pub(crate) fn active_run(&self, session_id: SessionId) -> Option<Option<RunId>> {
        self.state().active.get(&session_id).map(|active| active.run_id)
    }

    pub(crate) fn cancel(&self, session_id: SessionId, run_id: RunId) -> CancelOutcome {
        let state = self.state();
        let Some(view) = state.records.get(&run_id).filter(|v| v.session_id == session_id) else {
            return CancelOutcome::Unknown;
        };
        match state.active.get(&session_id) {
            Some(active) if active.run_id == Some(run_id) => {
                active.cancel.cancel();
                let mut view = view.clone();
                view.cancel_requested = true;
                CancelOutcome::Requested(view)
            }
            _ => CancelOutcome::AlreadyFinished(view.clone()),
        }
    }

    /// Refuse new runs and cancel every active one. Returns how many were signalled.
    pub(crate) fn drain(&self) -> usize {
        let mut state = self.state();
        state.draining = true;
        for active in state.active.values() {
            active.cancel.cancel();
        }
        state.active.len()
    }

    pub(crate) fn active_count(&self) -> usize {
        self.state().active.len()
    }

    /// Wait until no run is active. Returns `false` if `limit` elapsed first.
    pub(crate) async fn wait_idle(&self, limit: Duration) -> bool {
        let wait = async {
            loop {
                let notified = self.idle.notified();
                tokio::pin!(notified);
                // Register before checking so a concurrent `finished` cannot slip
                // between the check and the await.
                notified.as_mut().enable();
                if self.active_count() == 0 {
                    return;
                }
                notified.await;
            }
        };
        tokio::time::timeout(limit, wait).await.is_ok()
    }
}

/// Reconstruct a run from a session's durable event log.
///
/// `owned_here` says whether this process is currently executing the run; a
/// started-but-unfinished run that nobody owns is reported as interrupted.
pub(crate) fn run_from_events(
    session_id: SessionId,
    run_id: RunId,
    events: &[Event],
    owned_here: bool,
) -> Option<RunView> {
    let mut view: Option<RunView> = None;
    let mut steps = 0_usize;
    let mut response = None;
    let mut failure = None;
    for event in events.iter().filter(|event| event.run_id == Some(run_id)) {
        match &event.kind {
            EventKind::RunStarted { .. } => {
                view = Some(RunView::running(session_id, run_id, event.timestamp));
            }
            EventKind::Message(message) if message.role == Role::Assistant => {
                steps += 1;
                response = Some(message.text());
            }
            EventKind::Error { .. } => {
                // The raw message may quote upstream responses; keep it server-side.
                failure = Some(
                    ApiError::new(
                        axum::http::StatusCode::BAD_GATEWAY,
                        "run_failed",
                        "the run ended with an error; see the session event log",
                    )
                    .problem_json(),
                );
            }
            EventKind::RunFinished { reason, usage } => {
                if let Some(view) = view.as_mut() {
                    view.status = RunStatus::from_reason(*reason);
                    view.reason = Some(*reason);
                    view.usage = Some(*usage);
                    view.finished_at = Some(event.timestamp);
                }
            }
            _ => {}
        }
    }
    let mut view = view?;
    if view.status == RunStatus::Running && !owned_here {
        view.status = RunStatus::Interrupted;
    }
    if view.status.is_terminal() {
        view.steps = Some(steps);
        view.response = response;
        if view.status == RunStatus::Failed {
            view.error = failure;
        }
    }
    Some(view)
}

#[cfg(test)]
mod tests {
    use harness_core::Message;

    use super::*;

    fn manager(limit: usize, retained: usize) -> RunManager {
        RunManager::new(limit, retained, Duration::from_secs(3))
    }

    fn report(run_id: RunId, reason: FinishReason) -> RunReport {
        RunReport {
            run_id,
            reason,
            usage: Usage::default(),
            steps: 1,
            response: "done".into(),
            checkpoint_id: None,
        }
    }

    #[test]
    fn a_session_admits_one_run_at_a_time() {
        let manager = manager(4, 8);
        let session = SessionId::new();
        let admission = manager.admit(session).unwrap();
        assert_eq!(manager.admit(session).err().unwrap().code(), "session_busy");
        assert_eq!(manager.active_run(session), Some(None));

        let run = RunId::new();
        manager.started(session, run, Utc::now());
        assert_eq!(manager.active_run(session), Some(Some(run)));
        manager.finished(session, Some(run), &Ok(report(run, FinishReason::Completed)));
        drop(admission);
        assert_eq!(manager.active_run(session), None);
        assert!(manager.admit(session).is_ok());
        assert_eq!(manager.get(session, run).unwrap().status, RunStatus::Completed);
    }

    #[test]
    fn the_concurrency_limit_yields_429_with_retry_after() {
        let manager = manager(1, 8);
        let first = manager.admit(SessionId::new()).unwrap();
        let error = manager.admit(SessionId::new()).err().unwrap();
        assert_eq!(error.status(), axum::http::StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(error.code(), "run_limit_exceeded");
        assert_eq!(error.headers()[axum::http::header::RETRY_AFTER], "3");
        drop(first);
    }

    #[test]
    fn cancel_distinguishes_active_finished_and_unknown_runs() {
        let manager = manager(2, 8);
        let session = SessionId::new();
        let admission = manager.admit(session).unwrap();
        let run = RunId::new();
        manager.started(session, run, Utc::now());

        assert!(matches!(manager.cancel(session, RunId::new()), CancelOutcome::Unknown));
        assert!(matches!(manager.cancel(SessionId::new(), run), CancelOutcome::Unknown));
        let CancelOutcome::Requested(view) = manager.cancel(session, run) else {
            panic!("active run should accept cancellation");
        };
        assert!(view.cancel_requested);
        assert!(admission.cancel.is_cancelled());
        assert!(manager.get(session, run).unwrap().cancel_requested);

        let cancelled = ApiError::conflict("run_cancelled", "cancelled");
        manager.finished(session, Some(run), &Err(cancelled));
        let CancelOutcome::AlreadyFinished(view) = manager.cancel(session, run) else {
            panic!("finished run cannot be cancelled again");
        };
        assert_eq!(view.status, RunStatus::Cancelled);
        assert!(!view.cancel_requested);
        assert_eq!(view.error.unwrap()["code"], "run_cancelled");
    }

    #[test]
    fn finished_reports_are_bounded() {
        let manager = manager(1, 2);
        let session = SessionId::new();
        let runs: Vec<RunId> = (0..3).map(|_| RunId::new()).collect();
        for run in &runs {
            let _admission = manager.admit(session).unwrap();
            manager.started(session, *run, Utc::now());
            manager.finished(session, Some(*run), &Ok(report(*run, FinishReason::Completed)));
        }
        assert!(manager.get(session, runs[0]).is_none());
        assert!(manager.get(session, runs[1]).is_some());
        assert!(manager.get(session, runs[2]).is_some());
    }

    #[test]
    fn failures_before_a_run_id_release_the_session_without_a_record() {
        let manager = manager(1, 2);
        let session = SessionId::new();
        let admission = manager.admit(session).unwrap();
        manager.finished(session, None, &Err(ApiError::bad_request("invalid_workspace", "x")));
        drop(admission);
        assert!(manager.admit(session).is_ok());
    }

    #[tokio::test]
    async fn draining_cancels_active_runs_refuses_new_ones_and_waits() {
        let manager = Arc::new(manager(2, 8));
        let session = SessionId::new();
        let admission = manager.admit(session).unwrap();
        assert!(manager.wait_idle(Duration::from_millis(10)).await.eq(&false));

        assert_eq!(manager.drain(), 1);
        assert!(admission.cancel.is_cancelled());
        assert_eq!(manager.admit(SessionId::new()).err().unwrap().code(), "server_shutting_down");

        let waiter = {
            let manager = manager.clone();
            tokio::spawn(async move { manager.wait_idle(Duration::from_secs(5)).await })
        };
        tokio::task::yield_now().await;
        manager.finished(session, None, &Err(ApiError::conflict("run_cancelled", "x")));
        assert!(waiter.await.unwrap());
    }

    #[test]
    fn runs_are_reconstructed_from_durable_events() {
        let session = SessionId::new();
        let (done, open, failed) = (RunId::new(), RunId::new(), RunId::new());
        let event = |sequence, run, kind| Event::new(session, sequence, kind).in_run(run);
        let finished = |reason| EventKind::RunFinished { reason, usage: Usage::default() };
        let events = vec![
            event(1, done, EventKind::RunStarted { model: "m".into() }),
            event(2, done, EventKind::Message(Message::user("hi"))),
            event(3, done, EventKind::Message(Message::assistant("hello"))),
            event(4, done, finished(FinishReason::Completed)),
            event(5, failed, EventKind::RunStarted { model: "m".into() }),
            event(6, failed, EventKind::Error { message: "secret".into(), recoverable: false }),
            event(7, failed, finished(FinishReason::ProviderError)),
            event(8, open, EventKind::RunStarted { model: "m".into() }),
        ];

        let view = run_from_events(session, done, &events, false).unwrap();
        assert_eq!(view.status, RunStatus::Completed);
        assert_eq!(view.steps, Some(1));
        assert_eq!(view.response.as_deref(), Some("hello"));
        assert!(view.finished_at.is_some());

        let view = run_from_events(session, failed, &events, false).unwrap();
        assert_eq!(view.status, RunStatus::Failed);
        let error = view.error.unwrap();
        assert_eq!(error["code"], "run_failed");
        assert!(!error.to_string().contains("secret"));

        assert_eq!(
            run_from_events(session, open, &events, false).unwrap().status,
            RunStatus::Interrupted
        );
        assert_eq!(
            run_from_events(session, open, &events, true).unwrap().status,
            RunStatus::Running
        );
        assert!(run_from_events(session, RunId::new(), &events, false).is_none());
    }
}
