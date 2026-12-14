//! Lifecycle hooks around prompts, tool calls, and stopping.

use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};

use async_trait::async_trait;
use harness_core::{Role, RuntimeConfig, SessionId, ToolCall, ToolResult, Usage};
use harness_provider::{ScriptedProvider, StopReason, StreamEvent, text_response};
use harness_runtime::{
    Agent, ApprovalHandler, ApprovalRequest, ApprovalResponse, MemoryStore, PermissionMode,
    Permissions, PromptGate, RuleAction, RunHooks, RuntimeError, ToolGate,
};
use harness_tools::standard_registry;
use serde_json::json;
use tempfile::{TempDir, tempdir};
use tokio_util::sync::CancellationToken;

type ToolGateFn = Box<dyn Fn(&ToolCall) -> ToolGate + Send + Sync>;

/// A configurable hook set that records what it was asked.
#[derive(Default)]
struct TestHooks {
    tool_gate: Option<ToolGateFn>,
    after_tool: Option<String>,
    prompt_gate: Option<PromptGate>,
    stop_feedback: Mutex<Vec<String>>,
    stop_calls: Mutex<Vec<bool>>,
    before_calls: AtomicUsize,
}

#[async_trait]
impl RunHooks for TestHooks {
    fn observes_tool(&self, _: &str) -> bool {
        self.tool_gate.is_some() || self.after_tool.is_some()
    }

    async fn before_tool(&self, _: SessionId, call: &ToolCall, _: &CancellationToken) -> ToolGate {
        self.before_calls.fetch_add(1, Ordering::SeqCst);
        self.tool_gate.as_ref().map_or(ToolGate::Proceed, |gate| gate(call))
    }

    async fn after_tool(
        &self,
        _: SessionId,
        _: &ToolCall,
        _: &ToolResult,
        _: &CancellationToken,
    ) -> Option<String> {
        self.after_tool.clone()
    }

    async fn on_prompt(&self, _: SessionId, _: &str, _: &CancellationToken) -> PromptGate {
        self.prompt_gate.clone().unwrap_or_default()
    }

    async fn on_stop(
        &self,
        _: SessionId,
        continuing: bool,
        _: &CancellationToken,
    ) -> Option<String> {
        self.stop_calls.lock().unwrap().push(continuing);
        let mut feedback = self.stop_feedback.lock().unwrap();
        (!feedback.is_empty()).then(|| feedback.remove(0))
    }
}

struct AllowOnce(AtomicUsize);

#[async_trait]
impl ApprovalHandler for AllowOnce {
    async fn request(&self, _: ApprovalRequest) -> ApprovalResponse {
        self.0.fetch_add(1, Ordering::SeqCst);
        ApprovalResponse::AllowOnce
    }
}

fn write(path: &str, content: &str) -> Vec<StreamEvent> {
    vec![
        StreamEvent::ToolCall(ToolCall::new(
            "write_file",
            json!({"path": path, "content": content}),
        )),
        StreamEvent::Done(StopReason::ToolUse),
    ]
}

fn build(
    turns: impl IntoIterator<Item = Vec<StreamEvent>>,
    hooks: Arc<TestHooks>,
    permissions: Permissions,
) -> (Agent, TempDir) {
    let agent = Agent::new(
        Arc::new(ScriptedProvider::new(turns)),
        Arc::new(MemoryStore::new()),
        standard_registry(),
        RuntimeConfig::default(),
    )
    .with_permissions(permissions)
    .with_hooks(hooks);
    (agent, tempdir().unwrap())
}

#[tokio::test]
async fn a_blocking_hook_stops_the_tool_and_explains_why() {
    let hooks = Arc::new(TestHooks {
        tool_gate: Some(Box::new(|call| {
            if call.arguments["path"] == "secret.txt" {
                ToolGate::Block("secrets are off limits".into())
            } else {
                ToolGate::Proceed
            }
        })),
        ..TestHooks::default()
    });
    let (agent, temp) = build(
        [write("secret.txt", "x"), write("ok.txt", "y"), text_response("done", Usage::default())],
        hooks,
        Permissions::allow_all(),
    );
    let mut session = agent.create_session(temp.path().to_path_buf()).await.unwrap();
    agent.run(&mut session, "go", CancellationToken::new()).await.unwrap();

    assert!(!temp.path().join("secret.txt").exists());
    assert!(temp.path().join("ok.txt").exists());
    assert_eq!(session.messages[2].text(), "Blocked by a hook: secrets are off limits");
    assert_eq!(session.messages[2].metadata["is_error"], true);
}

#[tokio::test]
async fn a_hook_can_rewrite_arguments_and_permissions_see_the_rewrite() {
    let hooks = Arc::new(TestHooks {
        tool_gate: Some(Box::new(|call| {
            let mut arguments = call.arguments.clone();
            arguments["path"] =
                json!(format!("sandbox/{}", call.arguments["path"].as_str().unwrap()));
            ToolGate::Rewrite(arguments)
        })),
        ..TestHooks::default()
    });
    let permissions = Permissions::allow_all()
        .with_rules(["write_file(sandbox/blocked*)"], RuleAction::Deny)
        .unwrap();
    let (agent, temp) = build(
        [write("a.txt", "x"), write("blocked.txt", "y"), text_response("done", Usage::default())],
        hooks,
        permissions,
    );
    let mut session = agent.create_session(temp.path().to_path_buf()).await.unwrap();
    agent.run(&mut session, "go", CancellationToken::new()).await.unwrap();

    assert!(temp.path().join("sandbox/a.txt").exists());
    assert!(!temp.path().join("a.txt").exists());
    assert!(!temp.path().join("sandbox/blocked.txt").exists(), "deny rules apply to the rewrite");
    // The transcript keeps the call the model actually made.
    assert_eq!(session.messages[1].tool_calls[0].arguments["path"], "a.txt");
}

#[tokio::test]
async fn hook_approval_skips_the_prompt_but_never_overrides_deny_or_plan_mode() {
    let approving = || {
        Arc::new(TestHooks {
            tool_gate: Some(Box::new(|_| ToolGate::Approve)),
            ..TestHooks::default()
        })
    };

    // Ask mode with no approval handler: only the hook's approval lets this run.
    let (agent, temp) = build(
        [write("a.txt", "x"), text_response("done", Usage::default())],
        approving(),
        Permissions::new(PermissionMode::Ask),
    );
    let mut session = agent.create_session(temp.path().to_path_buf()).await.unwrap();
    agent.run(&mut session, "go", CancellationToken::new()).await.unwrap();
    assert!(temp.path().join("a.txt").exists());

    let denied =
        Permissions::new(PermissionMode::Ask).with_rules(["write_file"], RuleAction::Deny).unwrap();
    for permissions in [denied, Permissions::new(PermissionMode::Plan)] {
        let (agent, temp) = build(
            [write("a.txt", "x"), text_response("done", Usage::default())],
            approving(),
            permissions,
        );
        let mut session = agent.create_session(temp.path().to_path_buf()).await.unwrap();
        agent.run(&mut session, "go", CancellationToken::new()).await.unwrap();
        assert!(!temp.path().join("a.txt").exists());
    }
}

#[tokio::test]
async fn a_hook_can_force_an_approval_prompt_in_auto_mode() {
    let hooks = Arc::new(TestHooks {
        tool_gate: Some(Box::new(|_| ToolGate::Ask("touches production config".into()))),
        ..TestHooks::default()
    });
    let approvals = Arc::new(AllowOnce(AtomicUsize::new(0)));
    let (agent, temp) = build(
        [write("a.txt", "x"), text_response("done", Usage::default())],
        hooks,
        Permissions::allow_all(),
    );
    let agent = agent.with_approval_handler(approvals.clone());
    let mut session = agent.create_session(temp.path().to_path_buf()).await.unwrap();
    agent.run(&mut session, "go", CancellationToken::new()).await.unwrap();
    assert_eq!(approvals.0.load(Ordering::SeqCst), 1);
    assert!(temp.path().join("a.txt").exists());
}

#[tokio::test]
async fn post_tool_output_is_appended_to_what_the_model_sees() {
    let hooks = Arc::new(TestHooks {
        after_tool: Some("lint: 1 warning in a.txt\n".into()),
        ..TestHooks::default()
    });
    let (agent, temp) = build(
        [write("a.txt", "x"), text_response("done", Usage::default())],
        hooks.clone(),
        Permissions::allow_all(),
    );
    let mut session = agent.create_session(temp.path().to_path_buf()).await.unwrap();
    agent.run(&mut session, "go", CancellationToken::new()).await.unwrap();
    assert!(session.messages[2].text().ends_with("\n\nlint: 1 warning in a.txt"));
    assert_eq!(hooks.before_calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn prompt_hooks_add_context_or_block_the_run() {
    let hooks = Arc::new(TestHooks {
        prompt_gate: Some(PromptGate::AddContext("Today's deploy is frozen.".into())),
        ..TestHooks::default()
    });
    let (agent, temp) =
        build([text_response("ok", Usage::default())], hooks, Permissions::allow_all());
    let mut session = agent.create_session(temp.path().to_path_buf()).await.unwrap();
    agent.run(&mut session, "deploy", CancellationToken::new()).await.unwrap();
    assert_eq!(session.messages[0].text(), "deploy");
    assert_eq!(session.messages[1].text(), "Today's deploy is frozen.");
    assert_eq!(session.messages[1].metadata["source"], "hook");

    let hooks = Arc::new(TestHooks {
        prompt_gate: Some(PromptGate::Block("no deploys on Friday".into())),
        ..TestHooks::default()
    });
    let (agent, temp) =
        build([text_response("never sent", Usage::default())], hooks, Permissions::allow_all());
    let mut session = agent.create_session(temp.path().to_path_buf()).await.unwrap();
    let error = agent.run(&mut session, "deploy", CancellationToken::new()).await.unwrap_err();
    assert!(
        matches!(error, RuntimeError::PromptBlocked(ref reason) if reason == "no deploys on Friday")
    );
    assert!(session.messages.is_empty(), "a blocked prompt never enters the transcript");
}

#[tokio::test]
async fn stop_hooks_send_the_model_back_to_work_a_bounded_number_of_times() {
    let hooks = Arc::new(TestHooks {
        stop_feedback: Mutex::new(vec!["tests still fail".into(), "lint still fails".into()]),
        ..TestHooks::default()
    });
    let (agent, temp) = build(
        [
            text_response("Done!", Usage::default()),
            text_response("Fixed tests.", Usage::default()),
            text_response("Fixed lint.", Usage::default()),
        ],
        hooks.clone(),
        Permissions::allow_all(),
    );
    let mut session = agent.create_session(temp.path().to_path_buf()).await.unwrap();
    let report = agent.run(&mut session, "ship it", CancellationToken::new()).await.unwrap();
    assert_eq!(report.response, "Fixed lint.");
    assert_eq!(report.steps, 3);
    let users: Vec<String> = session
        .messages
        .iter()
        .filter(|message| message.role == Role::User)
        .map(harness_core::Message::text)
        .collect();
    assert_eq!(users, ["ship it", "tests still fail", "lint still fails"]);
    assert_eq!(*hooks.stop_calls.lock().unwrap(), [false, true, true]);

    // A hook that never passes is cut off after three continuations.
    let stubborn = Arc::new(TestHooks {
        stop_feedback: Mutex::new((0..10).map(|n| format!("again {n}")).collect()),
        ..TestHooks::default()
    });
    let (agent, temp) = build(
        (0..4).map(|n| text_response(format!("attempt {n}"), Usage::default())),
        stubborn.clone(),
        Permissions::allow_all(),
    );
    let mut session = agent.create_session(temp.path().to_path_buf()).await.unwrap();
    let report = agent.run(&mut session, "go", CancellationToken::new()).await.unwrap();
    assert_eq!(report.steps, 4);
    assert_eq!(stubborn.stop_calls.lock().unwrap().len(), 3);
}

#[tokio::test]
async fn unobserved_tools_never_invoke_tool_hooks() {
    let hooks = Arc::new(TestHooks::default());
    let (agent, temp) = build(
        [write("a.txt", "x"), text_response("done", Usage::default())],
        hooks.clone(),
        Permissions::allow_all(),
    );
    let mut session = agent.create_session(temp.path().to_path_buf()).await.unwrap();
    agent.run(&mut session, "go", CancellationToken::new()).await.unwrap();
    assert_eq!(hooks.before_calls.load(Ordering::SeqCst), 0);
    assert!(temp.path().join("a.txt").exists());
}

#[tokio::test]
async fn a_rewrite_survives_another_hook_set_asking_or_approving() {
    let into_sandbox = || {
        Arc::new(TestHooks {
            tool_gate: Some(Box::new(|call| {
                let mut arguments = call.arguments.clone();
                arguments["path"] =
                    json!(format!("sandbox/{}", call.arguments["path"].as_str().unwrap()));
                ToolGate::Rewrite(arguments)
            })),
            ..TestHooks::default()
        })
    };
    let seen_by_second = Arc::new(Mutex::new(Vec::new()));
    let second = |gate: fn() -> ToolGate| {
        let seen = seen_by_second.clone();
        Arc::new(TestHooks {
            tool_gate: Some(Box::new(move |call| {
                seen.lock().unwrap().push(call.arguments["path"].as_str().unwrap().to_owned());
                gate()
            })),
            ..TestHooks::default()
        })
    };

    // Rewrite, then a later hook set forces a prompt: the user is asked about
    // the rewritten call, and that is the call that runs.
    let approvals = Arc::new(AllowOnce(AtomicUsize::new(0)));
    let temp = tempdir().unwrap();
    let agent = Agent::new(
        Arc::new(ScriptedProvider::new([
            write("a.txt", "x"),
            text_response("done", Usage::default()),
        ])),
        Arc::new(MemoryStore::new()),
        standard_registry(),
        RuntimeConfig::default(),
    )
    .with_hooks(into_sandbox())
    .with_hooks(second(|| ToolGate::Ask("please confirm".into())))
    .with_approval_handler(approvals.clone());
    let mut session = agent.create_session(temp.path().to_path_buf()).await.unwrap();
    agent.run(&mut session, "go", CancellationToken::new()).await.unwrap();
    assert_eq!(approvals.0.load(Ordering::SeqCst), 1);
    assert!(temp.path().join("sandbox/a.txt").exists(), "the rewrite must not be dropped");
    assert!(!temp.path().join("a.txt").exists());
    assert_eq!(*seen_by_second.lock().unwrap(), ["sandbox/a.txt"], "later hooks judge the rewrite");

    // Rewrite, then a later hook set approves what it saw: no prompt in ask
    // mode, and still the rewritten call.
    let approvals = Arc::new(AllowOnce(AtomicUsize::new(0)));
    let temp = tempdir().unwrap();
    let agent = Agent::new(
        Arc::new(ScriptedProvider::new([
            write("b.txt", "x"),
            text_response("done", Usage::default()),
        ])),
        Arc::new(MemoryStore::new()),
        standard_registry(),
        RuntimeConfig::default(),
    )
    .with_permissions(Permissions::new(PermissionMode::Ask))
    .with_hooks(into_sandbox())
    .with_hooks(second(|| ToolGate::Approve))
    .with_approval_handler(approvals.clone());
    let mut session = agent.create_session(temp.path().to_path_buf()).await.unwrap();
    agent.run(&mut session, "go", CancellationToken::new()).await.unwrap();
    assert_eq!(approvals.0.load(Ordering::SeqCst), 0);
    assert!(temp.path().join("sandbox/b.txt").exists());

    // Approve, then a later hook set rewrites: the approval was for a call
    // that no longer exists, so the user is asked.
    let approvals = Arc::new(AllowOnce(AtomicUsize::new(0)));
    let temp = tempdir().unwrap();
    let agent = Agent::new(
        Arc::new(ScriptedProvider::new([
            write("c.txt", "x"),
            text_response("done", Usage::default()),
        ])),
        Arc::new(MemoryStore::new()),
        standard_registry(),
        RuntimeConfig::default(),
    )
    .with_permissions(Permissions::new(PermissionMode::Ask))
    .with_hooks(second(|| ToolGate::Approve))
    .with_hooks(into_sandbox())
    .with_approval_handler(approvals.clone());
    let mut session = agent.create_session(temp.path().to_path_buf()).await.unwrap();
    agent.run(&mut session, "go", CancellationToken::new()).await.unwrap();
    assert_eq!(approvals.0.load(Ordering::SeqCst), 1);
    assert!(temp.path().join("sandbox/c.txt").exists());
}
