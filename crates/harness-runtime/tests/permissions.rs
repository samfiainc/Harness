//! Permission gating, approval round-trips, and tool-call scheduling.

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use async_trait::async_trait;
use harness_core::{
    EventKind, FinishReason, Role, RuntimeConfig, SessionStatus, ToolCall, ToolKind, ToolSpec,
    Usage,
};
use harness_provider::{ScriptedProvider, StopReason, StreamEvent, text_response};
use harness_runtime::{
    Agent, ApprovalHandler, ApprovalRequest, ApprovalResponse, MemoryStore, PermissionMode,
    Permissions, RuleAction, RuntimeError, SessionStore,
};
use harness_tools::{Tool, ToolContext, ToolError, ToolOutput, ToolRegistry, standard_registry};
use serde_json::{Value, json};
use tempfile::tempdir;
use tokio::sync::Barrier;
use tokio_util::sync::CancellationToken;

fn tool_turn(calls: impl IntoIterator<Item = ToolCall>) -> Vec<StreamEvent> {
    calls
        .into_iter()
        .map(StreamEvent::ToolCall)
        .chain([StreamEvent::Done(StopReason::ToolUse)])
        .collect()
}

fn write_call(path: &str, content: &str) -> ToolCall {
    ToolCall::new("write_file", json!({ "path": path, "content": content }))
}

/// Answers approval requests from a script and records what was asked.
struct ScriptedApprovals {
    responses: Mutex<Vec<ApprovalResponse>>,
    requests: Mutex<Vec<ApprovalRequest>>,
}

impl ScriptedApprovals {
    fn new(responses: impl IntoIterator<Item = ApprovalResponse>) -> Arc<Self> {
        let mut responses: Vec<_> = responses.into_iter().collect();
        responses.reverse();
        Arc::new(Self { responses: Mutex::new(responses), requests: Mutex::default() })
    }

    fn requests(&self) -> Vec<ApprovalRequest> {
        self.requests.lock().unwrap().clone()
    }
}

#[async_trait]
impl ApprovalHandler for ScriptedApprovals {
    async fn request(&self, request: ApprovalRequest) -> ApprovalResponse {
        self.requests.lock().unwrap().push(request);
        self.responses.lock().unwrap().pop().expect("unexpected approval request")
    }
}

#[tokio::test]
async fn ask_mode_without_a_handler_refuses_edits_and_tells_the_model() {
    let temp = tempdir().unwrap();
    let provider = Arc::new(ScriptedProvider::new([
        tool_turn([write_call("a.txt", "hello")]),
        text_response("I could not write the file.", Usage::default()),
    ]));
    let agent = Agent::new(
        provider,
        Arc::new(MemoryStore::new()),
        standard_registry(),
        RuntimeConfig::default(),
    )
    .with_permissions(Permissions::new(PermissionMode::Ask));
    let mut session = agent.create_session(temp.path().to_path_buf()).await.unwrap();

    let report = agent.run(&mut session, "write", CancellationToken::new()).await.unwrap();
    assert_eq!(report.reason, FinishReason::Completed);
    assert!(!temp.path().join("a.txt").exists());
    let denial = session.messages[2].text();
    assert_eq!(session.messages[2].role, Role::Tool);
    assert!(denial.contains("Permission denied"), "{denial}");
    assert!(denial.contains("non-interactive"), "{denial}");
    assert_eq!(session.messages[2].metadata["is_error"], true);
}

#[tokio::test]
async fn approval_round_trip_is_recorded_and_restores_running_status() {
    let temp = tempdir().unwrap();
    let provider = Arc::new(ScriptedProvider::new([
        tool_turn([write_call("a.txt", "hello")]),
        text_response("Written.", Usage::default()),
    ]));
    let approvals = ScriptedApprovals::new([ApprovalResponse::AllowOnce]);
    let store = Arc::new(MemoryStore::new());
    let agent = Agent::new(provider, store.clone(), standard_registry(), RuntimeConfig::default())
        .with_permissions(Permissions::new(PermissionMode::Ask))
        .with_approval_handler(approvals.clone());
    let mut session = agent.create_session(temp.path().to_path_buf()).await.unwrap();

    agent.run(&mut session, "write", CancellationToken::new()).await.unwrap();
    assert_eq!(std::fs::read_to_string(temp.path().join("a.txt")).unwrap(), "hello");
    assert_eq!(session.status, SessionStatus::Idle);

    let requests = approvals.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].kind, ToolKind::Edit);
    assert_eq!(requests[0].subject.as_deref(), Some("a.txt"));

    let kinds: Vec<&'static str> = store
        .events(session.id)
        .await
        .unwrap()
        .iter()
        .filter_map(|event| match &event.kind {
            EventKind::ToolCallStarted(_) => Some("started"),
            EventKind::ApprovalRequested { .. } => Some("requested"),
            EventKind::ApprovalResolved { approved: true, .. } => Some("approved"),
            EventKind::ApprovalResolved { approved: false, .. } => Some("rejected"),
            EventKind::ToolCallFinished(_) => Some("finished"),
            _ => None,
        })
        .collect();
    assert_eq!(kinds, ["started", "requested", "approved", "finished"]);
    assert!(agent.permissions().grants().is_empty(), "allow-once must not persist");
}

#[tokio::test]
async fn allow_always_is_remembered_for_the_session() {
    let temp = tempdir().unwrap();
    let provider = Arc::new(ScriptedProvider::new([
        tool_turn([write_call("a.txt", "1")]),
        tool_turn([write_call("b.txt", "2")]),
        text_response("Done.", Usage::default()),
    ]));
    let approvals = ScriptedApprovals::new([ApprovalResponse::AllowAlways]);
    let agent = Agent::new(
        provider,
        Arc::new(MemoryStore::new()),
        standard_registry(),
        RuntimeConfig::default(),
    )
    .with_permissions(Permissions::new(PermissionMode::Ask))
    .with_approval_handler(approvals.clone());
    let mut session = agent.create_session(temp.path().to_path_buf()).await.unwrap();

    agent.run(&mut session, "write twice", CancellationToken::new()).await.unwrap();
    assert!(temp.path().join("a.txt").exists());
    assert!(temp.path().join("b.txt").exists());
    assert_eq!(approvals.requests().len(), 1, "second edit must not ask again");
}

#[tokio::test]
async fn denial_feedback_reaches_the_model_and_nothing_runs() {
    let temp = tempdir().unwrap();
    let provider = Arc::new(ScriptedProvider::new([
        tool_turn([write_call("a.txt", "x")]),
        text_response("Understood.", Usage::default()),
    ]));
    let approvals = ScriptedApprovals::new([ApprovalResponse::Deny {
        feedback: Some("  put it under notes/ instead ".into()),
    }]);
    let agent = Agent::new(
        provider,
        Arc::new(MemoryStore::new()),
        standard_registry(),
        RuntimeConfig::default(),
    )
    .with_permissions(Permissions::new(PermissionMode::Ask))
    .with_approval_handler(approvals);
    let mut session = agent.create_session(temp.path().to_path_buf()).await.unwrap();

    agent.run(&mut session, "write", CancellationToken::new()).await.unwrap();
    assert!(!temp.path().join("a.txt").exists());
    assert!(session.messages[2].text().ends_with("said: put it under notes/ instead"));
}

#[tokio::test]
async fn plan_mode_allows_reads_and_refuses_edits_without_asking() {
    let temp = tempdir().unwrap();
    std::fs::write(temp.path().join("a.txt"), "original").unwrap();
    let provider = Arc::new(ScriptedProvider::new([
        tool_turn([
            ToolCall::new("read_file", json!({"path": "a.txt"})),
            write_call("a.txt", "changed"),
        ]),
        text_response("Plan: ...", Usage::default()),
    ]));
    let approvals = ScriptedApprovals::new([]);
    let agent = Agent::new(
        provider,
        Arc::new(MemoryStore::new()),
        standard_registry(),
        RuntimeConfig::default(),
    )
    .with_permissions(Permissions::new(PermissionMode::Plan))
    .with_approval_handler(approvals.clone());
    let mut session = agent.create_session(temp.path().to_path_buf()).await.unwrap();

    agent.run(&mut session, "plan", CancellationToken::new()).await.unwrap();
    assert_eq!(std::fs::read_to_string(temp.path().join("a.txt")).unwrap(), "original");
    assert!(session.messages[2].text().contains("original"));
    assert!(session.messages[3].text().contains("plan mode is read-only"));
    assert!(approvals.requests().is_empty());
}

#[tokio::test]
async fn deny_rules_apply_even_in_auto_mode() {
    let temp = tempdir().unwrap();
    let provider = Arc::new(ScriptedProvider::new([
        tool_turn([write_call("secrets.env", "x"), write_call("ok.txt", "y")]),
        text_response("Done.", Usage::default()),
    ]));
    let permissions = Permissions::new(PermissionMode::Auto)
        .with_rules(["write_file(*.env)"], RuleAction::Deny)
        .unwrap();
    let agent = Agent::new(
        provider,
        Arc::new(MemoryStore::new()),
        standard_registry(),
        RuntimeConfig::default(),
    )
    .with_permissions(permissions);
    let mut session = agent.create_session(temp.path().to_path_buf()).await.unwrap();

    agent.run(&mut session, "write", CancellationToken::new()).await.unwrap();
    assert!(!temp.path().join("secrets.env").exists());
    assert!(temp.path().join("ok.txt").exists());
    assert!(session.messages[2].text().contains("denied by rule `write_file(*.env)`"));
}

/// A tool that only finishes once `parties` calls are inside it at once, and
/// tracks the highest concurrency it observed.
struct Rendezvous {
    name: &'static str,
    barrier: Option<Arc<Barrier>>,
    active: Arc<AtomicUsize>,
    peak: Arc<AtomicUsize>,
}

#[async_trait]
impl Tool for Rendezvous {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: self.name.into(),
            description: "test".into(),
            input_schema: json!({"type": "object"}),
        }
    }

    async fn execute(&self, _: Value, _: &ToolContext) -> Result<ToolOutput, ToolError> {
        let active = self.active.fetch_add(1, Ordering::SeqCst) + 1;
        self.peak.fetch_max(active, Ordering::SeqCst);
        match &self.barrier {
            Some(barrier) => {
                barrier.wait().await;
            }
            None => tokio::time::sleep(Duration::from_millis(5)).await,
        }
        self.active.fetch_sub(1, Ordering::SeqCst);
        Ok(ToolOutput::text(self.name))
    }
}

#[tokio::test]
async fn read_only_calls_run_concurrently_and_keep_transcript_order() {
    let temp = tempdir().unwrap();
    let peak = Arc::new(AtomicUsize::new(0));
    let mut registry = ToolRegistry::new();
    registry
        .register(Rendezvous {
            name: "probe",
            barrier: Some(Arc::new(Barrier::new(3))),
            active: Arc::default(),
            peak: peak.clone(),
        })
        .unwrap();
    registry.classify(ToolKind::Read, &["probe"]);
    let calls: Vec<ToolCall> =
        (0..3).map(|index| ToolCall::new("probe", json!({ "index": index }))).collect();
    let ids: Vec<_> = calls.iter().map(|call| call.id.clone()).collect();
    let provider = Arc::new(ScriptedProvider::new([
        tool_turn(calls),
        text_response("Done.", Usage::default()),
    ]));
    let agent =
        Agent::new(provider, Arc::new(MemoryStore::new()), registry, RuntimeConfig::default());
    let mut session = agent.create_session(temp.path().to_path_buf()).await.unwrap();

    // Sequential execution would deadlock on the barrier, so bound the wait.
    tokio::time::timeout(
        Duration::from_secs(10),
        agent.run(&mut session, "probe", CancellationToken::new()),
    )
    .await
    .expect("read-only calls must run concurrently")
    .unwrap();
    assert_eq!(peak.load(Ordering::SeqCst), 3);
    let result_ids: Vec<_> = session
        .messages
        .iter()
        .filter(|message| message.role == Role::Tool)
        .map(|message| message.tool_call_id.clone().unwrap())
        .collect();
    assert_eq!(result_ids, ids);
}

#[tokio::test]
async fn unclassified_and_mutating_calls_never_overlap() {
    let temp = tempdir().unwrap();
    let peak = Arc::new(AtomicUsize::new(0));
    let active = Arc::new(AtomicUsize::new(0));
    let mut registry = ToolRegistry::new();
    for name in ["mutate", "mystery"] {
        registry
            .register(Rendezvous {
                name,
                barrier: None,
                active: active.clone(),
                peak: peak.clone(),
            })
            .unwrap();
    }
    registry.classify(ToolKind::Edit, &["mutate"]);
    let provider = Arc::new(ScriptedProvider::new([
        tool_turn([
            ToolCall::new("mutate", json!({})),
            ToolCall::new("mystery", json!({})),
            ToolCall::new("mutate", json!({})),
            ToolCall::new("mystery", json!({})),
        ]),
        text_response("Done.", Usage::default()),
    ]));
    let agent =
        Agent::new(provider, Arc::new(MemoryStore::new()), registry, RuntimeConfig::default());
    let mut session = agent.create_session(temp.path().to_path_buf()).await.unwrap();

    agent.run(&mut session, "go", CancellationToken::new()).await.unwrap();
    assert_eq!(peak.load(Ordering::SeqCst), 1);
}

/// Cancels the run from inside the first tool call.
struct CancelOnCall(CancellationToken);

#[async_trait]
impl Tool for CancelOnCall {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "trip".into(),
            description: "test".into(),
            input_schema: json!({"type": "object"}),
        }
    }

    async fn execute(&self, _: Value, _: &ToolContext) -> Result<ToolOutput, ToolError> {
        self.0.cancel();
        Ok(ToolOutput::text("tripped"))
    }
}

#[tokio::test]
async fn cancellation_mid_batch_still_records_a_result_for_every_call() {
    let temp = tempdir().unwrap();
    let cancellation = CancellationToken::new();
    let mut registry = ToolRegistry::new();
    registry.register(CancelOnCall(cancellation.clone())).unwrap();
    let calls: Vec<ToolCall> = (0..3).map(|_| ToolCall::new("trip", json!({}))).collect();
    let ids: Vec<_> = calls.iter().map(|call| call.id.clone()).collect();
    let provider = Arc::new(ScriptedProvider::new([tool_turn(calls)]));
    let store = Arc::new(MemoryStore::new());
    let agent = Agent::new(provider, store.clone(), registry, RuntimeConfig::default());
    let mut session = agent.create_session(temp.path().to_path_buf()).await.unwrap();

    let error = agent.run(&mut session, "go", cancellation).await.unwrap_err();
    assert!(matches!(error, RuntimeError::Cancelled));
    let results: Vec<_> =
        session.messages.iter().filter(|message| message.role == Role::Tool).collect();
    assert_eq!(
        results.iter().map(|message| message.tool_call_id.clone().unwrap()).collect::<Vec<_>>(),
        ids,
        "a resumed session needs one result per tool call"
    );
    assert!(results[1].text().contains("Cancelled by the user"));
    assert!(results[2].text().contains("Cancelled by the user"));
    assert_eq!(session.status, SessionStatus::Idle);
    assert_eq!(store.load(session.id).await.unwrap(), session);
}

#[tokio::test]
async fn unknown_tools_are_reported_as_unknown_rather_than_unapproved() {
    let temp = tempdir().unwrap();
    let provider = Arc::new(ScriptedProvider::new([
        tool_turn([ToolCall::new("no_such_tool", json!({}))]),
        text_response("ok", Usage::default()),
    ]));
    let approvals = ScriptedApprovals::new([]);
    let agent = Agent::new(
        provider,
        Arc::new(MemoryStore::new()),
        standard_registry(),
        RuntimeConfig::default(),
    )
    .with_permissions(Permissions::new(PermissionMode::Ask))
    .with_approval_handler(approvals.clone());
    let mut session = agent.create_session(temp.path().to_path_buf()).await.unwrap();

    agent.run(&mut session, "go", CancellationToken::new()).await.unwrap();
    assert!(session.messages[2].text().contains("unknown tool: no_such_tool"));
    assert!(approvals.requests().is_empty(), "nobody should be asked about a tool that cannot run");
}

#[tokio::test]
async fn unparseable_tool_arguments_are_explained_instead_of_executed() {
    let temp = tempdir().unwrap();
    let marker = json!({
        harness_provider::INVALID_TOOL_ARGUMENTS_KEY: {"error": "unexpected end of input"}
    });
    assert!(harness_provider::invalid_tool_arguments(&marker).is_some());
    let provider = Arc::new(ScriptedProvider::new([
        tool_turn([
            ToolCall::new("write_file", marker.clone()),
            ToolCall::new("read_file", marker),
        ]),
        text_response("Retrying.", Usage::default()),
    ]));
    let agent = Agent::new(
        provider,
        Arc::new(MemoryStore::new()),
        standard_registry(),
        RuntimeConfig::default(),
    );
    let mut session = agent.create_session(temp.path().to_path_buf()).await.unwrap();

    agent.run(&mut session, "go", CancellationToken::new()).await.unwrap();
    for index in [2, 3] {
        let result = session.messages[index].text();
        assert!(result.contains("not a valid JSON object"), "{result}");
        assert!(result.contains("unexpected end of input"), "{result}");
        assert_eq!(session.messages[index].metadata["is_error"], true);
    }
}
