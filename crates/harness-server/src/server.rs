use std::{path::PathBuf, sync::Arc};

use chrono::{DateTime, Utc};
use harness_core::{Event, EventKind, RunId, Session, SessionId};
use harness_runtime::{Agent, RunOptions, RunReport, SessionStore};
use tokio::sync::{broadcast::error::RecvError, oneshot};
use tokio_util::sync::CancellationToken;

use crate::{
    ApiError, ApprovalGateway, InMemoryApprovalGateway, RunController, ServerConfig,
    ServerConfigError, SessionDeleter, SteeringController, StoreDeleter,
    runs::{CancelOutcome, RunManager, RunView, run_from_events},
};

/// A clonable handle to the API state shared by every route and connection.
#[derive(Clone)]
pub struct Server {
    inner: Arc<Inner>,
}

struct Inner {
    agent: Agent,
    store: Arc<dyn SessionStore>,
    config: ServerConfig,
    runs: RunManager,
    approvals: Arc<dyn ApprovalGateway>,
    controller: Arc<dyn RunController>,
    /// The built-in controller, when no custom one was supplied: runs attach
    /// their steering queue to it.
    steering: Option<Arc<SteeringController>>,
    deleter: Arc<dyn SessionDeleter>,
    /// Cancelled during shutdown so long-lived streams end and connections drain.
    streams: CancellationToken,
}

/// Configures the seams and limits of a [`Server`].
pub struct ServerBuilder {
    agent: Agent,
    config: ServerConfig,
    approvals: Option<Arc<dyn ApprovalGateway>>,
    controller: Option<Arc<dyn RunController>>,
    deleter: Option<Arc<dyn SessionDeleter>>,
}

impl ServerBuilder {
    #[must_use]
    pub fn config(mut self, config: ServerConfig) -> Self {
        self.config = config;
        self
    }

    /// Route approval decisions to `gateway` instead of the in-memory default.
    #[must_use]
    pub fn approval_gateway(mut self, gateway: Arc<dyn ApprovalGateway>) -> Self {
        self.approvals = Some(gateway);
        self
    }

    /// Deliver steering messages to `controller` instead of the in-memory default.
    #[must_use]
    pub fn run_controller(mut self, controller: Arc<dyn RunController>) -> Self {
        self.controller = Some(controller);
        self
    }

    /// Delete sessions through `deleter` instead of removing them from the store.
    #[must_use]
    pub fn session_deleter(mut self, deleter: Arc<dyn SessionDeleter>) -> Self {
        self.deleter = Some(deleter);
        self
    }

    pub fn build(self) -> Result<Server, ServerConfigError> {
        let config = self.config.validated()?;
        Ok(Server::assemble(self.agent, config, self.approvals, self.controller, self.deleter))
    }
}

impl Server {
    /// A server with [`ServerConfig::default`] and in-memory seams.
    #[must_use]
    pub fn new(agent: Agent) -> Self {
        // The default configuration is valid by construction (see config tests).
        Self::assemble(agent, ServerConfig::default(), None, None, None)
    }

    pub fn with_config(agent: Agent, config: ServerConfig) -> Result<Self, ServerConfigError> {
        Self::builder(agent).config(config).build()
    }

    #[must_use]
    pub fn builder(agent: Agent) -> ServerBuilder {
        ServerBuilder {
            agent,
            config: ServerConfig::default(),
            approvals: None,
            controller: None,
            deleter: None,
        }
    }

    fn assemble(
        agent: Agent,
        config: ServerConfig,
        approvals: Option<Arc<dyn ApprovalGateway>>,
        controller: Option<Arc<dyn RunController>>,
        deleter: Option<Arc<dyn SessionDeleter>>,
    ) -> Self {
        let store = agent.store().clone();
        let runs = RunManager::new(
            config.max_concurrent_runs,
            config.max_retained_runs,
            config.run_retry_after,
        );
        let steering = controller.is_none().then(|| Arc::new(SteeringController::new()));
        let controller = match (controller, &steering) {
            (Some(controller), _) => controller,
            (None, Some(steering)) => steering.clone() as Arc<dyn RunController>,
            (None, None) => unreachable!("a steering controller exists whenever none was given"),
        };
        let deleter = deleter.unwrap_or_else(|| Arc::new(StoreDeleter::new(store.clone())));
        Self {
            inner: Arc::new(Inner {
                agent,
                store,
                config,
                runs,
                approvals: approvals.unwrap_or_else(|| Arc::new(InMemoryApprovalGateway::new())),
                controller,
                steering,
                deleter,
                streams: CancellationToken::new(),
            }),
        }
    }

    #[must_use]
    pub fn config(&self) -> &ServerConfig {
        &self.inner.config
    }

    pub(crate) fn agent(&self) -> &Agent {
        &self.inner.agent
    }

    pub(crate) fn store(&self) -> &Arc<dyn SessionStore> {
        &self.inner.store
    }

    pub(crate) fn runs(&self) -> &RunManager {
        &self.inner.runs
    }

    pub(crate) fn approvals(&self) -> &Arc<dyn ApprovalGateway> {
        &self.inner.approvals
    }

    pub(crate) fn controller(&self) -> &Arc<dyn RunController> {
        &self.inner.controller
    }

    pub(crate) fn deleter(&self) -> &Arc<dyn SessionDeleter> {
        &self.inner.deleter
    }

    /// Token cancelled when the server begins closing long-lived streams.
    pub(crate) fn streams_closed(&self) -> &CancellationToken {
        &self.inner.streams
    }

    pub(crate) fn is_deleted(&self, id: SessionId) -> bool {
        self.inner.deleter.is_deleted(id)
    }

    /// Fail with `session_not_found` when `id` is deleted or unknown to the store.
    pub(crate) async fn load_session(&self, id: SessionId) -> Result<Session, ApiError> {
        if self.is_deleted(id) {
            return Err(ApiError::session_not_found(id));
        }
        Ok(self.inner.store.load(id).await?)
    }

    /// The session's durable event log, hidden once the session is deleted.
    pub(crate) async fn session_events(&self, id: SessionId) -> Result<Vec<Event>, ApiError> {
        if self.is_deleted(id) {
            return Err(ApiError::session_not_found(id));
        }
        Ok(self.inner.store.events(id).await?)
    }

    pub(crate) async fn create_session(&self, workspace: PathBuf) -> Result<Session, ApiError> {
        Ok(self.inner.agent.create_session(workspace).await?)
    }

    /// Admit and spawn a run. The returned handle resolves once the runtime has
    /// assigned a run id, and again when the run reaches a terminal state; the
    /// run itself is detached and keeps going if the handle is dropped.
    pub(crate) async fn start_run(
        &self,
        session_id: SessionId,
        prompt: String,
    ) -> Result<RunHandle, ApiError> {
        if prompt.trim().is_empty() {
            return Err(ApiError::unprocessable(
                "invalid_prompt",
                "prompt must contain non-whitespace characters",
            ));
        }
        let mut session = self.load_session(session_id).await?;
        let admission = self.inner.runs.admit(session_id)?;
        let cancel = admission.cancel.clone();
        let (started_tx, started) = oneshot::channel();
        let (done_tx, done) = oneshot::channel();
        // Subscribe before the run starts so its `RunStarted` event cannot be missed.
        let mut receiver = self.inner.agent.subscribe();
        let first_sequence = session.next_sequence;
        let server = self.clone();

        tokio::spawn(async move {
            // Session and concurrency ownership last until the runtime has reached
            // its durable terminal state, regardless of what the caller does.
            let admission = admission;
            let mut started_tx = Some(started_tx);
            let mut assigned: Option<RunId> = None;
            let result = {
                let options = RunOptions {
                    cancellation: admission.cancel.clone(),
                    steering: server
                        .inner
                        .steering
                        .as_ref()
                        .map(|steering| steering.attach(session_id))
                        .unwrap_or_default(),
                    ..RunOptions::default()
                };
                let run = server.inner.agent.run_with(&mut session, prompt, options);
                tokio::pin!(run);
                let mut listening = true;
                loop {
                    tokio::select! {
                        biased;
                        result = &mut run => break result,
                        received = receiver.recv(), if listening => {
                            let start = match received {
                                Ok(event) => run_start(&event, session_id, first_sequence),
                                Err(RecvError::Lagged(_)) => {
                                    server.find_run_start(session_id, first_sequence).await
                                }
                                Err(RecvError::Closed) => {
                                    listening = false;
                                    None
                                }
                            };
                            if let Some((run_id, started_at)) = start {
                                listening = false;
                                assigned = Some(run_id);
                                server.announce_start(session_id, run_id, started_at, &mut started_tx);
                            }
                        }
                    }
                }
            };

            if assigned.is_none() {
                // The run ended before its start event was observed here.
                let start = match &result {
                    Ok(report) => Some((report.run_id, Utc::now())),
                    Err(_) => {
                        let mut buffered = None;
                        while let Ok(event) = receiver.try_recv() {
                            buffered = buffered.or(run_start(&event, session_id, first_sequence));
                        }
                        match buffered {
                            Some(start) => Some(start),
                            None => server.find_run_start(session_id, first_sequence).await,
                        }
                    }
                };
                if let Some((run_id, started_at)) = start {
                    assigned = Some(run_id);
                    server.announce_start(session_id, run_id, started_at, &mut started_tx);
                }
            }

            let outcome = result.map_err(ApiError::from);
            server.inner.runs.finished(session_id, assigned, &outcome);
            if let Some(run_id) = assigned {
                server.inner.controller.run_finished(session_id, run_id);
            }
            if let Some(steering) = &server.inner.steering {
                steering.detach(session_id);
            }
            if let Some(started_tx) = started_tx.take() {
                // No run id was ever assigned: the run was rejected before it began.
                let error = outcome.as_ref().err().cloned().unwrap_or_else(|| {
                    ApiError::internal("run finished without reporting a run id")
                });
                let _ = started_tx.send(Err(error));
            }
            let _ = done_tx.send(outcome);
            drop(admission);
        });

        Ok(RunHandle { started, done, cancel })
    }

    fn announce_start(
        &self,
        session_id: SessionId,
        run_id: RunId,
        started_at: DateTime<Utc>,
        started_tx: &mut Option<oneshot::Sender<Result<RunView, ApiError>>>,
    ) {
        let view = self.inner.runs.started(session_id, run_id, started_at);
        if let Some(started_tx) = started_tx.take() {
            let _ = started_tx.send(Ok(view));
        }
    }

    async fn find_run_start(
        &self,
        session_id: SessionId,
        first_sequence: u64,
    ) -> Option<(RunId, DateTime<Utc>)> {
        match self.inner.store.events(session_id).await {
            Ok(events) => {
                events.iter().find_map(|event| run_start(event, session_id, first_sequence))
            }
            Err(error) => {
                tracing::warn!(%session_id, %error, "could not read events to identify a run");
                None
            }
        }
    }

    /// Current state of a run, from memory or reconstructed from durable events.
    pub(crate) async fn run_status(
        &self,
        session_id: SessionId,
        run_id: RunId,
    ) -> Result<RunView, ApiError> {
        if let Some(view) = self.inner.runs.get(session_id, run_id) {
            if self.is_deleted(session_id) {
                return Err(ApiError::session_not_found(session_id));
            }
            return Ok(view);
        }
        let events = self.session_events(session_id).await?;
        let owned_here = self.inner.runs.active_run(session_id) == Some(Some(run_id));
        run_from_events(session_id, run_id, &events, owned_here)
            .ok_or_else(|| run_not_found(session_id, run_id))
    }

    /// Request cancellation of an active run. Idempotent while the run is active.
    pub(crate) async fn cancel_run(
        &self,
        session_id: SessionId,
        run_id: RunId,
    ) -> Result<RunView, ApiError> {
        match self.inner.runs.cancel(session_id, run_id) {
            CancelOutcome::Requested(view) => Ok(view),
            CancelOutcome::AlreadyFinished(view) => Err(run_not_active(&view)),
            CancelOutcome::Unknown => {
                // Not tracked in memory: either unknown, or a run from an earlier process.
                let view = self.run_status(session_id, run_id).await?;
                Err(run_not_active(&view))
            }
        }
    }

    /// Fail unless `run_id` is the run currently executing for `session_id`.
    pub(crate) async fn require_active_run(
        &self,
        session_id: SessionId,
        run_id: RunId,
    ) -> Result<(), ApiError> {
        if self.inner.runs.active_run(session_id) == Some(Some(run_id)) {
            return Ok(());
        }
        let view = self.run_status(session_id, run_id).await?;
        Err(run_not_active(&view))
    }
}

/// Completion channels for a run started with [`Server::start_run`].
pub(crate) struct RunHandle {
    /// Resolves with the running `Run` resource, or the error that prevented the start.
    pub(crate) started: oneshot::Receiver<Result<RunView, ApiError>>,
    /// Resolves with the terminal outcome.
    pub(crate) done: oneshot::Receiver<Result<RunReport, ApiError>>,
    pub(crate) cancel: CancellationToken,
}

fn run_start(
    event: &Event,
    session_id: SessionId,
    first_sequence: u64,
) -> Option<(RunId, DateTime<Utc>)> {
    let ours = event.session_id == session_id && event.sequence >= first_sequence;
    match (&event.kind, event.run_id) {
        (EventKind::RunStarted { .. }, Some(run_id)) if ours => Some((run_id, event.timestamp)),
        _ => None,
    }
}

fn run_not_found(session_id: SessionId, run_id: RunId) -> ApiError {
    ApiError::not_found(
        "run_not_found",
        format!("run {run_id} was not found in session {session_id}"),
    )
}

fn run_not_active(view: &RunView) -> ApiError {
    ApiError::conflict("run_not_active", format!("run {} is not active", view.run_id))
        .with_details(serde_json::json!({ "status": view.status }))
}
