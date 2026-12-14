//! The seam between the runner and whatever is being evaluated.
//!
//! This crate does not depend on the agent runtime. The runner prepares a
//! workspace and asks an [`AgentFactory`] for an [`EvalAgent`] bound to it;
//! the agent executes one prompt and reports what happened. An integrator
//! implements these two traits around `harness_runtime::Agent` (in process)
//! or uses [`crate::ProcessAgent`] to drive a binary.

use std::{path::Path, sync::Arc, time::Duration};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio_util::sync::CancellationToken;

use crate::TaskSpec;

/// Token counts for one attempt, as reported by the agent.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TokenUsage {
    #[serde(default)]
    pub input_tokens: u64,
    #[serde(default)]
    pub output_tokens: u64,
    #[serde(default)]
    pub cache_read_tokens: u64,
    #[serde(default)]
    pub cache_write_tokens: u64,
}

impl TokenUsage {
    /// Input plus output tokens.
    #[must_use]
    pub const fn total(self) -> u64 {
        self.input_tokens.saturating_add(self.output_tokens)
    }

    #[must_use]
    pub const fn saturating_add(self, other: Self) -> Self {
        Self {
            input_tokens: self.input_tokens.saturating_add(other.input_tokens),
            output_tokens: self.output_tokens.saturating_add(other.output_tokens),
            cache_read_tokens: self.cache_read_tokens.saturating_add(other.cache_read_tokens),
            cache_write_tokens: self.cache_write_tokens.saturating_add(other.cache_write_tokens),
        }
    }
}

/// Whether the agent considered its own run finished.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentStatus {
    /// The agent ended its turn normally.
    Completed,
    /// The agent stopped early, for example at a step or token limit. The
    /// workspace is still verified: the work may have been done already.
    Incomplete,
}

/// What an agent reports after executing a prompt.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentOutcome {
    pub status: AgentStatus,
    /// The agent's final message. `response` verifiers match against it.
    #[serde(default)]
    pub response: String,
    #[serde(default)]
    pub usage: TokenUsage,
    /// Cost in US dollars, when the agent can price its usage. Never
    /// estimated by the runner.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_usd: Option<f64>,
    /// Model round-trips, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub steps: Option<u64>,
    /// Where the full transcript can be found: a session id or a path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transcript: Option<String>,
    /// Why the run is incomplete, or any other note worth keeping.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

impl AgentOutcome {
    /// A completed run with the given final response and nothing else known.
    #[must_use]
    pub fn completed(response: impl Into<String>) -> Self {
        Self {
            status: AgentStatus::Completed,
            response: response.into(),
            usage: TokenUsage::default(),
            cost_usd: None,
            steps: None,
            transcript: None,
            detail: None,
        }
    }
}

/// The agent could not run the prompt at all (as opposed to running it and
/// producing a wrong answer, which is for the verifier to decide).
#[derive(Clone, Debug, PartialEq, Eq, Error)]
#[error("{0}")]
pub struct AgentError(pub String);

impl AgentError {
    #[must_use]
    pub fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }
}

/// One prompt to execute in one prepared workspace.
#[derive(Clone, Debug)]
pub struct AgentRequest<'a> {
    pub task: &'a TaskSpec,
    /// The instruction, verbatim from the task.
    pub prompt: &'a str,
    /// The attempt's private workspace. The agent must confine itself to it.
    pub workspace: &'a Path,
    /// The attempt's durable artifact directory. Agents may store transcripts
    /// or session data here; it survives after the workspace is removed.
    pub attempt_dir: &'a Path,
    /// One-based attempt number for this task.
    pub attempt: u32,
    /// The runner's deadline, for agents that can budget against it.
    pub timeout: Duration,
    /// Cancelled when the deadline passes or the whole run is cancelled. An
    /// agent should stop promptly; the runner abandons it after a grace
    /// period either way.
    pub cancellation: CancellationToken,
}

/// Something that can execute a prompt in a workspace.
#[async_trait]
pub trait EvalAgent: Send + Sync {
    async fn run(&self, request: AgentRequest<'_>) -> Result<AgentOutcome, AgentError>;
}

/// Creates an agent for one attempt's workspace.
///
/// Called once per attempt, after the workspace exists, so an implementation
/// can bind tools, sandboxing and session storage to that directory.
#[async_trait]
pub trait AgentFactory: Send + Sync {
    async fn create(
        &self,
        task: &TaskSpec,
        workspace: &Path,
    ) -> Result<Box<dyn EvalAgent>, AgentError>;
}

/// Any closure with the factory's shape is a factory.
#[async_trait]
impl<F> AgentFactory for F
where
    F: Fn(&TaskSpec, &Path) -> Result<Box<dyn EvalAgent>, AgentError> + Send + Sync,
{
    async fn create(
        &self,
        task: &TaskSpec,
        workspace: &Path,
    ) -> Result<Box<dyn EvalAgent>, AgentError> {
        self(task, workspace)
    }
}

/// A factory that hands every attempt the same workspace-agnostic agent.
#[derive(Clone)]
pub struct SharedAgent(pub Arc<dyn EvalAgent>);

#[async_trait]
impl AgentFactory for SharedAgent {
    async fn create(
        &self,
        _task: &TaskSpec,
        _workspace: &Path,
    ) -> Result<Box<dyn EvalAgent>, AgentError> {
        Ok(Box::new(self.clone()))
    }
}

#[async_trait]
impl EvalAgent for SharedAgent {
    async fn run(&self, request: AgentRequest<'_>) -> Result<AgentOutcome, AgentError> {
        self.0.run(request).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usage_adds_without_overflow_and_reads_partial_reports() {
        let usage: TokenUsage =
            serde_json::from_str(r#"{"input_tokens": 10, "output_tokens": 4}"#).unwrap();
        assert_eq!(usage.total(), 14);
        assert_eq!(usage.cache_read_tokens, 0);
        let huge = TokenUsage { input_tokens: u64::MAX, ..TokenUsage::default() };
        assert_eq!(huge.saturating_add(usage).input_tokens, u64::MAX);
        assert_eq!(huge.saturating_add(usage).output_tokens, 4);
        assert_eq!(huge.total(), u64::MAX);
    }

    #[test]
    fn outcomes_round_trip_and_omit_unknowns() {
        let outcome = AgentOutcome::completed("done");
        let encoded = serde_json::to_value(&outcome).unwrap();
        assert!(encoded.get("cost_usd").is_none());
        assert_eq!(serde_json::from_value::<AgentOutcome>(encoded).unwrap(), outcome);
        assert_eq!(AgentError::new("boom").to_string(), "boom");
    }
}
