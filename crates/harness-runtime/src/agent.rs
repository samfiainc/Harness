use std::{path::PathBuf, sync::Arc};

use chrono::Utc;
use futures::StreamExt;
use harness_core::{
    Event, EventKind, FinishReason, Message, MessageId, RunId, RuntimeConfig, Session,
    SessionStatus, ToolCall, Usage,
};
use harness_provider::{CompletionRequest, ModelProvider, StopReason, StreamEvent};
use harness_tools::{Checkpoint, ToolContext, ToolRegistry, Workspace};
use serde_json::json;
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;
use tracing::{debug, instrument, warn};

use crate::{Permissions, PromptContext, RuntimeError, SessionStore, build_system_prompt};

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

#[derive(Clone)]
pub struct Agent {
    provider: Arc<dyn ModelProvider>,
    store: Arc<dyn SessionStore>,
    tools: Arc<ToolRegistry>,
    config: RuntimeConfig,
    events: broadcast::Sender<Event>,
    checkpoint_root: Option<PathBuf>,
    permissions: Permissions,
    prompt_sections: Arc<Vec<(String, String)>>,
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
            prompt_sections: Arc::new(Vec::new()),
        }
    }

    #[must_use]
    pub fn with_checkpoint_root(mut self, root: impl Into<PathBuf>) -> Self {
        self.checkpoint_root = Some(root.into());
        self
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

    #[must_use]
    pub fn config(&self) -> &RuntimeConfig {
        &self.config
    }

    /// The exact system prompt a run in `workspace` would send.
    #[must_use]
    pub fn system_prompt(&self, workspace: &Workspace) -> String {
        let mut context =
            PromptContext::gather(workspace, &self.config.model, self.permissions.mode());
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

    pub async fn create_session(&self, workspace: PathBuf) -> Result<Session, RuntimeError> {
        let workspace = Workspace::new(workspace)
            .map_err(|error| RuntimeError::Workspace(error.to_string()))?;
        let session = Session::new(workspace.root().to_path_buf(), self.config.model.clone());
        self.store.save(&session).await?;
        let mut session = session;
        let created = EventKind::SessionCreated {
            title: session.title.clone(),
            workspace: session.workspace.clone(),
            model: session.model.clone(),
        };
        self.emit(&mut session, None, created).await?;
        Ok(session)
    }

    #[instrument(skip_all, fields(session = %session.id))]
    pub async fn run(
        &self,
        session: &mut Session,
        prompt: impl Into<String>,
        cancellation: CancellationToken,
    ) -> Result<RunReport, RuntimeError> {
        let run_id = RunId::new();
        if session.status == SessionStatus::Running
            || session.status == SessionStatus::WaitingForApproval
        {
            return Err(RuntimeError::InvalidState(session.status));
        }
        let prompt = prompt.into();
        let workspace = Workspace::new(&session.workspace)
            .map_err(|error| RuntimeError::Workspace(error.to_string()))?;
        let checkpoint = match &self.checkpoint_root {
            Some(root) => Some(
                Checkpoint::create(root, workspace.clone(), run_id)
                    .await
                    .map_err(|error| RuntimeError::Checkpoint(error.to_string()))?,
            ),
            None => None,
        };
        self.emit(
            session,
            Some(run_id),
            EventKind::RunStarted { model: self.config.model.clone() },
        )
        .await?;
        self.emit(session, Some(run_id), EventKind::Message(Message::user(prompt))).await?;

        // Assembled once so every step of the run shares a cacheable prefix.
        let system = Message::system(self.system_prompt(&workspace));
        let mut usage = Usage::default();
        let mut response = String::new();
        let mut steps = 0;

        for step in 0..self.config.max_steps {
            if cancellation.is_cancelled() {
                return self.cancelled(session, run_id, usage).await;
            }
            debug!(step, "starting model completion");
            let request = CompletionRequest {
                model: self.config.model.clone(),
                messages: std::iter::once(system.clone())
                    .chain(session.messages.iter().cloned())
                    .collect(),
                tools: self.tools.specs(),
                max_output_tokens: self.config.max_output_tokens,
                temperature: self.config.temperature,
                metadata: json!({"run_id": run_id.to_string(), "step": step}),
            };
            let completion =
                match self.complete(request, session, run_id, cancellation.clone()).await {
                    Ok(completion) => completion,
                    Err(RuntimeError::Cancelled) => {
                        return self.cancelled(session, run_id, usage).await;
                    }
                    Err(error) => return self.failed(session, run_id, usage, error).await,
                };
            steps += 1;
            usage.accumulate(completion.usage);
            response = completion.message.text();
            let tool_calls = completion.message.tool_calls.clone();
            self.emit(session, Some(run_id), EventKind::Message(completion.message)).await?;

            if tool_calls.is_empty() {
                let reason = if completion.stop_reason == StopReason::MaxTokens {
                    FinishReason::MaxTokens
                } else {
                    FinishReason::Completed
                };
                return self.finished(session, run_id, reason, usage, steps, response).await;
            }

            for call in tool_calls {
                if cancellation.is_cancelled() {
                    return self.cancelled(session, run_id, usage).await;
                }
                self.emit(session, Some(run_id), EventKind::ToolCallStarted(call.clone())).await?;
                let mut context = ToolContext::new(workspace.clone());
                context.cancellation = cancellation.clone();
                context.timeout = self.config.tool_timeout();
                context.max_output_bytes = self.config.max_tool_output_bytes;
                context.checkpoint = checkpoint.clone();
                let result = self.tools.execute(call.clone(), context).await;
                let tool_message = tool_result_message(&call, &result);
                self.emit(session, Some(run_id), EventKind::ToolCallFinished(result)).await?;
                self.emit(session, Some(run_id), EventKind::Message(tool_message)).await?;
            }
        }

        self.finished(session, run_id, FinishReason::MaxSteps, usage, steps, response).await
    }

    async fn complete(
        &self,
        request: CompletionRequest,
        session: &mut Session,
        run_id: RunId,
        cancellation: CancellationToken,
    ) -> Result<Completion, RuntimeError> {
        let mut stream = tokio::select! {
            biased;
            () = cancellation.cancelled() => return Err(RuntimeError::Cancelled),
            result = self.provider.complete(request, cancellation.clone()) => result?,
        };
        let message_id = MessageId::new();
        let mut text = String::new();
        let mut tool_calls = Vec::new();
        let mut usage = Usage::default();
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
                Some(Ok(StreamEvent::Usage(next))) => usage = next,
                Some(Ok(StreamEvent::Done(reason))) => break reason,
                Some(Err(error)) => return Err(RuntimeError::Provider(error)),
                None => {
                    return Err(RuntimeError::Protocol(
                        "provider stream ended without a terminal Done event".into(),
                    ));
                }
            }
        };
        if text.is_empty() && tool_calls.is_empty() && stop_reason != StopReason::MaxTokens {
            return Err(RuntimeError::Protocol("provider returned an empty completion".into()));
        }
        let mut message = Message::assistant(text).with_tool_calls(tool_calls);
        message.id = message_id;
        Ok(Completion { message, usage, stop_reason })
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

struct Completion {
    message: Message,
    usage: Usage,
    stop_reason: StopReason,
}

fn tool_result_message(call: &ToolCall, result: &harness_core::ToolResult) -> Message {
    let mut message = Message::tool(call.id.clone(), call.name.clone(), result.output.clone());
    message.metadata = json!({
        "structured": result.structured.clone(),
        "is_error": result.is_error,
        "duration_ms": result.duration.as_millis(),
        "truncated": result.truncated,
    });
    message
}
