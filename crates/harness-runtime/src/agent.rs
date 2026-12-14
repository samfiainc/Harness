use std::{
    collections::HashMap,
    panic::AssertUnwindSafe,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};

use chrono::Utc;
use futures::{FutureExt, StreamExt};
use harness_context::{ContextError, is_context_overflow};
use harness_core::{
    Event, EventKind, FinishReason, Message, MessageId, Role, RunId, RuntimeConfig, Session,
    SessionId, SessionStatus, ToolCall, ToolResult, Usage,
};
use harness_provider::{
    CompletionRequest, ModelProvider, ProviderStateSink, ReasoningConfig, StopReason, StreamEvent,
    invalid_tool_arguments,
};
use harness_tools::{Checkpoint, ToolContext, ToolRegistry, Workspace};
use serde_json::json;
use tokio::sync::{Notify, broadcast};
use tokio_util::sync::CancellationToken;
use tracing::{debug, instrument, warn};

use crate::{
    ApprovalHandler, ApprovalRequest, ApprovalResponse, ContextSettings, PermissionMode,
    PermissionOutcome, Permissions, PromptContext, PromptGate, RunHooks, RuntimeError,
    SessionStore, Steering, SubagentType, build_system_prompt, call_subject,
    context::{Maintenance, ModelView},
    hooks::{ChainedHooks, GateDecision},
};

const EVENT_CHANNEL_CAPACITY: usize = 1024;

#[derive(Clone, Debug)]
pub struct RunReport {
    pub run_id: RunId,
    pub reason: FinishReason,
    pub usage: Usage,
    pub steps: usize,
    pub response: String,
    pub checkpoint_id: Option<RunId>,
}

/// Per-run controls.
#[derive(Clone, Debug, Default)]
pub struct RunOptions {
    /// Cancels the run; the session is left in a durable, resumable state.
    pub cancellation: CancellationToken,
    /// Messages the user sends while the run is in progress.
    pub steering: Steering,
    /// Record file changes into this checkpoint instead of creating one for
    /// the run. Sub-agents use it so their edits undo with the parent's run.
    pub checkpoint: Option<Checkpoint>,
}

#[derive(Clone)]
pub struct Agent {
    provider: Arc<dyn ModelProvider>,
    store: Arc<dyn SessionStore>,
    tools: Arc<ToolRegistry>,
    config: RuntimeConfig,
    events: broadcast::Sender<Event>,
    checkpoint_root: Option<PathBuf>,
    permissions: Permissions,
    approvals: Option<Arc<dyn ApprovalHandler>>,
    hooks: Option<Arc<ChainedHooks>>,
    prompt_sections: Arc<Vec<(String, String)>>,
    /// Whether to read `AGENTS.md`-style files into the system prompt.
    repository_instructions: bool,
    /// Context-window management; `None` sends the transcript as it is.
    context: Option<ContextSettings>,
    /// Extended reasoning to request from the model, if any.
    reasoning: Option<ReasoningConfig>,
    /// Sub-agent runs in flight and the tokens they spent, keyed by the
    /// parent session that should account for them.
    delegations: Arc<Delegations>,
    /// The sub-agent types behind this agent's `task` tool, if it has one.
    subagents: Option<Arc<Vec<SubagentType>>>,
}

impl Agent {
    #[must_use]
    pub fn new(
        provider: Arc<dyn ModelProvider>,
        store: Arc<dyn SessionStore>,
        tools: ToolRegistry,
        config: RuntimeConfig,
    ) -> Self {
        let (events, _) = broadcast::channel(EVENT_CHANNEL_CAPACITY);
        Self {
            provider,
            store,
            tools: Arc::new(tools),
            config,
            events,
            checkpoint_root: None,
            permissions: Permissions::allow_all(),
            approvals: None,
            hooks: None,
            prompt_sections: Arc::new(Vec::new()),
            repository_instructions: true,
            context: None,
            reasoning: None,
            delegations: Arc::default(),
            subagents: None,
        }
    }

    #[must_use]
    pub fn with_checkpoint_root(mut self, root: impl Into<PathBuf>) -> Self {
        self.checkpoint_root = Some(root.into());
        self
    }

    /// Gate tool calls with `permissions`.
    ///
    /// A new agent allows everything, which suits embedding and tests;
    /// interactive frontends should pass [`Permissions::default`] together
    /// with [`Agent::with_approval_handler`].
    #[must_use]
    pub fn with_permissions(mut self, permissions: Permissions) -> Self {
        self.permissions = permissions;
        self.refresh_subagents()
    }

    /// Ask `handler` whenever permissions require approval. Without a handler
    /// such calls are refused.
    #[must_use]
    pub fn with_approval_handler(mut self, handler: Arc<dyn ApprovalHandler>) -> Self {
        self.approvals = Some(handler);
        self.refresh_subagents()
    }

    /// Run `hooks` at the lifecycle points of every run. Calling this more
    /// than once adds hook sets, consulted in the order they were added: each
    /// sees a tool call as the earlier ones rewrote it, any of them can block
    /// it or force a prompt, and the first stop feedback wins.
    #[must_use]
    pub fn with_hooks(mut self, hooks: Arc<dyn RunHooks>) -> Self {
        let mut all = self.hooks.take().map(|existing| existing.0.clone()).unwrap_or_default();
        all.push(hooks);
        self.hooks = Some(Arc::new(ChainedHooks(all)));
        self.refresh_subagents()
    }

    /// The live permission state, shared with every clone of this agent.
    #[must_use]
    pub fn permissions(&self) -> &Permissions {
        &self.permissions
    }

    /// Append a named section (skills, memory, project facts) to the system
    /// prompt of every run.
    #[must_use]
    pub fn with_prompt_section(
        mut self,
        title: impl Into<String>,
        body: impl Into<String>,
    ) -> Self {
        Arc::make_mut(&mut self.prompt_sections).push((title.into(), body.into()));
        self
    }

    /// Ask the model to reason before answering. The reasoning state a
    /// provider returns is stored with each assistant turn and replayed on
    /// the next step, as providers require across tool calls.
    #[must_use]
    pub fn with_reasoning(mut self, reasoning: ReasoningConfig) -> Self {
        self.reasoning = Some(reasoning);
        self
    }

    /// Keep long sessions inside the model's context window by pruning old
    /// tool output and summarising the oldest part of the conversation.
    #[must_use]
    pub fn with_context(mut self, settings: ContextSettings) -> Self {
        self.context = Some(settings);
        self.refresh_subagents()
    }

    /// Turn the built-in discovery of repository instruction files on or off.
    /// Turn it off when a prompt section already supplies them, so they are
    /// not sent twice.
    #[must_use]
    pub fn with_repository_instructions(mut self, enabled: bool) -> Self {
        self.repository_instructions = enabled;
        self.refresh_subagents()
    }

    #[must_use]
    pub fn config(&self) -> &RuntimeConfig {
        &self.config
    }

    /// The exact system prompt a run in `workspace` would send.
    #[must_use]
    pub fn system_prompt(&self, workspace: &Workspace) -> String {
        let mut context =
            PromptContext::gather(workspace, &self.config.model, self.permissions.mode());
        if !self.repository_instructions {
            context.instructions.clear();
        }
        for (title, body) in self.prompt_sections.iter() {
            context = context.with_section(title.clone(), body.clone());
        }
        build_system_prompt(&self.config.system_prompt, &context)
    }

    #[must_use]
    pub fn subscribe(&self) -> broadcast::Receiver<Event> {
        self.events.subscribe()
    }

    #[must_use]
    pub fn store(&self) -> &Arc<dyn SessionStore> {
        &self.store
    }

    /// An agent sharing this one's provider, store, permissions, and approval
    /// handler, but with its own tools, configuration, and event stream.
    #[must_use]
    pub(crate) fn derive(&self, tools: ToolRegistry, config: RuntimeConfig) -> Self {
        let (events, _) = broadcast::channel(EVENT_CHANNEL_CAPACITY);
        Self {
            tools: Arc::new(tools),
            config,
            events,
            // Derived agents record into the checkpoint handed to their run.
            checkpoint_root: None,
            approvals: self.approvals.clone().filter(|handler| handler.serves_subagents()),
            prompt_sections: Arc::new(Vec::new()),
            // Derived agents cannot delegate further.
            subagents: None,
            ..self.clone()
        }
    }

    pub(crate) fn tools(&self) -> &Arc<ToolRegistry> {
        &self.tools
    }

    pub(crate) fn replace_tools(&mut self, tools: ToolRegistry) {
        self.tools = Arc::new(tools);
    }

    pub(crate) fn subagent_types(&self) -> Option<&Arc<Vec<SubagentType>>> {
        self.subagents.as_ref()
    }

    pub(crate) fn set_subagent_types(&mut self, types: Option<Arc<Vec<SubagentType>>>) {
        self.subagents = types;
    }

    /// Rebuild the `task` tool after a setting sub-agents inherit changed, so
    /// they never run with what the agent had when delegation was enabled.
    fn refresh_subagents(self) -> Self {
        if self.subagents.is_some() { self.install_task_tool() } else { self }
    }

    /// Announce a sub-agent run made on behalf of `parent`. The returned
    /// guard reports what the run spent when it is dropped, however the run
    /// ends.
    pub(crate) fn begin_delegation(&self, parent: SessionId) -> Delegation {
        self.delegations.lock().entry(parent).or_default().running += 1;
        Delegation { delegations: self.delegations.clone(), parent, usage: Usage::default() }
    }

    /// The tokens sub-agents spent on behalf of `session` since the last call.
    ///
    /// A delegation whose tool call was abandoned (the run was cancelled, or
    /// the call timed out) is still winding down in the background; this
    /// waits for it, briefly, so its tokens land in the run that caused them.
    async fn settle_delegated(&self, session: SessionId) -> Usage {
        let deadline = tokio::time::sleep(DELEGATION_SETTLE_TIMEOUT);
        tokio::pin!(deadline);
        loop {
            let changed = self.delegations.changed.notified();
            tokio::pin!(changed);
            // Register before looking, so a completion in between is not missed.
            changed.as_mut().enable();
            {
                let mut delegations = self.delegations.lock();
                match delegations.get(&session) {
                    None => return Usage::default(),
                    Some(delegated) if delegated.running == 0 => {
                        return delegations.remove(&session).unwrap_or_default().usage;
                    }
                    Some(_) => {}
                }
            }
            tokio::select! {
                () = &mut changed => {}
                () = &mut deadline => {
                    warn!(%session, "a sub-agent is still running; its usage will be charged late");
                    let mut delegations = self.delegations.lock();
                    return delegations
                        .get_mut(&session)
                        .map(|delegated| std::mem::take(&mut delegated.usage))
                        .unwrap_or_default();
                }
            }
        }
    }

    pub async fn create_session(&self, workspace: PathBuf) -> Result<Session, RuntimeError> {
        self.create_session_with(workspace, None, None).await
    }

    /// Create a session, optionally titled and linked to a parent session.
    pub(crate) async fn create_session_with(
        &self,
        workspace: PathBuf,
        parent: Option<SessionId>,
        title: Option<String>,
    ) -> Result<Session, RuntimeError> {
        let workspace = Workspace::new(workspace)
            .map_err(|error| RuntimeError::Workspace(error.to_string()))?;
        let root = workspace.root().to_path_buf();
        let mut session = match parent {
            Some(parent) => Session::child_of(parent, root, self.config.model.clone()),
            None => Session::new(root, self.config.model.clone()),
        };
        if let Some(title) = title {
            session.title = title;
        }
        self.store.save(&session).await?;
        let created = EventKind::SessionCreated {
            title: session.title.clone(),
            workspace: session.workspace.clone(),
            model: session.model.clone(),
        };
        self.emit(&mut session, None, created).await?;
        Ok(session)
    }

    /// Return a session whose last run never reached a terminal event (the
    /// process crashed or was killed) to a runnable state.
    ///
    /// Returns whether anything needed recovering. Only call this when no
    /// other process can still be running the session.
    pub async fn recover_interrupted(&self, session: &mut Session) -> Result<bool, RuntimeError> {
        if !matches!(session.status, SessionStatus::Running | SessionStatus::WaitingForApproval) {
            return Ok(false);
        }
        // If someone else holds the session it is not interrupted: it is
        // still running, and this fails with `StoreError::Locked`.
        let _session_lock = self.store.lock(session.id).await?;
        // Close the run that was interrupted, under its own id, so its start
        // and end pair up for anyone reading the event log.
        let events = self.store.events(session.id).await?;
        let interrupted = events.iter().rev().find_map(|event| match event.kind {
            EventKind::RunStarted { .. } => Some(event.run_id),
            EventKind::RunFinished { .. } => Some(None),
            _ => None,
        });
        let run_id = interrupted.flatten();
        self.emit(
            session,
            run_id,
            EventKind::Warning {
                message: "the previous run was interrupted before it finished; recovered".into(),
            },
        )
        .await?;
        self.emit(
            session,
            run_id,
            EventKind::RunFinished { reason: FinishReason::Cancelled, usage: Usage::default() },
        )
        .await?;
        Ok(true)
    }

    /// Run the agent on `prompt` until it finishes, fails, or is cancelled.
    pub async fn run(
        &self,
        session: &mut Session,
        prompt: impl Into<String>,
        cancellation: CancellationToken,
    ) -> Result<RunReport, RuntimeError> {
        self.run_with(session, prompt, RunOptions { cancellation, ..RunOptions::default() }).await
    }

    /// Like [`Agent::run`], with mid-run steering.
    #[instrument(skip_all, fields(session = %session.id))]
    pub async fn run_with(
        &self,
        session: &mut Session,
        prompt: impl Into<String>,
        options: RunOptions,
    ) -> Result<RunReport, RuntimeError> {
        let RunOptions { cancellation, steering, checkpoint: shared_checkpoint } = options;
        // Held for the whole run, so a second process cannot interleave
        // events into the same session.
        let _session_lock = self.store.lock(session.id).await?;
        let run_id = RunId::new();
        if session.status == SessionStatus::Running
            || session.status == SessionStatus::WaitingForApproval
        {
            return Err(RuntimeError::InvalidState(session.status));
        }
        let prompt = prompt.into();
        let workspace = Workspace::new(&session.workspace)
            .map_err(|error| RuntimeError::Workspace(error.to_string()))?;
        // Only a checkpoint this run created is announced; a shared one
        // belongs to (and was announced by) the parent run.
        let owns_checkpoint = shared_checkpoint.is_none() && self.checkpoint_root.is_some();
        let checkpoint = match (shared_checkpoint, &self.checkpoint_root) {
            (Some(shared), _) => Some(shared),
            (None, Some(root)) => Some(
                Checkpoint::create(root, workspace.clone(), run_id)
                    .await
                    .map_err(|error| RuntimeError::Checkpoint(error.to_string()))?,
            ),
            (None, None) => None,
        };
        self.emit(
            session,
            Some(run_id),
            EventKind::RunStarted { model: self.config.model.clone() },
        )
        .await?;
        if owns_checkpoint {
            self.emit(
                session,
                Some(run_id),
                EventKind::Checkpoint { label: checkpoint_label(run_id) },
            )
            .await?;
        }
        // A run that died between a tool call and its result leaves a
        // transcript no provider accepts; close the gap before continuing.
        let dangling = dangling_tool_calls(&session.messages);
        if !dangling.is_empty() {
            // What the interrupted run had already logged about a call
            // decides what is still missing.
            let events = self.store.events(session.id).await?;
            for call in &dangling {
                let logged = events.iter().rev().find_map(|event| match &event.kind {
                    EventKind::ToolCallFinished(result) if result.call_id == call.id => {
                        Some(result)
                    }
                    _ => None,
                });
                if let Some(result) = logged {
                    // The tool ran and its result was stored; only the
                    // transcript message was lost. Restore the real result.
                    let message = tool_result_message(call, result);
                    self.emit(session, Some(run_id), EventKind::Message(message)).await?;
                    continue;
                }
                let announced = events.iter().any(
                    |event| matches!(&event.kind, EventKind::ToolCallStarted(started) if started.id == call.id),
                );
                self.answer_unrun(session, run_id, call, !announced, INTERRUPTED_TOOL_RESULT)
                    .await?;
            }
        }
        let prompt_context = match &self.hooks {
            Some(hooks) => match hooks.on_prompt(session.id, &prompt, &cancellation).await {
                PromptGate::Proceed => None,
                PromptGate::AddContext(context) => Some(context),
                PromptGate::Block(reason) => {
                    let error = RuntimeError::PromptBlocked(reason);
                    return self.failed(session, run_id, Usage::default(), error).await;
                }
            },
            None => None,
        };
        self.emit(session, Some(run_id), EventKind::Message(Message::user(prompt))).await?;
        if let Some(context) = prompt_context.filter(|context| !context.trim().is_empty()) {
            self.emit(session, Some(run_id), EventKind::Message(hook_message(&context))).await?;
        }

        // Assembled once so every step of the run shares a cacheable prefix.
        let system = Message::system(self.system_prompt(&workspace));
        let mut usage = Usage::default();
        let mut response = String::new();
        let mut steps = 0;
        let mut repetition = RepetitionGuard::default();
        let mut stop_continuations = 0;
        let mut view =
            ModelView::new(&session.messages, self.context.as_ref(), self.reasoning.is_some());
        let specs = self.tools.specs();

        for step in 0..self.config.max_steps {
            if cancellation.is_cancelled() {
                return self.cancelled(session, run_id, usage).await;
            }
            // Deliver anything the user typed while the previous step ran.
            for message in steering.drain() {
                self.emit(session, Some(run_id), EventKind::Message(Message::user(message)))
                    .await?;
            }
            debug!(step, "starting model completion");
            view.sync(&session.messages);
            let maintained = view
                .maintain(&specs, self.provider.as_ref(), &self.config.model, &cancellation, false)
                .await;
            match maintained {
                Ok(maintenance) => {
                    self.apply_maintenance(session, run_id, maintenance, &mut view, &mut usage)
                        .await?;
                }
                Err(ContextError::Cancelled) => {
                    return self.cancelled(session, run_id, usage).await;
                }
                // Carry on with the unreduced view; if it really is too large
                // the provider says so and the overflow path below takes over.
                Err(error) => warn!(%error, "context maintenance failed"),
            }
            let mut recovered_overflow = false;
            let state = ProviderStateSink::new();
            let completion = loop {
                let request = CompletionRequest {
                    model: self.config.model.clone(),
                    messages: std::iter::once(system.clone())
                        .chain(view.messages().iter().cloned())
                        .collect(),
                    tools: specs.clone(),
                    max_output_tokens: self.config.max_output_tokens,
                    temperature: self.config.temperature,
                    metadata: json!({"run_id": run_id.to_string(), "step": step}),
                    reasoning: self.reasoning,
                    provider_state: self.reasoning.map(|_| state.clone()),
                };
                // What the provider says this request cost, which it may do
                // before a reply that then never completes.
                let mut spent = Usage::default();
                let completed =
                    self.complete(request, session, run_id, cancellation.clone(), &mut spent).await;
                if completed.is_err() {
                    usage.accumulate(spent);
                }
                match completed {
                    Ok(completion) => break completion,
                    Err(RuntimeError::Cancelled) => {
                        return self.cancelled(session, run_id, usage).await;
                    }
                    // The estimate was too optimistic: compact and try once more.
                    Err(RuntimeError::Provider(error))
                        if !recovered_overflow
                            && view.is_managed()
                            && is_context_overflow(&error) =>
                    {
                        recovered_overflow = true;
                        view.record_overflow(&specs);
                        let forced = view
                            .maintain(
                                &specs,
                                self.provider.as_ref(),
                                &self.config.model,
                                &cancellation,
                                true,
                            )
                            .await;
                        match forced {
                            Ok(maintenance) if maintenance.compaction.is_some() => {
                                self.apply_maintenance(
                                    session,
                                    run_id,
                                    maintenance,
                                    &mut view,
                                    &mut usage,
                                )
                                .await?;
                            }
                            Err(ContextError::Cancelled) => {
                                return self.cancelled(session, run_id, usage).await;
                            }
                            _ => {
                                let error = RuntimeError::Provider(error);
                                return self.failed(session, run_id, usage, error).await;
                            }
                        }
                    }
                    Err(error) => return self.failed(session, run_id, usage, error).await,
                }
            };
            steps += 1;
            let mut completion = completion;
            state.attach(&mut completion.message);
            view.record_usage(completion.usage, &specs);
            usage.accumulate(completion.usage);
            response = completion.message.text();
            let tool_calls = completion.message.tool_calls.clone();
            self.emit(session, Some(run_id), EventKind::Message(completion.message)).await?;

            if tool_calls.is_empty() {
                // The model is done, but the user queued more: keep going.
                if !steering.is_empty() && completion.stop_reason != StopReason::MaxTokens {
                    continue;
                }
                // A stop hook can send the model back to work, a bounded
                // number of times so a hook that never passes cannot loop.
                if let Some(hooks) = &self.hooks
                    && stop_continuations < MAX_STOP_CONTINUATIONS
                    && completion.stop_reason != StopReason::MaxTokens
                {
                    let feedback =
                        hooks.on_stop(session.id, stop_continuations > 0, &cancellation).await;
                    if let Some(feedback) = feedback.filter(|text| !text.trim().is_empty()) {
                        stop_continuations += 1;
                        self.emit(
                            session,
                            Some(run_id),
                            EventKind::Message(hook_message(&feedback)),
                        )
                        .await?;
                        continue;
                    }
                }
                let reason = if completion.stop_reason == StopReason::MaxTokens {
                    FinishReason::MaxTokens
                } else {
                    FinishReason::Completed
                };
                return self.finished(session, run_id, reason, usage, steps, response).await;
            }

            let repeats = repetition.observe(&tool_calls);
            if repeats >= MAX_IDENTICAL_TURNS {
                let error = RuntimeError::Stalled { repeats };
                return self.stalled(session, run_id, usage, error).await;
            }
            let environment = ToolEnvironment {
                workspace: &workspace,
                checkpoint: checkpoint.as_ref(),
                cancellation: &cancellation,
                note: (repeats >= WARN_IDENTICAL_TURNS).then_some(REPETITION_NOTE),
                session_id: session.id,
            };
            if self.execute_tools(session, run_id, tool_calls, &environment).await?
                == BatchOutcome::Cancelled
            {
                usage.accumulate(self.settle_delegated(session.id).await);
                return self.cancelled(session, run_id, usage).await;
            }
            usage.accumulate(self.settle_delegated(session.id).await);
        }

        self.finished(session, run_id, FinishReason::MaxSteps, usage, steps, response).await
    }

    /// Run one assistant turn's tool calls, recording exactly one result per
    /// call in the order the model issued them.
    ///
    /// Consecutive read-only calls that need no approval execute concurrently;
    /// everything else runs one at a time so effects are observed in order.
    async fn execute_tools(
        &self,
        session: &mut Session,
        run_id: RunId,
        calls: Vec<ToolCall>,
        environment: &ToolEnvironment<'_>,
    ) -> Result<BatchOutcome, RuntimeError> {
        // A steering note rides on the final result of the turn.
        let last = calls.len().saturating_sub(1);
        let note_for = |position: usize| environment.note.filter(|_| position == last);
        if let Some(note) = environment.note {
            self.emit(session, Some(run_id), EventKind::Warning { message: note.to_owned() })
                .await?;
        }
        let mut index = 0;
        while index < calls.len() {
            if environment.cancellation.is_cancelled() {
                // The transcript must stay well formed for a later resume:
                // every call the model made gets a result, even an unrun one.
                for call in &calls[index..] {
                    self.emit(session, Some(run_id), EventKind::ToolCallStarted(call.clone()))
                        .await?;
                    let result = ToolResult::failure(
                        call.id.clone(),
                        "Cancelled by the user before this tool ran.",
                    );
                    self.record_result(session, run_id, call, result, None).await?;
                }
                return Ok(BatchOutcome::Cancelled);
            }

            let parallel = calls[index..]
                .iter()
                .take_while(|call| self.runs_concurrently(call))
                .take(MAX_PARALLEL_TOOL_CALLS)
                .count();
            if parallel > 1 {
                let batch = &calls[index..index + parallel];
                for call in batch {
                    self.emit(session, Some(run_id), EventKind::ToolCallStarted(call.clone()))
                        .await?;
                }
                let results =
                    futures::future::join_all(batch.iter().map(|call| {
                        self.run_tool(call.clone(), environment.context(&self.config))
                    }))
                    .await;
                for (offset, (call, result)) in batch.iter().zip(results).enumerate() {
                    let note = note_for(index + offset);
                    self.record_result(session, run_id, call, result, note).await?;
                }
                index += parallel;
                continue;
            }

            let call = &calls[index];
            let note = note_for(index);
            index += 1;
            self.emit(session, Some(run_id), EventKind::ToolCallStarted(call.clone())).await?;
            let result = match self.authorize(session, run_id, call, environment).await? {
                Authorization::Granted(effective) => {
                    let effective = effective.unwrap_or_else(|| call.clone());
                    let mut result =
                        self.run_tool(effective.clone(), environment.context(&self.config)).await;
                    if let Some(hooks) = self.observing_hooks(&call.name) {
                        let extra = hooks
                            .after_tool(session.id, &effective, &result, environment.cancellation)
                            .await;
                        if let Some(extra) = extra.filter(|text| !text.trim().is_empty()) {
                            result.output.push_str("\n\n");
                            result.output.push_str(extra.trim_end());
                        }
                    }
                    result
                }
                Authorization::Refused(message) => ToolResult::failure(call.id.clone(), message),
            };
            self.record_result(session, run_id, call, result, note).await?;
        }
        Ok(if environment.cancellation.is_cancelled() {
            BatchOutcome::Cancelled
        } else {
            BatchOutcome::Completed
        })
    }

    /// Execute one call. A tool that panics fails that call only: letting the
    /// panic unwind through the run would leave the session marked as running
    /// with tool calls that never received a result.
    async fn run_tool(&self, call: ToolCall, context: ToolContext) -> ToolResult {
        let (call_id, name) = (call.id.clone(), call.name.clone());
        match AssertUnwindSafe(self.tools.execute(call, context)).catch_unwind().await {
            Ok(result) => result,
            Err(panic) => {
                let detail = panic
                    .downcast_ref::<&str>()
                    .map(|text| (*text).to_owned())
                    .or_else(|| panic.downcast_ref::<String>().cloned())
                    .unwrap_or_else(|| "no message".to_owned());
                warn!(tool = %name, %detail, "tool panicked");
                ToolResult::failure(
                    call_id,
                    format!(
                        "The `{name}` tool panicked ({detail}). This is a bug in the tool, not \
                         in the call; its effects are unknown, so verify the current state \
                         before relying on it or repeating it."
                    ),
                )
            }
        }
    }

    fn runs_concurrently(&self, call: &ToolCall) -> bool {
        let kind = self.tools.kind(&call.name);
        kind.is_read_only()
            && self.observing_hooks(&call.name).is_none()
            && invalid_tool_arguments(&call.arguments).is_none()
            && self.permissions.evaluate(call, kind) == PermissionOutcome::Allow
    }

    /// Persist and announce what a context-maintenance pass did.
    async fn apply_maintenance(
        &self,
        session: &mut Session,
        run_id: RunId,
        maintenance: Maintenance,
        view: &mut ModelView,
        usage: &mut Usage,
    ) -> Result<(), RuntimeError> {
        if let Some(report) = &maintenance.pruned {
            debug!(
                pruned = report.pruned,
                deduplicated = report.deduplicated,
                tokens_before = report.tokens_before,
                tokens_after = report.tokens_after,
                "pruned old tool output from the model's view"
            );
        }
        let Some((report, marker)) = maintenance.compaction else { return Ok(()) };
        usage.accumulate(report.summarizer_usage);
        if let Some(marker) = marker {
            // The view already holds this summary; the transcript copy only
            // makes the compaction survive a resume.
            self.emit(session, Some(run_id), EventKind::Message(marker)).await?;
            view.skip_transcript_message();
        }
        self.emit(
            session,
            Some(run_id),
            EventKind::Warning {
                message: format!(
                    "context compacted: {} earlier messages summarised (about {} → {} tokens)",
                    report.removed_count, report.tokens_before, report.tokens_after
                ),
            },
        )
        .await?;
        Ok(())
    }

    /// The hooks, if any of them care about `tool`.
    fn observing_hooks(&self, tool: &str) -> Option<&Arc<ChainedHooks>> {
        self.hooks.as_ref().filter(|hooks| hooks.observes_tool(tool))
    }

    async fn record_result(
        &self,
        session: &mut Session,
        run_id: RunId,
        call: &ToolCall,
        mut result: ToolResult,
        note: Option<&str>,
    ) -> Result<(), RuntimeError> {
        if let Some(note) = note {
            result.output.push_str("\n\n");
            result.output.push_str(note);
        }
        let message = tool_result_message(call, &result);
        self.emit(session, Some(run_id), EventKind::ToolCallFinished(result)).await?;
        self.emit(session, Some(run_id), EventKind::Message(message)).await?;
        Ok(())
    }

    /// Answer, on the tool's behalf, a call that did not run or whose result
    /// was lost. Event consumers track calls by their start and finish
    /// events, so the call is announced first unless it already was.
    async fn answer_unrun(
        &self,
        session: &mut Session,
        run_id: RunId,
        call: &ToolCall,
        announce: bool,
        explanation: &str,
    ) -> Result<(), RuntimeError> {
        if announce {
            self.emit(session, Some(run_id), EventKind::ToolCallStarted(call.clone())).await?;
        }
        let result = ToolResult::failure(call.id.clone(), explanation);
        let mut message = tool_result_message(call, &result);
        message.metadata["synthetic"] = json!(true);
        self.emit(session, Some(run_id), EventKind::ToolCallFinished(result)).await?;
        self.emit(session, Some(run_id), EventKind::Message(message)).await?;
        Ok(())
    }

    /// Evaluate permissions for `call`, asking the approval handler if needed.
    async fn authorize(
        &self,
        session: &mut Session,
        run_id: RunId,
        call: &ToolCall,
        environment: &ToolEnvironment<'_>,
    ) -> Result<Authorization, RuntimeError> {
        // Nothing to approve: the registry reports the unknown tool itself,
        // which tells the model what went wrong instead of blaming permissions.
        if !self.tools.contains(&call.name) {
            return Ok(Authorization::Granted(None));
        }
        // The provider could not parse what the model streamed (usually a
        // response cut off mid-call). Running the tool on a marker object
        // would only confuse it, so explain the real problem instead.
        if let Some(problem) = invalid_tool_arguments(&call.arguments) {
            return Ok(Authorization::Refused(format!(
                "The arguments for this call were not a valid JSON object ({problem}), so the \
                 tool was not run. Issue the call again with complete, valid arguments; if the \
                 content is very large, split it into smaller calls."
            )));
        }
        let kind = self.tools.kind(&call.name);
        let gate = match self.observing_hooks(&call.name) {
            Some(hooks) => hooks.gate(session.id, call, environment.cancellation).await,
            None => GateDecision::default(),
        };
        if let Some(reason) = gate.block {
            return Ok(Authorization::Refused(format!("Blocked by a hook: {reason}")));
        }
        let rewritten = gate.rewritten.map(|arguments| ToolCall { arguments, ..call.clone() });
        let (hook_approved, hook_asks) = (gate.approved, gate.ask);
        let call = rewritten.as_ref().unwrap_or(call);
        let outcome = match (self.permissions.evaluate(call, kind), hook_asks) {
            (PermissionOutcome::Deny { reason }, _) => PermissionOutcome::Deny { reason },
            (_, Some(reason)) => {
                PermissionOutcome::Ask { reason: format!("a hook asked: {reason}") }
            }
            // A hook's approval replaces the prompt, except in plan mode,
            // which stays read-only no matter what.
            (PermissionOutcome::Ask { .. }, None)
                if hook_approved && self.permissions.mode() != PermissionMode::Plan =>
            {
                PermissionOutcome::Allow
            }
            (outcome, None) => outcome,
        };
        let reason = match outcome {
            PermissionOutcome::Allow => return Ok(Authorization::Granted(rewritten)),
            PermissionOutcome::Deny { reason } => {
                return Ok(Authorization::Refused(format!(
                    "Permission denied: {reason}. Do not retry this call."
                )));
            }
            PermissionOutcome::Ask { reason } => reason,
        };
        let Some(handler) = &self.approvals else {
            return Ok(Authorization::Refused(format!(
                "Permission denied: {reason}, and this run is non-interactive so nobody can \
                 approve it. Continue without this tool or explain what is blocked."
            )));
        };
        self.emit(
            session,
            Some(run_id),
            EventKind::ApprovalRequested { call_id: call.id.clone(), reason: reason.clone() },
        )
        .await?;
        let request = ApprovalRequest {
            session_id: session.id,
            call: call.clone(),
            kind,
            reason,
            subject: call_subject(call),
        };
        let response = tokio::select! {
            biased;
            () = environment.cancellation.cancelled() => {
                ApprovalResponse::Deny { feedback: Some("the run was cancelled".into()) }
            }
            response = handler.request(request) => response,
        };
        let approved = !matches!(response, ApprovalResponse::Deny { .. });
        self.emit(
            session,
            Some(run_id),
            EventKind::ApprovalResolved { call_id: call.id.clone(), approved },
        )
        .await?;
        Ok(match response {
            ApprovalResponse::AllowOnce => Authorization::Granted(rewritten),
            ApprovalResponse::AllowAlways => {
                self.permissions.grant(Permissions::grant_for(call, kind));
                Authorization::Granted(rewritten)
            }
            ApprovalResponse::Deny { feedback } => Authorization::Refused(match feedback {
                Some(feedback) if !feedback.trim().is_empty() => {
                    format!("The user denied this tool call and said: {}", feedback.trim())
                }
                _ => "The user denied this tool call. Do not retry it; choose another approach \
                      or ask the user what they would like instead."
                    .to_owned(),
            }),
        })
    }

    async fn complete(
        &self,
        request: CompletionRequest,
        session: &mut Session,
        run_id: RunId,
        cancellation: CancellationToken,
        spent: &mut Usage,
    ) -> Result<Completion, RuntimeError> {
        let mut stream = tokio::select! {
            biased;
            () = cancellation.cancelled() => return Err(RuntimeError::Cancelled),
            result = self.provider.complete(request, cancellation.clone()) => result?,
        };
        let message_id = MessageId::new();
        let mut text = String::new();
        let mut tool_calls = Vec::new();
        let stop_reason = loop {
            let event = tokio::select! {
                biased;
                () = cancellation.cancelled() => return Err(RuntimeError::Cancelled),
                event = stream.next() => event,
            };
            match event {
                Some(Ok(StreamEvent::TextDelta(delta))) => {
                    text.push_str(&delta);
                    self.emit(session, Some(run_id), EventKind::TextDelta { message_id, delta })
                        .await?;
                }
                Some(Ok(StreamEvent::ReasoningDelta(delta))) => {
                    self.emit(
                        session,
                        Some(run_id),
                        EventKind::ReasoningDelta { message_id, delta },
                    )
                    .await?;
                }
                Some(Ok(StreamEvent::ToolCall(call))) => tool_calls.push(call),
                Some(Ok(StreamEvent::Usage(next))) => *spent = next,
                Some(Ok(StreamEvent::Done(reason))) => break reason,
                Some(Err(error)) => return Err(RuntimeError::Provider(error)),
                None => {
                    return Err(RuntimeError::Protocol(
                        "provider stream ended without a terminal Done event".into(),
                    ));
                }
            }
        };
        // An empty end-of-turn is a legitimate (if terse) way for a model to
        // say it has nothing to add after its tools ran; anything else that
        // is empty means the stream was malformed.
        if text.is_empty()
            && tool_calls.is_empty()
            && !matches!(stop_reason, StopReason::MaxTokens | StopReason::EndTurn)
        {
            return Err(RuntimeError::Protocol("provider returned an empty completion".into()));
        }
        let mut message = Message::assistant(text).with_tool_calls(tool_calls);
        message.id = message_id;
        Ok(Completion { message, usage: *spent, stop_reason })
    }

    async fn emit(
        &self,
        session: &mut Session,
        run_id: Option<RunId>,
        kind: EventKind,
    ) -> Result<Event, RuntimeError> {
        let event = Event {
            id: harness_core::EventId::new(),
            session_id: session.id,
            sequence: session.next_sequence,
            timestamp: Utc::now(),
            run_id,
            kind,
        };
        self.store.append(&event).await?;
        session.next_sequence += 1;
        session.updated_at = Utc::now();
        match &event.kind {
            EventKind::RunStarted { model } => {
                session.status = SessionStatus::Running;
                session.model = model.clone();
            }
            EventKind::Message(message) => session.push(message.clone()),
            EventKind::ApprovalRequested { .. } => {
                session.status = SessionStatus::WaitingForApproval;
            }
            EventKind::ApprovalResolved { .. } => session.status = SessionStatus::Running,
            EventKind::RunFinished { reason, usage } => {
                session.status = if *reason == FinishReason::ProviderError {
                    SessionStatus::Failed
                } else {
                    SessionStatus::Idle
                };
                session.usage.accumulate(*usage);
            }
            _ => {}
        }
        // Deltas do not alter the snapshot; the message that follows persists it.
        if !event.kind.is_transient() {
            self.store.save(session).await?;
        }
        let _ = self.events.send(event.clone());
        Ok(event)
    }

    async fn finished(
        &self,
        session: &mut Session,
        run_id: RunId,
        reason: FinishReason,
        usage: Usage,
        steps: usize,
        response: String,
    ) -> Result<RunReport, RuntimeError> {
        self.emit(session, Some(run_id), EventKind::RunFinished { reason, usage }).await?;
        Ok(RunReport {
            run_id,
            reason,
            usage,
            steps,
            response,
            checkpoint_id: self.checkpoint_root.as_ref().map(|_| run_id),
        })
    }

    async fn cancelled(
        &self,
        session: &mut Session,
        run_id: RunId,
        usage: Usage,
    ) -> Result<RunReport, RuntimeError> {
        self.emit(
            session,
            Some(run_id),
            EventKind::RunFinished { reason: FinishReason::Cancelled, usage },
        )
        .await?;
        Err(RuntimeError::Cancelled)
    }

    /// End a run that keeps repeating itself without making progress.
    async fn stalled(
        &self,
        session: &mut Session,
        run_id: RunId,
        usage: Usage,
        error: RuntimeError,
    ) -> Result<RunReport, RuntimeError> {
        warn!(%error, "run stalled");
        // The final assistant turn's calls still need results to stay resumable.
        for call in dangling_tool_calls(&session.messages) {
            let reason = "Not run: the run was stopped for repeating identical tool calls.";
            self.answer_unrun(session, run_id, &call, true, reason).await?;
        }
        self.emit(
            session,
            Some(run_id),
            EventKind::Error { message: error.to_string(), recoverable: true },
        )
        .await?;
        self.emit(
            session,
            Some(run_id),
            EventKind::RunFinished { reason: FinishReason::ToolError, usage },
        )
        .await?;
        Err(error)
    }

    async fn failed(
        &self,
        session: &mut Session,
        run_id: RunId,
        usage: Usage,
        error: RuntimeError,
    ) -> Result<RunReport, RuntimeError> {
        warn!(%error, "run failed");
        self.emit(
            session,
            Some(run_id),
            EventKind::Error { message: error.to_string(), recoverable: false },
        )
        .await?;
        self.emit(
            session,
            Some(run_id),
            EventKind::RunFinished { reason: FinishReason::ProviderError, usage },
        )
        .await?;
        Err(error)
    }
}

/// How long a run waits for abandoned sub-agent runs to report their usage.
const DELEGATION_SETTLE_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Default)]
struct Delegated {
    usage: Usage,
    running: usize,
}

/// Sub-agent accounting shared by an agent and everything derived from it.
#[derive(Default)]
struct Delegations {
    by_parent: Mutex<HashMap<SessionId, Delegated>>,
    changed: Notify,
}

impl Delegations {
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<SessionId, Delegated>> {
        // The map is only ever updated in single steps, so a panic elsewhere
        // cannot leave it half-written.
        self.by_parent.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// One sub-agent run in flight; see [`Agent::begin_delegation`].
pub(crate) struct Delegation {
    delegations: Arc<Delegations>,
    parent: SessionId,
    usage: Usage,
}

impl Delegation {
    /// Record what the sub-agent run spent.
    pub(crate) fn charge(&mut self, usage: Usage) {
        self.usage = usage;
    }
}

impl Drop for Delegation {
    fn drop(&mut self) {
        {
            let mut delegations = self.delegations.lock();
            let delegated = delegations.entry(self.parent).or_default();
            delegated.running = delegated.running.saturating_sub(1);
            delegated.usage.accumulate(self.usage);
        }
        self.delegations.changed.notify_waiters();
    }
}

/// Identical consecutive tool turns after which the model is warned.
const WARN_IDENTICAL_TURNS: usize = 3;
/// Identical consecutive tool turns after which the run is stopped.
const MAX_IDENTICAL_TURNS: usize = 6;
const REPETITION_NOTE: &str = "[harness] You have now made this exact tool call several times in \
     a row and it keeps returning the same result. Repeating it will not help. Step back, \
     reconsider the approach, and try something different or explain what is blocking you.";

/// Counts how many consecutive assistant turns issued identical tool calls.
#[derive(Default)]
struct RepetitionGuard {
    last: Option<String>,
    repeats: usize,
}

impl RepetitionGuard {
    /// Record a turn and return how many times in a row it has now occurred.
    fn observe(&mut self, calls: &[ToolCall]) -> usize {
        let mut signature = String::new();
        for call in calls {
            signature.push_str(&call.name);
            signature.push('\u{1f}');
            signature.push_str(&call.arguments.to_string());
            signature.push('\u{1e}');
        }
        if self.last.as_deref() == Some(signature.as_str()) {
            self.repeats += 1;
        } else {
            self.last = Some(signature);
            self.repeats = 1;
        }
        self.repeats
    }
}

/// Upper bound on read-only tool calls executed at once.
const MAX_PARALLEL_TOOL_CALLS: usize = 16;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum BatchOutcome {
    Completed,
    Cancelled,
}

enum Authorization {
    /// Run the call, with rewritten arguments when a hook supplied them.
    Granted(Option<ToolCall>),
    Refused(String),
}

/// How many times stop hooks may send one run back to work.
const MAX_STOP_CONTINUATIONS: usize = 3;

/// A user-role message carrying text injected by a hook.
fn hook_message(text: &str) -> Message {
    let mut message = Message::user(text.trim_end());
    message.metadata = json!({ "source": "hook" });
    message
}

/// Per-run inputs shared by every tool call.
struct ToolEnvironment<'a> {
    workspace: &'a Workspace,
    checkpoint: Option<&'a Checkpoint>,
    cancellation: &'a CancellationToken,
    /// Appended to the last result of the turn to steer the model.
    note: Option<&'static str>,
    session_id: SessionId,
}

impl ToolEnvironment<'_> {
    fn context(&self, config: &RuntimeConfig) -> ToolContext {
        let mut context = ToolContext::new(self.workspace.clone());
        context.cancellation = self.cancellation.clone();
        context.timeout = config.tool_timeout();
        context.max_output_bytes = config.max_tool_output_bytes;
        context.checkpoint = self.checkpoint.cloned();
        context.session_id = Some(self.session_id);
        context
    }
}

struct Completion {
    message: Message,
    usage: Usage,
    stop_reason: StopReason,
}

const INTERRUPTED_TOOL_RESULT: &str = "This tool call was interrupted before it produced a result \
     (the previous run ended unexpectedly). Its effects are unknown: verify the current state \
     before relying on it or repeating it.";

/// Tool calls in the final assistant turn that have no result message yet.
fn dangling_tool_calls(messages: &[Message]) -> Vec<ToolCall> {
    let Some(position) = messages
        .iter()
        .rposition(|message| message.role == Role::Assistant && !message.tool_calls.is_empty())
    else {
        return Vec::new();
    };
    let answered: Vec<_> = messages[position + 1..]
        .iter()
        .filter_map(|message| message.tool_call_id.as_ref())
        .collect();
    messages[position]
        .tool_calls
        .iter()
        .filter(|call| !answered.contains(&&call.id))
        .cloned()
        .collect()
}

fn tool_result_message(call: &ToolCall, result: &ToolResult) -> Message {
    let mut message = Message::tool(call.id.clone(), call.name.clone(), result.output.clone());
    message.metadata = json!({
        "structured": result.structured.clone(),
        "is_error": result.is_error,
        "duration_ms": result.duration.as_millis(),
        "truncated": result.truncated,
    });
    message
}

/// The label of the checkpoint event a run emits when it starts: the id to
/// give `harness rollback` (equal to the run id) to undo the run's file edits.
fn checkpoint_label(run_id: RunId) -> String {
    format!("rollback point {run_id}: `harness rollback {run_id}` undoes this run's file changes")
}

