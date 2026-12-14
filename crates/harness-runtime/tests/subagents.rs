//! Delegation to sub-agents through the `task` tool.

use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
};

use async_trait::async_trait;
use futures::stream;
use harness_core::{Role, RuntimeConfig, ToolCall, Usage};
use harness_provider::{
    CompletionRequest, ModelProvider, ProviderError, ProviderStream, StopReason, StreamEvent,
    text_response,
};
use harness_runtime::{
    Agent, MemoryStore, PermissionMode, Permissions, SessionStore, TASK_TOOL, builtin_subagents,
};
use harness_tools::{Checkpoint, Workspace, standard_registry};
use serde_json::json;
use tempfile::tempdir;
use tokio_util::sync::CancellationToken;

/// Replays scripted turns in order and records every request.
struct Script {
    turns: Mutex<VecDeque<Vec<StreamEvent>>>,
    requests: Mutex<Vec<CompletionRequest>>,
}

impl Script {
    fn new(turns: impl IntoIterator<Item = Vec<StreamEvent>>) -> Arc<Self> {
        Arc::new(Self {
            turns: Mutex::new(turns.into_iter().collect()),
            requests: Mutex::default(),
        })
    }

    fn requests(&self) -> Vec<CompletionRequest> {
        self.requests.lock().unwrap().clone()
    }
}

#[async_trait]
impl ModelProvider for Script {
    fn id(&self) -> &str {
        "script"
    }

    async fn complete(
        &self,
        request: CompletionRequest,
        _: CancellationToken,
    ) -> Result<ProviderStream, ProviderError> {
        self.requests.lock().unwrap().push(request);
        let events = self.turns.lock().unwrap().pop_front().expect("script ran out of turns");
        Ok(Box::pin(stream::iter(events.into_iter().map(Ok))))
    }
}

fn calls(calls: impl IntoIterator<Item = ToolCall>) -> Vec<StreamEvent> {
    calls
        .into_iter()
        .map(StreamEvent::ToolCall)
        .chain([StreamEvent::Done(StopReason::ToolUse)])
        .collect()
}

fn task(agent: &str, prompt: &str) -> ToolCall {
    ToolCall::new(TASK_TOOL, json!({"description": "do a thing", "prompt": prompt, "agent": agent}))
}

fn usage(input: u64, output: u64) -> Usage {
    Usage { input_tokens: input, output_tokens: output, ..Usage::default() }
}

#[tokio::test]
async fn explore_runs_in_a_fresh_read_only_context_and_reports_back() {
    let temp = tempdir().unwrap();
    std::fs::write(temp.path().join("answer.txt"), "forty-two").unwrap();
    let provider = Script::new([
        calls([task("explore", "What is in answer.txt?")]),
        calls([ToolCall::new("read_file", json!({"path": "answer.txt"}))]),
        text_response("answer.txt contains forty-two (answer.txt:1).", usage(100, 10)),
        text_response("The answer is forty-two.", usage(30, 5)),
    ]);
    let store = Arc::new(MemoryStore::new());
    let agent =
        Agent::new(provider.clone(), store.clone(), standard_registry(), RuntimeConfig::default())
            .with_subagents(builtin_subagents());
    let mut session = agent.create_session(temp.path().to_path_buf()).await.unwrap();

    let report =
        agent.run(&mut session, "find the answer", CancellationToken::new()).await.unwrap();
    assert_eq!(report.response, "The answer is forty-two.");
    assert_eq!(report.usage, usage(130, 15), "sub-agent tokens are charged to the parent run");

    // The parent sees only the report, not the sub-agent's tool traffic.
    let result = &session.messages[2];
    assert_eq!(result.role, Role::Tool);
    assert_eq!(result.text(), "answer.txt contains forty-two (answer.txt:1).");
    assert_eq!(result.metadata["structured"]["agent"], "explore");
    assert_eq!(session.messages.len(), 4);

    let requests = provider.requests();
    let parent_tools: Vec<&str> = requests[0].tools.iter().map(|tool| tool.name.as_str()).collect();
    assert!(parent_tools.contains(&TASK_TOOL));
    assert!(parent_tools.contains(&"write_file"));
    let child = &requests[1];
    let child_tools: Vec<&str> = child.tools.iter().map(|tool| tool.name.as_str()).collect();
    assert!(child_tools.contains(&"read_file"));
    assert!(!child_tools.contains(&"write_file"), "explore is read-only");
    assert!(!child_tools.contains(&TASK_TOOL), "sub-agents cannot delegate further");
    assert!(child.messages[0].text().contains("read-only research sub-agent"));
    assert_eq!(child.messages.len(), 2, "the child starts from a fresh context");
    assert_eq!(child.messages[1].text(), "What is in answer.txt?");

    // The child session is durable and linked to its parent.
    let sessions = store.list().await.unwrap();
    assert_eq!(sessions.len(), 2);
    let child_session =
        store.load(sessions.iter().find(|s| s.id != session.id).unwrap().id).await.unwrap();
    assert_eq!(
        serde_json::to_value(child_session.id).unwrap(),
        result.metadata["structured"]["session_id"]
    );
    assert_eq!(child_session.parent_id, Some(session.id));
    assert_eq!(child_session.title, "↳ explore: do a thing");
}

#[tokio::test]
async fn sub_agent_edits_land_in_the_parent_checkpoint() {
    let temp = tempdir().unwrap();
    let checkpoints = tempdir().unwrap();
    std::fs::write(temp.path().join("file.txt"), "original").unwrap();
    let provider = Script::new([
        calls([task("general", "Rewrite file.txt")]),
        calls([ToolCall::new("write_file", json!({"path": "file.txt", "content": "rewritten"}))]),
        text_response("Rewrote file.txt.", Usage::default()),
        text_response("Done.", Usage::default()),
    ]);
    let agent = Agent::new(
        provider,
        Arc::new(MemoryStore::new()),
        standard_registry(),
        RuntimeConfig::default(),
    )
    .with_checkpoint_root(checkpoints.path())
    .with_subagents(builtin_subagents());
    let mut session = agent.create_session(temp.path().to_path_buf()).await.unwrap();

    let report = agent.run(&mut session, "rewrite", CancellationToken::new()).await.unwrap();
    assert_eq!(std::fs::read_to_string(temp.path().join("file.txt")).unwrap(), "rewritten");
    let restored = Checkpoint::restore(
        checkpoints.path(),
        &Workspace::new(temp.path()).unwrap(),
        report.checkpoint_id.unwrap(),
        false,
    )
    .await
    .unwrap();
    assert_eq!(restored.restored, vec!["file.txt"]);
    assert_eq!(std::fs::read_to_string(temp.path().join("file.txt")).unwrap(), "original");
}

#[tokio::test]
async fn sub_agents_obey_the_parents_permissions() {
    let temp = tempdir().unwrap();
    let provider = Script::new([
        calls([task("general", "Create new.txt")]),
        calls([ToolCall::new("write_file", json!({"path": "new.txt", "content": "x"}))]),
        text_response("I was not permitted to write.", Usage::default()),
        text_response("Could not do it.", Usage::default()),
    ]);
    let agent = Agent::new(
        provider.clone(),
        Arc::new(MemoryStore::new()),
        standard_registry(),
        RuntimeConfig::default(),
    )
    .with_permissions(Permissions::new(PermissionMode::Ask))
    .with_subagents(builtin_subagents());
    let mut session = agent.create_session(temp.path().to_path_buf()).await.unwrap();

    agent.run(&mut session, "go", CancellationToken::new()).await.unwrap();
    assert!(!temp.path().join("new.txt").exists());
    let child_saw = provider.requests()[2].messages.last().unwrap().text();
    assert!(child_saw.contains("Permission denied"), "{child_saw}");
}

#[tokio::test]
async fn sub_agents_obey_permissions_configured_after_delegation_was_enabled() {
    let temp = tempdir().unwrap();
    let provider = Script::new([
        calls([task("general", "Create new.txt")]),
        calls([ToolCall::new("write_file", json!({"path": "new.txt", "content": "x"}))]),
        text_response("I was not permitted to write.", Usage::default()),
        text_response("Could not do it.", Usage::default()),
    ]);
    let agent = Agent::new(
        provider.clone(),
        Arc::new(MemoryStore::new()),
        standard_registry(),
        RuntimeConfig::default(),
    )
    .with_subagents(builtin_subagents())
    .with_permissions(Permissions::new(PermissionMode::Ask));
    let mut session = agent.create_session(temp.path().to_path_buf()).await.unwrap();

    agent.run(&mut session, "go", CancellationToken::new()).await.unwrap();
    assert!(!temp.path().join("new.txt").exists(), "the builder order must not matter");
    let child_saw = provider.requests()[2].messages.last().unwrap().text();
    assert!(child_saw.contains("Permission denied"), "{child_saw}");
}

#[tokio::test]
async fn invalid_delegations_are_reported_to_the_model() {
    let temp = tempdir().unwrap();
    let provider = Script::new([
        calls([
            task("wizard", "do magic"),
            ToolCall::new(TASK_TOOL, json!({"description": "x", "prompt": "  "})),
        ]),
        text_response("ok", Usage::default()),
    ]);
    let agent = Agent::new(
        provider,
        Arc::new(MemoryStore::new()),
        standard_registry(),
        RuntimeConfig::default(),
    )
    .with_subagents(builtin_subagents());
    let mut session = agent.create_session(temp.path().to_path_buf()).await.unwrap();

    agent.run(&mut session, "go", CancellationToken::new()).await.unwrap();
    let unknown = session.messages[2].text();
    assert!(unknown.contains("unknown agent `wizard`"), "{unknown}");
    assert!(unknown.contains("explore, general"), "{unknown}");
    assert!(session.messages[3].text().contains("prompt must not be empty"));
}

#[tokio::test]
async fn a_step_limited_sub_agent_returns_a_flagged_partial_report() {
    let temp = tempdir().unwrap();
    std::fs::write(temp.path().join("a.txt"), "a").unwrap();
    let mut types = builtin_subagents();
    types[0].max_steps = 1;
    let provider = Script::new([
        calls([task("explore", "look around")]),
        vec![
            StreamEvent::TextDelta("Still looking.".into()),
            StreamEvent::ToolCall(ToolCall::new("read_file", json!({"path": "a.txt"}))),
            StreamEvent::Done(StopReason::ToolUse),
        ],
        text_response("Partial.", Usage::default()),
    ]);
    let agent = Agent::new(
        provider,
        Arc::new(MemoryStore::new()),
        standard_registry(),
        RuntimeConfig::default(),
    )
    .with_subagents(types);
    let mut session = agent.create_session(temp.path().to_path_buf()).await.unwrap();

    agent.run(&mut session, "go", CancellationToken::new()).await.unwrap();
    let report = session.messages[2].text();
    assert!(report.starts_with("Still looking."), "{report}");
    assert!(report.contains("hit its step limit"), "{report}");
}

/// An approval handler that can only see the parent session, like a UI dialog.
struct ParentOnly(std::sync::atomic::AtomicUsize);

#[async_trait]
impl harness_runtime::ApprovalHandler for ParentOnly {
    async fn request(
        &self,
        _: harness_runtime::ApprovalRequest,
    ) -> harness_runtime::ApprovalResponse {
        self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        harness_runtime::ApprovalResponse::AllowOnce
    }

    fn serves_subagents(&self) -> bool {
        false
    }
}

#[tokio::test]
async fn a_handler_that_cannot_see_sub_agents_makes_them_fail_closed_instead_of_hanging() {
    let temp = tempdir().unwrap();
    let provider = Script::new([
        calls([task("general", "Create new.txt")]),
        calls([ToolCall::new("write_file", json!({"path": "new.txt", "content": "x"}))]),
        text_response("Approval is needed to write new.txt.", Usage::default()),
        calls([ToolCall::new("write_file", json!({"path": "parent.txt", "content": "y"}))]),
        text_response("Done.", Usage::default()),
    ]);
    let approvals = Arc::new(ParentOnly(std::sync::atomic::AtomicUsize::new(0)));
    let agent = Agent::new(
        provider.clone(),
        Arc::new(MemoryStore::new()),
        standard_registry(),
        RuntimeConfig::default(),
    )
    .with_permissions(Permissions::new(PermissionMode::Ask))
    .with_approval_handler(approvals.clone())
    .with_subagents(builtin_subagents());
    let mut session = agent.create_session(temp.path().to_path_buf()).await.unwrap();

    tokio::time::timeout(
        std::time::Duration::from_secs(10),
        agent.run(&mut session, "go", CancellationToken::new()),
    )
    .await
    .expect("a sub-agent's approval request must never hang the run")
    .unwrap();

    // The sub-agent was refused without the handler being consulted…
    assert!(!temp.path().join("new.txt").exists());
    let refusal = provider.requests()[2].messages.last().unwrap().text();
    assert!(refusal.contains("nobody can approve"), "{refusal}");
    // …while the parent's own call was approved through it as usual.
    assert!(temp.path().join("parent.txt").exists());
    assert_eq!(approvals.0.load(std::sync::atomic::Ordering::SeqCst), 1);
}

/// Signals when it starts and then never finishes on its own.
struct Hold(Arc<tokio::sync::Notify>);

#[async_trait]
impl harness_tools::Tool for Hold {
    fn spec(&self) -> harness_core::ToolSpec {
        harness_core::ToolSpec {
            name: "hold".into(),
            description: "test".into(),
            input_schema: json!({"type": "object"}),
        }
    }

    async fn execute(
        &self,
        _: serde_json::Value,
        _: &harness_tools::ToolContext,
    ) -> Result<harness_tools::ToolOutput, harness_tools::ToolError> {
        self.0.notify_one();
        std::future::pending().await
    }
}

#[tokio::test]
async fn cancelling_the_parent_ends_the_child_run_cleanly_and_keeps_its_usage() {
    let temp = tempdir().unwrap();
    let entered = Arc::new(tokio::sync::Notify::new());
    let mut registry = standard_registry();
    registry.register(Hold(entered.clone())).unwrap();
    let provider = Script::new([
        calls([task("general", "Hold on.")]),
        // The child's first turn costs tokens and then blocks inside a tool.
        vec![
            StreamEvent::ToolCall(ToolCall::new("hold", json!({}))),
            StreamEvent::Usage(usage(100, 10)),
            StreamEvent::Done(StopReason::ToolUse),
        ],
    ]);
    let store = Arc::new(MemoryStore::new());
    let agent = Agent::new(provider, store.clone(), registry, RuntimeConfig::default())
        .with_subagents(builtin_subagents());
    let mut session = agent.create_session(temp.path().to_path_buf()).await.unwrap();
    let cancellation = CancellationToken::new();

    let run = agent.run(&mut session, "delegate", cancellation.clone());
    let cancel = async {
        entered.notified().await;
        cancellation.cancel();
    };
    let (outcome, ()) = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        tokio::join!(run, cancel)
    })
    .await
    .expect("a cancelled delegation must not hang");
    assert!(matches!(outcome, Err(harness_runtime::RuntimeError::Cancelled)));

    let finished = |events: &[harness_core::Event]| {
        events.iter().rev().find_map(|event| match &event.kind {
            harness_core::EventKind::RunFinished { reason, usage } => Some((*reason, *usage)),
            _ => None,
        })
    };
    let cancelled = harness_core::FinishReason::Cancelled;
    let parent_events = store.events(session.id).await.unwrap();
    assert_eq!(
        finished(&parent_events),
        Some((cancelled, usage(100, 10))),
        "tokens the child spent before the cancellation are charged to the parent run"
    );

    let sessions = store.list().await.unwrap();
    let child = store.load(sessions.iter().find(|s| s.id != session.id).unwrap().id).await.unwrap();
    assert_eq!(child.status, harness_core::SessionStatus::Idle, "the child run reached its end");
    let child_events = store.events(child.id).await.unwrap();
    assert_eq!(finished(&child_events), Some((cancelled, usage(100, 10))));
    harness_context::validate_transcript(&child.messages)
        .expect("the child transcript stays resumable");
}

#[tokio::test]
async fn an_abandoned_delegation_stops_its_child_instead_of_leaking_it() {
    use harness_tools::Tool as _;

    let temp = tempdir().unwrap();
    let entered = Arc::new(tokio::sync::Notify::new());
    let mut registry = standard_registry();
    registry.register(Hold(entered.clone())).unwrap();
    let provider = Script::new([calls([ToolCall::new("hold", json!({}))])]);
    let store = Arc::new(MemoryStore::new());
    let template = Agent::new(provider, store.clone(), registry, RuntimeConfig::default());
    let tool = harness_runtime::TaskTool::new(template, builtin_subagents());
    // The token is never cancelled: this is what a tool timeout looks like.
    let context = harness_tools::ToolContext::new(Workspace::new(temp.path()).unwrap());
    let arguments = json!({"description": "wait", "prompt": "Hold on.", "agent": "general"});

    tokio::select! {
        _ = tool.execute(arguments, &context) => panic!("the child never finishes on its own"),
        () = entered.notified() => {}
    }

    // The call is gone; the child notices and records the end of its run.
    let mut status = None;
    for _ in 0..500 {
        let sessions = store.list().await.unwrap();
        status = sessions.first().map(|session| session.status);
        if status == Some(harness_core::SessionStatus::Idle) {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert_eq!(status, Some(harness_core::SessionStatus::Idle));
    let child = store.list().await.unwrap()[0].id;
    assert!(matches!(
        store.events(child).await.unwrap().last().unwrap().kind,
        harness_core::EventKind::RunFinished { reason: harness_core::FinishReason::Cancelled, .. }
    ));
}
