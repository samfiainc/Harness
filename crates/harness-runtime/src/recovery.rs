use std::collections::BTreeMap;

use harness_core::{
    Event, EventKind, Message, Role, RunId, Session, SessionId, ToolCall, ToolCallId,
};
use serde::{Deserialize, Serialize};

/// The recovery action derived from the durable event log.
///
/// Tool calls that may have started are never retried automatically: a crash can
/// happen after the external effect but before its result is persisted.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", content = "data", rename_all = "snake_case")]
pub enum RecoveryAction {
    /// No run is active. A caller may accept a new prompt without replaying work.
    Resume,
    /// Retry only the current provider attempt, after reconstructing prior messages.
    RetryProviderAttempt { run_id: RunId },
    /// Ask the user to establish whether these externally visible calls took effect.
    VerifyToolEffects { run_id: RunId, calls: Vec<ToolCall> },
    /// Resume only after every listed approval has been explicitly resolved.
    ResolveApprovals { run_id: RunId, approvals: Vec<PendingApproval> },
    /// The history has no safe automatic continuation, or is inconsistent.
    RequiresUserDecision { run_id: Option<RunId>, reason: String },
}

/// An approval request that has no durable resolution.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct PendingApproval {
    pub call_id: ToolCallId,
    pub reason: String,
}

/// A point-in-time recovery classification of one session.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RecoveryPlan {
    pub session_id: SessionId,
    /// The last event sequence considered by this plan, or zero for an empty log.
    pub through_sequence: u64,
    pub action: RecoveryAction,
}

impl RecoveryPlan {
    /// Classifies an interrupted session without changing it.
    ///
    /// Events are authoritative because stores append them before saving the
    /// snapshot. Consequently, a snapshot may lag the log, but it must never be
    /// ahead of it. Malformed or non-contiguous histories fail closed.
    #[must_use]
    pub fn classify(session: &Session, events: &[Event]) -> Self {
        let through_sequence = events.last().map_or(0, |event| event.sequence);
        let invalid = |run_id, reason: String| Self {
            session_id: session.id,
            through_sequence,
            action: RecoveryAction::RequiresUserDecision { run_id, reason },
        };

        if events.is_empty() {
            if session.next_sequence == 1 {
                return Self {
                    session_id: session.id,
                    through_sequence,
                    action: RecoveryAction::Resume,
                };
            }
            return invalid(None, "the session snapshot refers to missing events".into());
        }
        if session.next_sequence > through_sequence + 1 {
            return invalid(None, "the session snapshot is ahead of the durable event log".into());
        }

        let mut active: Option<ActiveRun> = None;
        for (index, event) in events.iter().enumerate() {
            let expected_sequence = index as u64 + 1;
            if event.session_id != session.id {
                return invalid(
                    event.run_id,
                    "the event log contains an event from another session".into(),
                );
            }
            if event.sequence != expected_sequence {
                return invalid(
                    event.run_id,
                    format!(
                        "event sequences are not contiguous: expected {expected_sequence}, got {}",
                        event.sequence
                    ),
                );
            }
            if let Err(reason) = apply_event(&mut active, event) {
                let run_id = active.as_ref().map_or(event.run_id, |run| Some(run.id));
                return invalid(run_id, reason);
            }
        }

        let action = match active {
            None => RecoveryAction::Resume,
            Some(run) => classify_active(run),
        };
        Self { session_id: session.id, through_sequence, action }
    }

    /// Whether continuation avoids both unresolved approvals and uncertain tool effects.
    #[must_use]
    pub fn can_resume_automatically(&self) -> bool {
        matches!(self.action, RecoveryAction::Resume | RecoveryAction::RetryProviderAttempt { .. })
    }

    /// Whether the user must inspect effects, resolve approvals, or repair history.
    #[must_use]
    pub fn requires_user_decision(&self) -> bool {
        !self.can_resume_automatically()
    }

    /// Whether this plan still describes a log with the supplied final sequence.
    #[must_use]
    pub fn is_current(&self, session_id: SessionId, through_sequence: u64) -> bool {
        self.session_id == session_id && self.through_sequence == through_sequence
    }
}

#[derive(Debug)]
struct ActiveRun {
    id: RunId,
    provider_in_flight: bool,
    final_response: bool,
    tools: BTreeMap<ToolCallId, ToolProgress>,
    approvals: BTreeMap<ToolCallId, PendingApproval>,
}

impl ActiveRun {
    fn new(id: RunId) -> Self {
        Self {
            id,
            provider_in_flight: true,
            final_response: false,
            tools: BTreeMap::new(),
            approvals: BTreeMap::new(),
        }
    }
}

#[derive(Debug)]
struct ToolProgress {
    call: ToolCall,
    started: bool,
    finished: bool,
}

fn apply_event(active: &mut Option<ActiveRun>, event: &Event) -> Result<(), String> {
    match &event.kind {
        EventKind::RunStarted { .. } => {
            if active.is_some() {
                return Err("a new run started before the previous run terminated".into());
            }
            let run_id = event
                .run_id
                .ok_or_else(|| "a run-started event has no run identifier".to_owned())?;
            *active = Some(ActiveRun::new(run_id));
            return Ok(());
        }
        EventKind::RunFinished { .. } | EventKind::RunCancelled => {
            let run =
                active.take().ok_or_else(|| "a terminal run event has no active run".to_owned())?;
            if event.run_id.is_some() && event.run_id != Some(run.id) {
                return Err("a terminal run event belongs to a different run".into());
            }
            if run.approvals.is_empty()
                && run.tools.values().all(|tool| !tool.started || tool.finished)
            {
                return Ok(());
            }
            return Err("a run terminated with unresolved tool effects or approvals".into());
        }
        EventKind::SessionCreated { .. } => {
            if active.is_none() && event.run_id.is_none() && event.sequence == 1 {
                return Ok(());
            }
            return Err("a session-created event occurs outside the start of the log".into());
        }
        _ => {}
    }

    let run = active
        .as_mut()
        .ok_or_else(|| "a run-scoped event occurs without an active run".to_owned())?;
    if event.run_id != Some(run.id) {
        return Err("a run-scoped event belongs to a different run".into());
    }

    match &event.kind {
        EventKind::Message(message) => record_message(run, message)?,
        EventKind::ToolCallStarted(call) => {
            if run.final_response {
                return Err("a tool started after the final assistant response".into());
            }
            let progress = run.tools.entry(call.id.clone()).or_insert_with(|| ToolProgress {
                call: call.clone(),
                started: false,
                finished: false,
            });
            if progress.started {
                return Err("a tool call has more than one start event".into());
            }
            progress.call = call.clone();
            progress.started = true;
            run.provider_in_flight = false;
        }
        EventKind::ToolCallFinished(result) => {
            let progress =
                run.tools
                    .get_mut(&result.call_id)
                    .filter(|progress| progress.started)
                    .ok_or_else(|| "a tool finished without a matching start event".to_owned())?;
            if progress.finished {
                return Err("a tool call has more than one finish event".into());
            }
            progress.finished = true;
            run.provider_in_flight = run.tools.values().all(|tool| tool.finished);
        }
        EventKind::ApprovalRequested { call_id, reason } => {
            if run
                .approvals
                .insert(
                    call_id.clone(),
                    PendingApproval { call_id: call_id.clone(), reason: reason.clone() },
                )
                .is_some()
            {
                return Err("an approval was requested more than once".into());
            }
            run.provider_in_flight = false;
        }
        EventKind::ApprovalResolved { call_id, .. } => {
            if run.approvals.remove(call_id).is_none() {
                return Err("an approval was resolved without a matching request".into());
            }
        }
        EventKind::TextDelta { .. } | EventKind::ReasoningDelta { .. } => {
            if !run.provider_in_flight {
                return Err("a provider delta occurs outside a provider attempt".into());
            }
        }
        EventKind::Error { .. } | EventKind::Warning { .. } | EventKind::Checkpoint { .. } => {}
        EventKind::RunStarted { .. }
        | EventKind::RunFinished { .. }
        | EventKind::RunCancelled
        | EventKind::SessionCreated { .. } => unreachable!("terminal events returned above"),
    }
    Ok(())
}

fn record_message(run: &mut ActiveRun, message: &Message) -> Result<(), String> {
    if message.role != Role::Assistant {
        return Ok(());
    }
    if !run.provider_in_flight {
        return Err("an assistant message arrives without a provider attempt".into());
    }
    run.provider_in_flight = false;
    run.final_response = message.tool_calls.is_empty();
    for call in &message.tool_calls {
        if run
            .tools
            .insert(
                call.id.clone(),
                ToolProgress { call: call.clone(), started: false, finished: false },
            )
            .is_some()
        {
            return Err("an assistant message repeats a tool call identifier".into());
        }
    }
    Ok(())
}

fn classify_active(run: ActiveRun) -> RecoveryAction {
    let uncertain = run
        .tools
        .values()
        .filter(|tool| tool.started && !tool.finished)
        .map(|tool| tool.call.clone())
        .collect::<Vec<_>>();
    if !uncertain.is_empty() {
        return RecoveryAction::VerifyToolEffects { run_id: run.id, calls: uncertain };
    }
    if !run.approvals.is_empty() {
        return RecoveryAction::ResolveApprovals {
            run_id: run.id,
            approvals: run.approvals.into_values().collect(),
        };
    }
    if run.provider_in_flight {
        return RecoveryAction::RetryProviderAttempt { run_id: run.id };
    }
    if run.final_response {
        return RecoveryAction::RequiresUserDecision {
            run_id: Some(run.id),
            reason: "the final assistant response is durable but the run has no terminal event"
                .into(),
        };
    }

    let finished = run.tools.values().filter(|tool| tool.finished).count();
    if !run.tools.is_empty() && finished == run.tools.len() {
        return RecoveryAction::RetryProviderAttempt { run_id: run.id };
    }

    RecoveryAction::RequiresUserDecision {
        run_id: Some(run.id),
        reason: format!(
            "the run stopped within a tool batch ({finished} finished, {} requested)",
            run.tools.len()
        ),
    }
}

#[cfg(test)]
mod tests {
    use harness_core::{EventKind, FinishReason, Message, Session, ToolResult, Usage};

    use super::*;

    fn session() -> Session {
        Session::new("/workspace".into(), "mock")
    }

    fn event(session: &Session, events: &mut Vec<Event>, run_id: Option<RunId>, kind: EventKind) {
        let mut event = Event::new(session.id, events.len() as u64 + 1, kind);
        event.run_id = run_id;
        events.push(event);
    }

    fn started_run(session: &Session) -> (RunId, Vec<Event>) {
        let run_id = RunId::new();
        let mut events = Vec::new();
        event(session, &mut events, Some(run_id), EventKind::RunStarted { model: "mock".into() });
        event(session, &mut events, Some(run_id), EventKind::Message(Message::user("work")));
        (run_id, events)
    }

    #[test]
    fn idle_and_terminal_runs_resume_even_when_snapshot_is_stale() {
        let mut session = session();
        assert_eq!(RecoveryPlan::classify(&session, &[]).action, RecoveryAction::Resume);

        let (run_id, mut events) = started_run(&session);
        event(
            &session,
            &mut events,
            Some(run_id),
            EventKind::RunFinished { reason: FinishReason::Cancelled, usage: Usage::default() },
        );
        session.next_sequence = 2;
        let plan = RecoveryPlan::classify(&session, &events);
        assert_eq!(plan.action, RecoveryAction::Resume);
        assert!(plan.can_resume_automatically());
        assert!(plan.is_current(session.id, 3));
    }

    #[test]
    fn provider_attempt_can_be_retried_without_replaying_tools() {
        let session = session();
        let (run_id, mut events) = started_run(&session);
        event(
            &session,
            &mut events,
            Some(run_id),
            EventKind::TextDelta {
                message_id: harness_core::MessageId::new(),
                delta: "part".into(),
            },
        );
        let plan = RecoveryPlan::classify(&session, &events);
        assert_eq!(plan.action, RecoveryAction::RetryProviderAttempt { run_id });
        assert!(!plan.requires_user_decision());
    }

    #[test]
    fn started_tool_requires_effect_verification() {
        let session = session();
        let (run_id, mut events) = started_run(&session);
        let call = ToolCall::new("write_file", serde_json::json!({"path": "answer.txt"}));
        event(
            &session,
            &mut events,
            Some(run_id),
            EventKind::Message(Message::assistant("").with_tool_calls(vec![call.clone()])),
        );
        event(&session, &mut events, Some(run_id), EventKind::ToolCallStarted(call.clone()));

        let plan = RecoveryPlan::classify(&session, &events);
        assert_eq!(plan.action, RecoveryAction::VerifyToolEffects { run_id, calls: vec![call] });
        assert!(plan.requires_user_decision());
    }

    #[test]
    fn completed_tool_batch_retries_only_the_next_provider_attempt() {
        let session = session();
        let (run_id, mut events) = started_run(&session);
        let call = ToolCall::new("read_file", serde_json::json!({"path": "answer.txt"}));
        event(
            &session,
            &mut events,
            Some(run_id),
            EventKind::Message(Message::assistant("").with_tool_calls(vec![call.clone()])),
        );
        event(&session, &mut events, Some(run_id), EventKind::ToolCallStarted(call.clone()));
        event(
            &session,
            &mut events,
            Some(run_id),
            EventKind::ToolCallFinished(ToolResult::success(call.id.clone(), "42")),
        );
        event(
            &session,
            &mut events,
            Some(run_id),
            EventKind::Message(Message::tool(call.id, call.name, "42")),
        );

        assert_eq!(
            RecoveryPlan::classify(&session, &events).action,
            RecoveryAction::RetryProviderAttempt { run_id }
        );

        event(&session, &mut events, Some(run_id), EventKind::Message(Message::assistant("done")));
        event(
            &session,
            &mut events,
            Some(run_id),
            EventKind::RunFinished { reason: FinishReason::Completed, usage: Usage::default() },
        );
        assert_eq!(RecoveryPlan::classify(&session, &events).action, RecoveryAction::Resume);
    }

    #[test]
    fn unresolved_approval_is_an_explicit_user_decision() {
        let session = session();
        let (run_id, mut events) = started_run(&session);
        event(
            &session,
            &mut events,
            Some(run_id),
            EventKind::ApprovalRequested {
                call_id: "call-1".into(),
                reason: "writes a workspace file".into(),
            },
        );

        let plan = RecoveryPlan::classify(&session, &events);
        assert_eq!(
            plan.action,
            RecoveryAction::ResolveApprovals {
                run_id,
                approvals: vec![PendingApproval {
                    call_id: "call-1".into(),
                    reason: "writes a workspace file".into(),
                }],
            }
        );
    }

    #[test]
    fn gaps_and_snapshot_ahead_of_log_fail_closed() {
        let mut session = session();
        let (_, mut events) = started_run(&session);
        events.remove(0);
        let plan = RecoveryPlan::classify(&session, &events);
        assert!(matches!(plan.action, RecoveryAction::RequiresUserDecision { .. }));

        let (_, events) = started_run(&session);
        session.next_sequence = 4;
        let plan = RecoveryPlan::classify(&session, &events);
        assert!(matches!(plan.action, RecoveryAction::RequiresUserDecision { .. }));
    }

    #[test]
    fn partial_tool_batch_does_not_guess_which_calls_remain() {
        let session = session();
        let (run_id, mut events) = started_run(&session);
        let first = ToolCall::new("read_file", serde_json::json!({"path": "one"}));
        let second = ToolCall::new("write_file", serde_json::json!({"path": "two"}));
        event(
            &session,
            &mut events,
            Some(run_id),
            EventKind::Message(Message::assistant("").with_tool_calls(vec![first.clone(), second])),
        );
        event(&session, &mut events, Some(run_id), EventKind::ToolCallStarted(first.clone()));
        event(
            &session,
            &mut events,
            Some(run_id),
            EventKind::ToolCallFinished(ToolResult::success(first.id, "one")),
        );

        assert!(matches!(
            RecoveryPlan::classify(&session, &events).action,
            RecoveryAction::RequiresUserDecision { run_id: Some(id), .. } if id == run_id
        ));
    }
}
