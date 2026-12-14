//! Lifecycle hooks: user-defined checks that run around the agent's actions.
//!
//! The runtime only defines the seam. A frontend implements [`RunHooks`] (for
//! example by running the shell commands configured in a hooks file) and hands
//! it to [`Agent::with_hooks`](crate::Agent::with_hooks). Every method has a
//! default that does nothing, so implementations override only what they use.

use std::sync::Arc;

use async_trait::async_trait;
use harness_core::{SessionId, ToolCall, ToolResult};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

/// What a hook decided about a tool call that is about to run.
#[derive(Clone, Debug, Default, PartialEq)]
pub enum ToolGate {
    /// No opinion: the normal permission rules decide.
    #[default]
    Proceed,
    /// Run the tool with these arguments instead; permissions are evaluated
    /// against the rewritten call.
    Rewrite(Value),
    /// Skip the approval prompt. Explicit `deny` rules and plan mode still win.
    Approve,
    /// Require the user's approval even if the rules would allow the call.
    Ask(String),
    /// Do not run the tool; the reason is shown to the model.
    Block(String),
}

/// What a hook decided about a prompt the user submitted.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub enum PromptGate {
    /// Send the prompt, optionally followed by extra context for the model.
    #[default]
    Proceed,
    /// Send the prompt together with this additional context.
    AddContext(String),
    /// Reject the prompt; the reason is reported to the user.
    Block(String),
}

/// Checks that run at fixed points of a run.
#[async_trait]
pub trait RunHooks: Send + Sync + 'static {
    /// Whether [`before_tool`](Self::before_tool) or
    /// [`after_tool`](Self::after_tool) do anything for `tool`. Tools nobody
    /// observes keep their fast path, including concurrent execution.
    fn observes_tool(&self, _tool: &str) -> bool {
        false
    }

    /// Called before a tool runs (and before any approval prompt).
    async fn before_tool(
        &self,
        _session: SessionId,
        _call: &ToolCall,
        _cancellation: &CancellationToken,
    ) -> ToolGate {
        ToolGate::Proceed
    }

    /// Called after a tool ran. Returned text is appended to what the model
    /// sees as the tool's result (lint output, a reminder, a warning).
    async fn after_tool(
        &self,
        _session: SessionId,
        _call: &ToolCall,
        _result: &ToolResult,
        _cancellation: &CancellationToken,
    ) -> Option<String> {
        None
    }

    /// Called when the user submits a prompt, before the model sees it.
    async fn on_prompt(
        &self,
        _session: SessionId,
        _prompt: &str,
        _cancellation: &CancellationToken,
    ) -> PromptGate {
        PromptGate::Proceed
    }

    /// Called when the model is about to finish. Returning feedback makes the
    /// run continue with that text as the next user message (for example
    /// "the tests still fail"). `continuing` is true when the run is already
    /// continuing because of earlier feedback, so hooks can avoid loops.
    async fn on_stop(
        &self,
        _session: SessionId,
        _continuing: bool,
        _cancellation: &CancellationToken,
    ) -> Option<String> {
        None
    }
}

/// Several hook sets acting as one, consulted in the order they were added.
pub(crate) struct ChainedHooks(pub Vec<Arc<dyn RunHooks>>);

/// Everything a chain of hook sets decided about one tool call.
///
/// A single [`ToolGate`] cannot say "run it with these arguments *and* ask
/// first", which is exactly what two hook sets can decide between them.
#[derive(Debug, Default, PartialEq)]
pub(crate) struct GateDecision {
    /// Do not run the tool; nothing else matters.
    pub block: Option<String>,
    /// Run the tool with these arguments instead.
    pub rewritten: Option<Value>,
    /// Ask the user first, for this reason.
    pub ask: Option<String>,
    /// Skip the approval prompt (unless something asks).
    pub approved: bool,
}

impl ChainedHooks {
    /// Consult every hook set that observes the tool, in order.
    ///
    /// Each hook set judges the call as the ones before it left it, so a
    /// rewrite is what later hooks check, ask about, or rewrite further. A
    /// block ends the consultation. The first request to ask supplies the
    /// reason. An approval covers the call the approving hook saw: a later
    /// rewrite voids it.
    pub(crate) async fn gate(
        &self,
        session: SessionId,
        call: &ToolCall,
        cancellation: &CancellationToken,
    ) -> GateDecision {
        let mut decision = GateDecision::default();
        let mut current = call.clone();
        for hooks in self.0.iter().filter(|hooks| hooks.observes_tool(&call.name)) {
            match hooks.before_tool(session, &current, cancellation).await {
                ToolGate::Proceed => {}
                ToolGate::Approve => decision.approved = true,
                ToolGate::Rewrite(arguments) => {
                    current.arguments.clone_from(&arguments);
                    decision.rewritten = Some(arguments);
                    decision.approved = false;
                }
                ToolGate::Ask(reason) => {
                    decision.ask.get_or_insert(reason);
                }
                ToolGate::Block(reason) => {
                    decision.block = Some(reason);
                    break;
                }
            }
        }
        decision
    }
}

#[async_trait]
impl RunHooks for ChainedHooks {
    fn observes_tool(&self, tool: &str) -> bool {
        self.0.iter().any(|hooks| hooks.observes_tool(tool))
    }

    /// The chain's decision as a single gate. This cannot carry a rewrite
    /// together with a request to ask; the agent uses [`ChainedHooks::gate`].
    async fn before_tool(
        &self,
        session: SessionId,
        call: &ToolCall,
        cancellation: &CancellationToken,
    ) -> ToolGate {
        let decision = self.gate(session, call, cancellation).await;
        if let Some(reason) = decision.block {
            ToolGate::Block(reason)
        } else if let Some(reason) = decision.ask {
            ToolGate::Ask(reason)
        } else if let Some(arguments) = decision.rewritten {
            ToolGate::Rewrite(arguments)
        } else if decision.approved {
            ToolGate::Approve
        } else {
            ToolGate::Proceed
        }
    }

    async fn after_tool(
        &self,
        session: SessionId,
        call: &ToolCall,
        result: &ToolResult,
        cancellation: &CancellationToken,
    ) -> Option<String> {
        let mut notes = Vec::new();
        for hooks in self.0.iter().filter(|hooks| hooks.observes_tool(&call.name)) {
            if let Some(note) = hooks.after_tool(session, call, result, cancellation).await
                && !note.trim().is_empty()
            {
                notes.push(note.trim_end().to_owned());
            }
        }
        (!notes.is_empty()).then(|| notes.join("\n\n"))
    }

    async fn on_prompt(
        &self,
        session: SessionId,
        prompt: &str,
        cancellation: &CancellationToken,
    ) -> PromptGate {
        let mut context = Vec::new();
        for hooks in &self.0 {
            match hooks.on_prompt(session, prompt, cancellation).await {
                PromptGate::Proceed => {}
                PromptGate::AddContext(text) => context.push(text),
                blocked @ PromptGate::Block(_) => return blocked,
            }
        }
        if context.is_empty() {
            PromptGate::Proceed
        } else {
            PromptGate::AddContext(context.join("\n\n"))
        }
    }

    async fn on_stop(
        &self,
        session: SessionId,
        continuing: bool,
        cancellation: &CancellationToken,
    ) -> Option<String> {
        for hooks in &self.0 {
            // The agent ignores blank feedback, so it must not end the search.
            if let Some(feedback) = hooks.on_stop(session, continuing, cancellation).await
                && !feedback.trim().is_empty()
            {
                return Some(feedback);
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    struct Fixed {
        tool: &'static str,
        gate: ToolGate,
        note: Option<&'static str>,
        prompt: PromptGate,
        stop: Option<&'static str>,
    }

    impl Fixed {
        fn gate(tool: &'static str, gate: ToolGate) -> Arc<dyn RunHooks> {
            Arc::new(Self { tool, gate, note: None, prompt: PromptGate::Proceed, stop: None })
        }
    }

    #[async_trait]
    impl RunHooks for Fixed {
        fn observes_tool(&self, tool: &str) -> bool {
            tool == self.tool
        }

        async fn before_tool(&self, _: SessionId, _: &ToolCall, _: &CancellationToken) -> ToolGate {
            self.gate.clone()
        }

        async fn after_tool(
            &self,
            _: SessionId,
            _: &ToolCall,
            _: &ToolResult,
            _: &CancellationToken,
        ) -> Option<String> {
            self.note.map(str::to_owned)
        }

        async fn on_prompt(&self, _: SessionId, _: &str, _: &CancellationToken) -> PromptGate {
            self.prompt.clone()
        }

        async fn on_stop(&self, _: SessionId, _: bool, _: &CancellationToken) -> Option<String> {
            self.stop.map(str::to_owned)
        }
    }

    #[tokio::test]
    async fn the_strongest_gate_wins_and_unobserving_hooks_are_skipped() {
        let session = SessionId::new();
        let cancellation = CancellationToken::new();
        let call = ToolCall::new("edit", json!({}));
        let chain = ChainedHooks(vec![
            Fixed::gate("edit", ToolGate::Approve),
            Fixed::gate("other", ToolGate::Block("never consulted".into())),
            Fixed::gate("edit", ToolGate::Ask("check this".into())),
            Fixed::gate("edit", ToolGate::Approve),
        ]);
        assert!(chain.observes_tool("edit"));
        assert!(chain.observes_tool("other"));
        assert!(!chain.observes_tool("read"));
        assert_eq!(
            chain.before_tool(session, &call, &cancellation).await,
            ToolGate::Ask("check this".into())
        );

        let blocked = ChainedHooks(vec![
            Fixed::gate("edit", ToolGate::Approve),
            Fixed::gate("edit", ToolGate::Block("no".into())),
        ]);
        assert_eq!(
            blocked.before_tool(session, &call, &cancellation).await,
            ToolGate::Block("no".into())
        );
    }

    #[tokio::test]
    async fn blank_stop_feedback_does_not_hide_a_later_hooks_feedback() {
        let hook = |stop| -> Arc<dyn RunHooks> {
            Arc::new(Fixed {
                tool: "edit",
                gate: ToolGate::Proceed,
                note: None,
                prompt: PromptGate::Proceed,
                stop,
            })
        };
        let chain = ChainedHooks(vec![hook(Some("  \n")), hook(Some("tests fail")), hook(None)]);
        let feedback = chain.on_stop(SessionId::new(), false, &CancellationToken::new()).await;
        assert_eq!(feedback.as_deref(), Some("tests fail"));
    }

    #[tokio::test]
    async fn gates_combine_instead_of_displacing_each_other() {
        let session = SessionId::new();
        let cancellation = CancellationToken::new();
        let call = ToolCall::new("edit", json!({"path": "a"}));
        let rewrite = |path: &str| Fixed::gate("edit", ToolGate::Rewrite(json!({ "path": path })));
        let ask = |why: &str| Fixed::gate("edit", ToolGate::Ask(why.into()));
        let approve = || Fixed::gate("edit", ToolGate::Approve);

        let chain = ChainedHooks(vec![ask("first"), rewrite("b"), ask("second"), rewrite("c")]);
        assert_eq!(
            chain.gate(session, &call, &cancellation).await,
            GateDecision {
                rewritten: Some(json!({"path": "c"})),
                ask: Some("first".into()),
                ..GateDecision::default()
            }
        );
        let approved_after = ChainedHooks(vec![rewrite("b"), approve()]);
        assert!(approved_after.gate(session, &call, &cancellation).await.approved);
        let approved_before = ChainedHooks(vec![approve(), rewrite("b")]);
        assert!(!approved_before.gate(session, &call, &cancellation).await.approved);
        let blocked = ChainedHooks(vec![
            rewrite("b"),
            Fixed::gate("edit", ToolGate::Block("no".into())),
            ask("never consulted"),
        ]);
        let decision = blocked.gate(session, &call, &cancellation).await;
        assert_eq!(decision.block.as_deref(), Some("no"));
        assert_eq!(decision.ask, None);
    }

    #[tokio::test]
    async fn notes_and_prompt_context_accumulate_and_the_first_stop_feedback_wins() {
        let session = SessionId::new();
        let cancellation = CancellationToken::new();
        let call = ToolCall::new("edit", json!({}));
        let result = ToolResult::success(call.id.clone(), "ok");
        let hook = |note, prompt, stop| -> Arc<dyn RunHooks> {
            Arc::new(Fixed { tool: "edit", gate: ToolGate::Proceed, note, prompt, stop })
        };
        let chain = ChainedHooks(vec![
            hook(Some("lint: clean\n"), PromptGate::AddContext("a".into()), None),
            hook(None, PromptGate::Proceed, Some("tests fail")),
            hook(Some("types: 1 error"), PromptGate::AddContext("b".into()), Some("ignored")),
        ]);
        assert_eq!(
            chain.after_tool(session, &call, &result, &cancellation).await.as_deref(),
            Some("lint: clean\n\ntypes: 1 error")
        );
        assert_eq!(
            chain.on_prompt(session, "hi", &cancellation).await,
            PromptGate::AddContext("a\n\nb".into())
        );
        assert_eq!(
            chain.on_stop(session, false, &cancellation).await.as_deref(),
            Some("tests fail")
        );

        let blocking = ChainedHooks(vec![
            hook(None, PromptGate::AddContext("a".into()), None),
            hook(None, PromptGate::Block("stop".into()), None),
        ]);
        assert_eq!(
            blocking.on_prompt(session, "hi", &cancellation).await,
            PromptGate::Block("stop".into())
        );
    }
}
