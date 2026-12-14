use std::{sync::Arc, time::Duration};

use async_trait::async_trait;
use harness_core::{SessionId, ToolCall, ToolResult, ToolSpec};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::{Checkpoint, ToolError, Workspace};

#[derive(Clone, Debug)]
pub struct ToolOutput {
    pub output: String,
    pub structured: Value,
    pub truncated: bool,
}

impl ToolOutput {
    #[must_use]
    pub fn text(output: impl Into<String>) -> Self {
        Self { output: output.into(), structured: Value::Null, truncated: false }
    }

    #[must_use]
    pub fn with_structured(mut self, structured: Value) -> Self {
        self.structured = structured;
        self
    }

    #[must_use]
    pub fn truncated(mut self, truncated: bool) -> Self {
        self.truncated = truncated;
        self
    }
}

#[derive(Clone, Debug)]
pub struct ToolContext {
    pub workspace: Workspace,
    pub cancellation: CancellationToken,
    pub timeout: Duration,
    pub max_output_bytes: usize,
    pub checkpoint: Option<Checkpoint>,
    /// The session the call belongs to, when it runs inside one.
    pub session_id: Option<SessionId>,
}

impl ToolContext {
    #[must_use]
    pub fn new(workspace: Workspace) -> Self {
        Self {
            workspace,
            cancellation: CancellationToken::new(),
            timeout: Duration::from_secs(120),
            max_output_bytes: 128 * 1024,
            checkpoint: None,
            session_id: None,
        }
    }
}

#[async_trait]
pub trait Tool: Send + Sync + 'static {
    fn spec(&self) -> ToolSpec;

    async fn execute(
        &self,
        arguments: Value,
        context: &ToolContext,
    ) -> Result<ToolOutput, ToolError>;

    /// A time limit that replaces the context's default for this tool.
    ///
    /// Long-running orchestration tools (sub-agents, watchers) return a larger
    /// bound here; ordinary tools keep the default of `None`.
    fn timeout(&self) -> Option<Duration> {
        None
    }
}

pub type SharedTool = Arc<dyn Tool>;

pub(crate) fn arguments<T: serde::de::DeserializeOwned>(
    value: Value,
    tool: &str,
) -> Result<T, ToolError> {
    serde_json::from_value(value).map_err(|error| ToolError::invalid(tool, error))
}

pub(crate) fn result_from(output: Result<ToolOutput, ToolError>, call: &ToolCall) -> ToolResult {
    match output {
        Ok(output) => ToolResult {
            call_id: call.id.clone(),
            output: output.output,
            structured: output.structured,
            is_error: false,
            duration: Duration::ZERO,
            truncated: output.truncated,
        },
        Err(error) => ToolResult::failure(call.id.clone(), error.to_string()),
    }
}
