use std::{collections::BTreeMap, sync::Arc, time::Instant};

use harness_core::{ToolCall, ToolKind, ToolResult, ToolSpec};
use tokio::time;

use crate::{SharedTool, Tool, ToolContext, ToolError, tool::result_from};

#[derive(Default)]
pub struct ToolRegistry {
    tools: BTreeMap<String, SharedTool>,
    kinds: BTreeMap<String, ToolKind>,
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

    /// Register every tool in `tools`, failing on the first duplicate name.
    pub fn register_all(
        &mut self,
        tools: impl IntoIterator<Item = SharedTool>,
    ) -> Result<&mut Self, ToolError> {
        for tool in tools {
            self.register_shared(tool)?;
        }
        Ok(self)
    }

    /// Classify registered tools. Names that are not registered are ignored so
    /// optional tools can be classified unconditionally.
    pub fn classify(&mut self, kind: ToolKind, names: &[&str]) -> &mut Self {
        for name in names {
            if self.tools.contains_key(*name) {
                self.kinds.insert((*name).to_owned(), kind);
            }
        }
        self
    }

    /// The side-effect class of `name`; unclassified and unknown tools are
    /// [`ToolKind::Other`].
    #[must_use]
    pub fn kind(&self, name: &str) -> ToolKind {
        self.kinds.get(name).copied().unwrap_or_default()
    }

    /// Remove a tool, returning whether it was registered.
    pub fn remove(&mut self, name: &str) -> bool {
        self.kinds.remove(name);
        self.tools.remove(name).is_some()
    }

    /// Keep only the tools for which `keep` returns true.
    pub fn retain(&mut self, mut keep: impl FnMut(&str, ToolKind) -> bool) {
        let kinds = &self.kinds;
        self.tools.retain(|name, _| keep(name, kinds.get(name).copied().unwrap_or_default()));
        let tools = &self.tools;
        self.kinds.retain(|name, _| tools.contains_key(name));
    }

    /// A new registry sharing the tools for which `keep` returns true.
    #[must_use]
    pub fn subset(&self, mut keep: impl FnMut(&str, ToolKind) -> bool) -> Self {
        let mut subset = Self::new();
        for (name, tool) in &self.tools {
            let kind = self.kind(name);
            if keep(name, kind) {
                subset.tools.insert(name.clone(), tool.clone());
                if let Some(kind) = self.kinds.get(name) {
                    subset.kinds.insert(name.clone(), *kind);
                }
            }
        }
        subset
    }

    #[must_use]
    pub fn names(&self) -> Vec<&str> {
        self.tools.keys().map(String::as_str).collect()
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.tools.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.tools.is_empty()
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
        let timeout = tool.timeout().unwrap_or(context.timeout);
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

    #[test]
    fn classification_defaults_to_other_and_follows_removal() {
        let mut registry = ToolRegistry::new();
        registry.register(SlowTool).unwrap();
        assert_eq!(registry.kind("slow"), ToolKind::Other);
        registry.classify(ToolKind::Read, &["slow", "not_registered"]);
        assert_eq!(registry.kind("slow"), ToolKind::Read);
        assert_eq!(registry.kind("not_registered"), ToolKind::Other);
        assert_eq!(registry.names(), vec!["slow"]);
        assert!(registry.remove("slow"));
        assert!(!registry.remove("slow"));
        assert_eq!(registry.kind("slow"), ToolKind::Other);
        assert!(registry.is_empty());
    }

    struct Patient;

    #[async_trait]
    impl Tool for Patient {
        fn spec(&self) -> ToolSpec {
            ToolSpec { name: "patient".into(), description: "test".into(), input_schema: json!({}) }
        }

        async fn execute(
            &self,
            _: serde_json::Value,
            _: &ToolContext,
        ) -> Result<ToolOutput, ToolError> {
            time::sleep(std::time::Duration::from_millis(30)).await;
            Ok(ToolOutput::text("finished"))
        }

        fn timeout(&self) -> Option<std::time::Duration> {
            Some(std::time::Duration::from_secs(30))
        }
    }

    #[tokio::test]
    async fn a_tool_can_extend_the_default_timeout() {
        let workspace = Workspace::new(tempdir().unwrap().path()).unwrap();
        let mut context = ToolContext::new(workspace);
        context.timeout = std::time::Duration::from_millis(1);
        let mut registry = ToolRegistry::new();
        registry.register(Patient).unwrap();
        let result = registry.execute(ToolCall::new("patient", json!({})), context).await;
        assert!(!result.is_error, "{}", result.output);
        assert_eq!(result.output, "finished");
    }

    #[test]
    fn subsets_share_tools_and_keep_their_classification() {
        let mut registry = ToolRegistry::new();
        registry.register(SlowTool).unwrap();
        registry.register(Patient).unwrap();
        registry.classify(ToolKind::Read, &["patient"]);
        let read_only = registry.subset(|_, kind| kind.is_read_only());
        assert_eq!(read_only.names(), vec!["patient"]);
        assert_eq!(read_only.kind("patient"), ToolKind::Read);
        assert_eq!(registry.len(), 2, "the source registry is untouched");
    }

    #[test]
    fn retain_filters_by_name_and_kind() {
        let mut registry = ToolRegistry::new();
        registry.register(SlowTool).unwrap();
        registry.classify(ToolKind::Execute, &["slow"]);
        registry.retain(|_, kind| kind.is_read_only());
        assert_eq!(registry.len(), 0);
        assert_eq!(registry.kind("slow"), ToolKind::Other);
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
