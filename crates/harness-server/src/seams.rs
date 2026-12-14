//! Integration seams between the HTTP surface and the runtime.
//!
//! The server talks to these traits. The defaults connect them to the
//! runtime `Agent` in-process ([`SteeringController`], [`GatewayApprovals`]);
//! an integrator can replace any of them (durable approvals, physical
//! session deletion) without touching the routes.

use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::{Arc, Mutex},
};

use async_trait::async_trait;
use harness_core::{RunId, SessionId, ToolCallId};
use harness_runtime::{SessionStore, Steering, StoreError};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::sync::oneshot;

const DEFAULT_MAX_PENDING_APPROVALS: usize = 1024;
const DEFAULT_MAX_STEERING_MESSAGES: usize = 32;
const DEFAULT_MAX_STEERED_RUNS: usize = 1024;

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// A human decision about one pending tool call.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalVerdict {
    Approve,
    Deny,
}

/// The answer delivered to whoever is waiting on an approval.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ApprovalResponse {
    pub decision: ApprovalVerdict,
    /// Optional free-form explanation, typically shown to the model on denial.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Clone, Debug, Eq, Error, PartialEq)]
pub enum ApprovalGatewayError {
    /// No approval is waiting for this call: it never existed, was already
    /// answered, or its requester went away.
    #[error("no approval is pending for this tool call")]
    NotPending,
    /// The same call is already waiting for an answer.
    #[error("an approval is already pending for this tool call")]
    Duplicate,
    /// Too many approvals are waiting; the requester should fail closed.
    #[error("too many approvals are pending")]
    Capacity,
    /// The backing implementation could not record the answer.
    #[error("approval gateway unavailable: {0}")]
    Unavailable(String),
}

/// Routes a client's approval decision to the run waiting on it.
#[async_trait]
pub trait ApprovalGateway: Send + Sync + 'static {
    /// Deliver `response` for `call_id`. Must succeed at most once per request.
    async fn respond(
        &self,
        session_id: SessionId,
        call_id: &ToolCallId,
        response: ApprovalResponse,
    ) -> Result<(), ApprovalGatewayError>;

    /// Calls currently awaiting a decision in `session_id`, in no particular order.
    async fn pending(&self, session_id: SessionId) -> Vec<ToolCallId>;
}

/// Process-local approval rendezvous.
///
/// The runtime side calls [`request`](Self::request) when it emits
/// `ApprovalRequested` and awaits the returned receiver; the HTTP side
/// resolves it through [`ApprovalGateway::respond`]. Dropping the receiver
/// withdraws the request.
#[derive(Debug)]
pub struct InMemoryApprovalGateway {
    pending: Mutex<HashMap<(SessionId, ToolCallId), oneshot::Sender<ApprovalResponse>>>,
    capacity: usize,
}

impl Default for InMemoryApprovalGateway {
    fn default() -> Self {
        Self::with_capacity(DEFAULT_MAX_PENDING_APPROVALS)
    }
}

impl InMemoryApprovalGateway {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Bound the number of simultaneously pending approvals.
    #[must_use]
    pub fn with_capacity(capacity: usize) -> Self {
        Self { pending: Mutex::new(HashMap::new()), capacity }
    }

    /// Register a pending approval and obtain the channel its answer arrives on.
    pub fn request(
        &self,
        session_id: SessionId,
        call_id: ToolCallId,
    ) -> Result<oneshot::Receiver<ApprovalResponse>, ApprovalGatewayError> {
        let mut pending = lock(&self.pending);
        pending.retain(|_, sender| !sender.is_closed());
        let key = (session_id, call_id);
        if pending.contains_key(&key) {
            return Err(ApprovalGatewayError::Duplicate);
        }
        if pending.len() >= self.capacity {
            return Err(ApprovalGatewayError::Capacity);
        }
        let (sender, receiver) = oneshot::channel();
        pending.insert(key, sender);
        Ok(receiver)
    }
}

#[async_trait]
impl ApprovalGateway for InMemoryApprovalGateway {
    async fn respond(
        &self,
        session_id: SessionId,
        call_id: &ToolCallId,
        response: ApprovalResponse,
    ) -> Result<(), ApprovalGatewayError> {
        let sender = lock(&self.pending)
            .remove(&(session_id, call_id.clone()))
            .ok_or(ApprovalGatewayError::NotPending)?;
        sender.send(response).map_err(|_| ApprovalGatewayError::NotPending)
    }

    async fn pending(&self, session_id: SessionId) -> Vec<ToolCallId> {
        lock(&self.pending)
            .iter()
            .filter(|((session, _), sender)| *session == session_id && !sender.is_closed())
            .map(|((_, call_id), _)| call_id.clone())
            .collect()
    }
}

#[derive(Clone, Debug, Eq, Error, PartialEq)]
pub enum RunControlError {
    /// The run already has the maximum number of undelivered steering messages.
    #[error("the steering queue for this run is full")]
    QueueFull,
    /// The backing runtime cannot steer live runs.
    #[error("steering is not supported by this runtime")]
    Unsupported,
    #[error("run controller unavailable: {0}")]
    Unavailable(String),
}

/// Injects guidance into a run that is already executing.
///
/// The server only calls [`steer`](Self::steer) for runs it knows to be
/// active, and calls [`run_finished`](Self::run_finished) exactly once when
/// such a run ends so implementations can release per-run state.
#[async_trait]
pub trait RunController: Send + Sync + 'static {
    async fn steer(
        &self,
        session_id: SessionId,
        run_id: RunId,
        message: String,
    ) -> Result<(), RunControlError>;

    fn run_finished(&self, _session_id: SessionId, _run_id: RunId) {}
}

/// Bounded per-run steering mailbox drained by the runtime between steps.
#[derive(Debug)]
pub struct InMemoryRunController {
    queues: Mutex<HashMap<RunId, VecDeque<String>>>,
    max_messages_per_run: usize,
    max_runs: usize,
}

impl Default for InMemoryRunController {
    fn default() -> Self {
        Self::with_limits(DEFAULT_MAX_STEERING_MESSAGES, DEFAULT_MAX_STEERED_RUNS)
    }
}

impl InMemoryRunController {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn with_limits(max_messages_per_run: usize, max_runs: usize) -> Self {
        Self { queues: Mutex::new(HashMap::new()), max_messages_per_run, max_runs }
    }

    /// Take every undelivered steering message for `run_id`, oldest first.
    #[must_use]
    pub fn drain(&self, run_id: RunId) -> Vec<String> {
        lock(&self.queues).get_mut(&run_id).map(std::mem::take).unwrap_or_default().into()
    }
}

#[async_trait]
impl RunController for InMemoryRunController {
    async fn steer(
        &self,
        _session_id: SessionId,
        run_id: RunId,
        message: String,
    ) -> Result<(), RunControlError> {
        let mut queues = lock(&self.queues);
        if !queues.contains_key(&run_id) && queues.len() >= self.max_runs {
            return Err(RunControlError::QueueFull);
        }
        let queue = queues.entry(run_id).or_default();
        if queue.len() >= self.max_messages_per_run {
            return Err(RunControlError::QueueFull);
        }
        queue.push_back(message);
        Ok(())
    }

    fn run_finished(&self, _session_id: SessionId, run_id: RunId) {
        lock(&self.queues).remove(&run_id);
    }
}

/// The default [`RunController`]: delivers steering messages straight into
/// the [`Steering`] queue of the session's live run, where the agent picks
/// them up at its next step boundary.
#[derive(Debug)]
pub struct SteeringController {
    live: Mutex<HashMap<SessionId, Steering>>,
    max_messages_per_run: usize,
}

impl Default for SteeringController {
    fn default() -> Self {
        Self {
            live: Mutex::new(HashMap::new()),
            max_messages_per_run: DEFAULT_MAX_STEERING_MESSAGES,
        }
    }
}

impl SteeringController {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// The steering queue for the run that is about to start in `session_id`.
    #[must_use]
    pub fn attach(&self, session_id: SessionId) -> Steering {
        let steering = Steering::new();
        lock(&self.live).insert(session_id, steering.clone());
        steering
    }

    /// Forget the queue of a session whose run has ended.
    pub fn detach(&self, session_id: SessionId) {
        lock(&self.live).remove(&session_id);
    }
}

#[async_trait]
impl RunController for SteeringController {
    async fn steer(
        &self,
        session_id: SessionId,
        _run_id: RunId,
        message: String,
    ) -> Result<(), RunControlError> {
        let live = lock(&self.live);
        let Some(steering) = live.get(&session_id) else {
            return Err(RunControlError::Unavailable("the run is no longer active".into()));
        };
        if steering.len() >= self.max_messages_per_run {
            return Err(RunControlError::QueueFull);
        }
        steering.push(message);
        Ok(())
    }

    fn run_finished(&self, session_id: SessionId, _run_id: RunId) {
        self.detach(session_id);
    }
}

/// Lets a runtime [`Agent`](harness_runtime::Agent) ask API clients for tool
/// approvals: each request is parked in the gateway until a client answers
/// it through `POST /v1/sessions/{id}/approvals/{call_id}`.
///
/// Give the same gateway to [`ServerBuilder::approval_gateway`] and this
/// handler to [`Agent::with_approval_handler`].
///
/// [`ServerBuilder::approval_gateway`]: crate::ServerBuilder::approval_gateway
/// [`Agent::with_approval_handler`]: harness_runtime::Agent::with_approval_handler
#[derive(Clone, Debug)]
pub struct GatewayApprovals {
    gateway: Arc<InMemoryApprovalGateway>,
}

impl GatewayApprovals {
    #[must_use]
    pub fn new(gateway: Arc<InMemoryApprovalGateway>) -> Self {
        Self { gateway }
    }
}

#[async_trait]
impl harness_runtime::ApprovalHandler for GatewayApprovals {
    async fn request(
        &self,
        request: harness_runtime::ApprovalRequest,
    ) -> harness_runtime::ApprovalResponse {
        use harness_runtime::ApprovalResponse as Runtime;
        let Ok(answer) = self.gateway.request(request.session_id, request.call.id.clone()) else {
            // Too many pending approvals, or a duplicate: fail closed.
            return Runtime::Deny { feedback: None };
        };
        match answer.await {
            Ok(ApprovalResponse { decision: ApprovalVerdict::Approve, .. }) => Runtime::AllowOnce,
            Ok(ApprovalResponse { decision: ApprovalVerdict::Deny, reason }) => {
                Runtime::Deny { feedback: reason }
            }
            // The gateway was dropped: nobody can answer any more.
            Err(_) => Runtime::Deny { feedback: None },
        }
    }

    /// Clients list pending approvals per session and only know the sessions
    /// they started, so a sub-agent's request would never be answered.
    fn serves_subagents(&self) -> bool {
        false
    }
}

/// Removes sessions. The default, [`StoreDeleter`], deletes through the store;
/// supply another to archive, soft-delete, or audit deletions instead.
#[async_trait]
pub trait SessionDeleter: Send + Sync + 'static {
    /// Delete `id`. Deleting an already-deleted session is not an error.
    async fn delete(&self, id: SessionId) -> Result<(), StoreError>;

    /// Whether `id` must be hidden even though the store may still hold it.
    fn is_deleted(&self, _id: SessionId) -> bool {
        false
    }
}

/// Deletes sessions from the agent's [`SessionStore`], so they are gone from
/// disk and stay gone after a restart.
///
/// A store that cannot delete ([`StoreError::Unsupported`]) falls back to
/// hiding the session for the lifetime of the process, as [`TombstoneDeleter`]
/// does. A session that is already gone is not an error.
pub struct StoreDeleter {
    store: Arc<dyn SessionStore>,
    hidden: TombstoneDeleter,
}

impl StoreDeleter {
    #[must_use]
    pub fn new(store: Arc<dyn SessionStore>) -> Self {
        Self { store, hidden: TombstoneDeleter::new() }
    }
}

impl std::fmt::Debug for StoreDeleter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StoreDeleter").field("hidden", &self.hidden).finish_non_exhaustive()
    }
}

#[async_trait]
impl SessionDeleter for StoreDeleter {
    async fn delete(&self, id: SessionId) -> Result<(), StoreError> {
        match self.store.delete(id).await {
            Ok(()) | Err(StoreError::NotFound(_)) => Ok(()),
            Err(StoreError::Unsupported { .. }) => self.hidden.delete(id).await,
            Err(error) => Err(error),
        }
    }

    fn is_deleted(&self, id: SessionId) -> bool {
        self.hidden.is_deleted(id)
    }
}

/// Hides deleted sessions for the lifetime of the process.
///
/// Storage is left untouched (16 bytes of bookkeeping per deletion), so a
/// restart resurrects the sessions; supply a store-backed [`SessionDeleter`]
/// for durable deletion.
#[derive(Debug, Default)]
pub struct TombstoneDeleter {
    deleted: Mutex<HashSet<SessionId>>,
}

impl TombstoneDeleter {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

#[async_trait]
impl SessionDeleter for TombstoneDeleter {
    async fn delete(&self, id: SessionId) -> Result<(), StoreError> {
        lock(&self.deleted).insert(id);
        Ok(())
    }

    fn is_deleted(&self, id: SessionId) -> bool {
        lock(&self.deleted).contains(&id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn approve() -> ApprovalResponse {
        ApprovalResponse { decision: ApprovalVerdict::Approve, reason: None }
    }

    #[tokio::test]
    async fn approvals_resolve_exactly_once() {
        let gateway = InMemoryApprovalGateway::new();
        let session = SessionId::new();
        let call = ToolCallId::from("call_1");
        let receiver = gateway.request(session, call.clone()).unwrap();
        assert_eq!(gateway.pending(session).await, vec![call.clone()]);
        assert_eq!(
            gateway.request(session, call.clone()).unwrap_err(),
            ApprovalGatewayError::Duplicate
        );

        gateway.respond(session, &call, approve()).await.unwrap();
        assert_eq!(receiver.await.unwrap(), approve());
        assert_eq!(
            gateway.respond(session, &call, approve()).await.unwrap_err(),
            ApprovalGatewayError::NotPending
        );
        assert!(gateway.pending(session).await.is_empty());
    }

    #[tokio::test]
    async fn approvals_are_scoped_to_their_session_and_withdrawn_on_drop() {
        let gateway = InMemoryApprovalGateway::new();
        let session = SessionId::new();
        let call = ToolCallId::from("call_1");
        let receiver = gateway.request(session, call.clone()).unwrap();
        assert_eq!(
            gateway.respond(SessionId::new(), &call, approve()).await.unwrap_err(),
            ApprovalGatewayError::NotPending
        );
        drop(receiver);
        assert!(gateway.pending(session).await.is_empty());
        assert_eq!(
            gateway.respond(session, &call, approve()).await.unwrap_err(),
            ApprovalGatewayError::NotPending
        );
    }

    #[tokio::test]
    async fn pending_approvals_are_bounded_and_reclaim_abandoned_slots() {
        let gateway = InMemoryApprovalGateway::with_capacity(1);
        let session = SessionId::new();
        let first = gateway.request(session, "a".into()).unwrap();
        assert_eq!(
            gateway.request(session, "b".into()).unwrap_err(),
            ApprovalGatewayError::Capacity
        );
        drop(first);
        assert!(gateway.request(session, "b".into()).is_ok());
    }

    #[tokio::test]
    async fn steering_is_fifo_bounded_and_released_when_the_run_ends() {
        let controller = InMemoryRunController::with_limits(2, 1);
        let (session, run) = (SessionId::new(), RunId::new());
        controller.steer(session, run, "one".into()).await.unwrap();
        controller.steer(session, run, "two".into()).await.unwrap();
        assert_eq!(
            controller.steer(session, run, "three".into()).await.unwrap_err(),
            RunControlError::QueueFull
        );
        assert_eq!(
            controller.steer(session, RunId::new(), "x".into()).await.unwrap_err(),
            RunControlError::QueueFull
        );
        assert_eq!(controller.drain(run), ["one", "two"]);
        assert!(controller.drain(run).is_empty());

        controller.steer(session, run, "late".into()).await.unwrap();
        controller.run_finished(session, run);
        assert!(controller.drain(run).is_empty());
    }

    #[tokio::test]
    async fn tombstones_hide_sessions_idempotently() {
        let deleter = TombstoneDeleter::new();
        let id = SessionId::new();
        assert!(!deleter.is_deleted(id));
        deleter.delete(id).await.unwrap();
        deleter.delete(id).await.unwrap();
        assert!(deleter.is_deleted(id));
    }
}
