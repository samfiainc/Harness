//! Lifecycle hooks: user-defined checks that run around the agent's actions.
//!
//! The runtime only defines the seam. A frontend implements [`RunHooks`] (for
//! example by running the shell commands configured in a hooks file) and hands
//! it to [`Agent::with_hooks`](crate::Agent::with_hooks). Every method has a
//! default that does nothing, so implementations override only what they use.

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
