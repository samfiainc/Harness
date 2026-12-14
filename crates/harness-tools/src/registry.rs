use std::{collections::BTreeMap, sync::Arc, time::Instant};

use harness_core::{ToolCall, ToolResult, ToolSpec};
use tokio::time;

use crate::{SharedTool, Tool, ToolContext, ToolError, tool::result_from};

#[derive(Default)]
pub struct ToolRegistry {
    tools: BTreeMap<String, SharedTool>,
}

impl ToolRegistry {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register<T: Tool>(&mut self, tool: T) -> Result<&mut Self, ToolError> {
        self.register_shared(Arc::new(tool))
    }

    pub fn register_shared(&mut self, tool: SharedTool) -> Result<&mut Self, ToolError> {
        let spec = tool.spec();
        if self.tools.contains_key(&spec.name) {
            return Err(ToolError::DuplicateTool(spec.name));
        }
        self.tools.insert(spec.name, tool);
        Ok(self)
    }

    #[must_use]
    pub fn specs(&self) -> Vec<ToolSpec> {
        self.tools.values().map(|tool| tool.spec()).collect()
    }

    #[must_use]
    pub fn contains(&self, name: &str) -> bool {
        self.tools.contains_key(name)
    }

    pub async fn execute(&self, call: ToolCall, context: ToolContext) -> ToolResult {
        let started = Instant::now();
        let output = self.execute_inner(&call, context.clone()).await;
        let mut result = result_from(output, &call);
        result.duration = started.elapsed();
        result
    }

    async fn execute_inner(
        &self,
        call: &ToolCall,
        context: ToolContext,
    ) -> Result<crate::ToolOutput, ToolError> {
        if context.cancellation.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        let tool =
            self.tools.get(&call.name).ok_or_else(|| ToolError::UnknownTool(call.name.clone()))?;
        let timeout = context.timeout;
        tokio::select! {
            biased;
            () = context.cancellation.cancelled() => Err(ToolError::Cancelled),
            () = time::sleep(timeout) => Err(ToolError::Timeout(timeout.as_secs())),
            output = tool.execute(call.arguments.clone(), &context) => output,
        }
    }
}

#[cfg(test)]
mod tests {
    use async_trait::async_trait;
    use serde_json::json;
    use tempfile::tempdir;
    use tokio_util::sync::CancellationToken;

    use super::*;
    use crate::{ToolOutput, Workspace};

    struct SlowTool;

    #[async_trait]
    impl Tool for SlowTool {
        fn spec(&self) -> ToolSpec {
            ToolSpec { name: "slow".into(), description: "test".into(), input_schema: json!({}) }
        }

        async fn execute(
            &self,
            _: serde_json::Value,
            _: &ToolContext,
        ) -> Result<ToolOutput, ToolError> {
            time::sleep(std::time::Duration::from_secs(60)).await;
            Ok(ToolOutput::text("too late"))
        }
    }

    #[tokio::test]
    async fn timeout_becomes_structured_error_result() {
        let workspace = Workspace::new(tempdir().unwrap().path()).unwrap();
        let mut context = ToolContext::new(workspace);
        context.timeout = std::time::Duration::from_millis(1);
        let mut registry = ToolRegistry::new();
        registry.register(SlowTool).unwrap();
        let result = registry.execute(ToolCall::new("slow", json!({})), context).await;
        assert!(result.is_error);
        assert!(result.output.contains("timed out"));
    }

    #[tokio::test]
    async fn cancellation_wins_deterministically() {
        let workspace = Workspace::new(tempdir().unwrap().path()).unwrap();
        let mut context = ToolContext::new(workspace);
        context.cancellation = CancellationToken::new();
        context.cancellation.cancel();
        let registry = ToolRegistry::new();
        let result = registry.execute(ToolCall::new("missing", json!({})), context).await;
        assert!(result.is_error);
        assert!(result.output.contains("cancelled"));
    }
}
