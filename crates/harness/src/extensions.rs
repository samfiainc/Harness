//! Wiring user and project extensions (instructions, skills, commands,
//! agents, hooks) into the agent.

use std::{path::Path, sync::Arc};

use async_trait::async_trait;
use harness_core::{SessionId, ToolCall, ToolKind, ToolResult};
use harness_ext::{
    AgentCatalog, ExtEnv, ExtensionSet, ToolAccess as AgentTools,
    hooks::{HookDecision, HookEvent, HookInput, HookOutcome, HookRunner},
};
use harness_runtime::{PromptGate, RunHooks, SubagentType, ToolAccess, ToolGate};
use harness_tools::ToolRegistry;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

/// Steps a read-only custom agent may take.
const READ_ONLY_AGENT_STEPS: usize = 60;
/// Steps any other custom agent may take.
const AGENT_STEPS: usize = 100;

/// Load every extension for `workspace`. Never fails: unusable files become
/// diagnostics on the returned set.
pub async fn load(workspace: &Path, user_dir: &Path) -> ExtensionSet {
    ExtensionSet::load(workspace, Some(user_dir), &ExtEnv::from_process()).await
}

/// The sub-agent types the `task` tool offers: built-ins plus the user's and
/// project's agent files, each limited to tools that actually exist.
#[must_use]
pub fn subagent_types(agents: &AgentCatalog, registry: &ToolRegistry) -> Vec<SubagentType> {
    let available = registry.names();
    agents
        .agents()
        .iter()
        .map(|agent| {
            let access = match &agent.tools {
                AgentTools::All => ToolAccess::All,
                AgentTools::Only(_) => ToolAccess::Only(
                    agent
                        .tools
                        .filter(available.iter().copied())
                        .into_iter()
                        .map(str::to_owned)
                        .collect(),
                ),
            };
            // Judge by the tools the agent actually ends up with.
            let read_only = match &access {
                ToolAccess::Only(names) => {
                    names.iter().all(|name| registry.kind(name).is_read_only())
                }
                ToolAccess::All | ToolAccess::ReadOnly => false,
            };
            SubagentType {
                name: agent.name.clone(),
                description: agent.description.clone(),
                prompt: agent.system_prompt.clone(),
                access,
                max_steps: if read_only { READ_ONLY_AGENT_STEPS } else { AGENT_STEPS },
            }
        })
        .collect()
}

/// Register the `skill` tool when any skill exists.
pub fn register_skill_tool(extensions: &ExtensionSet, registry: &mut ToolRegistry) {
    if let Some(tool) = extensions.skill_tool() {
        if registry.register(tool).is_ok() {
            registry.classify(ToolKind::Read, &["skill"]);
        }
    }
}

/// Runs configured hook commands at the runtime's lifecycle points.
pub struct ShellHooks {
    runner: HookRunner,
}

impl ShellHooks {
    /// `None` when no hook is configured, so the agent keeps its fast paths.
    #[must_use]
    pub fn new(runner: HookRunner) -> Option<Arc<Self>> {
        (!runner.config().is_empty()).then(|| Arc::new(Self { runner }))
    }

    async fn run(
        &self,
        session: SessionId,
        event: HookEvent,
        cancellation: &CancellationToken,
    ) -> HookOutcome {
        let input = HookInput::new(event).with_session_id(session.to_string());
        let outcome = self.runner.run(&input, cancellation).await;
        for warning in &outcome.warnings {
            tracing::warn!(warning, "hook warning");
        }
        outcome
    }
}

fn context_of(outcome: &HookOutcome) -> Option<String> {
    let context = outcome.additional_context.join("\n");
    (!context.trim().is_empty()).then_some(context)
}

#[async_trait]
impl RunHooks for ShellHooks {
    fn observes_tool(&self, tool: &str) -> bool {
        let before = HookEvent::PreToolUse { tool_name: tool.to_owned(), tool_input: Value::Null };
        let after = HookEvent::PostToolUse {
            tool_name: tool.to_owned(),
            tool_input: Value::Null,
            tool_response: Value::Null,
        };
        !self.runner.plan(&before).is_empty() || !self.runner.plan(&after).is_empty()
    }

    async fn before_tool(
        &self,
        session: SessionId,
        call: &ToolCall,
        cancellation: &CancellationToken,
    ) -> ToolGate {
        let event = HookEvent::PreToolUse {
            tool_name: call.name.clone(),
            tool_input: call.arguments.clone(),
        };
        let outcome = self.run(session, event, cancellation).await;
        if let Some(feedback) = outcome.block_feedback() {
            return ToolGate::Block(feedback.to_owned());
        }
        match (outcome.decision, outcome.updated_input) {
            (Some(HookDecision::Ask), _) => {
                ToolGate::Ask(outcome.reason.unwrap_or_else(|| "a hook requested review".into()))
            }
            (_, Some(arguments)) => ToolGate::Rewrite(arguments),
            (Some(HookDecision::Approve), None) => ToolGate::Approve,
            _ => ToolGate::Proceed,
        }
    }

    async fn after_tool(
        &self,
        session: SessionId,
        call: &ToolCall,
        result: &ToolResult,
        cancellation: &CancellationToken,
    ) -> Option<String> {
        let event = HookEvent::PostToolUse {
            tool_name: call.name.clone(),
            tool_input: call.arguments.clone(),
            tool_response: json!({ "output": result.output, "is_error": result.is_error }),
        };
        let outcome = self.run(session, event, cancellation).await;
        match outcome.block_feedback() {
            Some(feedback) => Some(format!("[hook] {feedback}")),
            None => context_of(&outcome),
        }
    }

    async fn on_prompt(
        &self,
        session: SessionId,
        prompt: &str,
        cancellation: &CancellationToken,
    ) -> PromptGate {
        let event = HookEvent::UserPromptSubmit { prompt: prompt.to_owned() };
        let outcome = self.run(session, event, cancellation).await;
        if let Some(feedback) = outcome.block_feedback() {
            return PromptGate::Block(feedback.to_owned());
        }
        context_of(&outcome).map_or(PromptGate::Proceed, PromptGate::AddContext)
    }

    async fn on_stop(
        &self,
        session: SessionId,
        continuing: bool,
        cancellation: &CancellationToken,
    ) -> Option<String> {
        let event = HookEvent::Stop { stop_hook_active: continuing };
        let outcome = self.run(session, event, cancellation).await;
        outcome.block_feedback().map(str::to_owned)
    }
}

#[cfg(test)]
mod tests {
    use harness_tools::standard_registry;

    use super::*;

    fn write(root: &Path, relative: &str, contents: &str) {
        let path = root.join(relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, contents).unwrap();
    }

    #[tokio::test]
    async fn custom_agents_become_subagent_types_limited_to_real_tools() {
        let workspace = tempfile::tempdir().unwrap();
        let user = tempfile::tempdir().unwrap();
        write(
            workspace.path(),
            ".harness/agents/auditor.md",
            "---\nname: auditor\ndescription: Audits dependencies.\ntools: read_file, search_content, made_up_tool\n---\nYou audit dependencies.\n",
        );
        let extensions = load(workspace.path(), user.path()).await;
        let registry = standard_registry();
        let types = subagent_types(&extensions.agents, &registry);

        let auditor = types.iter().find(|kind| kind.name == "auditor").expect("custom agent");
        assert_eq!(auditor.prompt.trim(), "You audit dependencies.");
        assert_eq!(
            auditor.access,
            ToolAccess::Only(vec!["read_file".into(), "search_content".into()])
        );
        assert_eq!(auditor.max_steps, READ_ONLY_AGENT_STEPS);
        assert!(types.iter().any(|kind| kind.name == "explore"), "built-ins are kept");
    }

    #[tokio::test]
    async fn the_skill_tool_is_registered_only_when_skills_exist() {
        let workspace = tempfile::tempdir().unwrap();
        let user = tempfile::tempdir().unwrap();
        let mut registry = standard_registry();
        register_skill_tool(&load(workspace.path(), user.path()).await, &mut registry);
        assert!(!registry.contains("skill"));

        write(
            workspace.path(),
            ".harness/skills/release/SKILL.md",
            "---\nname: release\ndescription: Cut a release.\n---\nBump the version.\n",
        );
        let extensions = load(workspace.path(), user.path()).await;
        register_skill_tool(&extensions, &mut registry);
        assert!(registry.contains("skill"));
        assert_eq!(registry.kind("skill"), ToolKind::Read);
        assert!(extensions.system_prompt_sections().contains("- release: Cut a release."));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn shell_hooks_gate_tools_prompts_and_stopping() {
        let workspace = tempfile::tempdir().unwrap();
        let user = tempfile::tempdir().unwrap();
        // User-level hooks need no trust decision.
        write(
            user.path(),
            "hooks.json",
            &json!({"hooks": {
                "PreToolUse": [{"matcher": "write_file", "hooks": [
                    {"type": "command", "command": "echo 'no writes today' >&2; exit 2"}
                ]}],
                "UserPromptSubmit": [{"hooks": [
                    {"type": "command", "command": "echo 'Remember the style guide.'"}
                ]}],
                "Stop": [{"hooks": [
                    {"type": "command", "command": "echo 'run the tests first' >&2; exit 2"}
                ]}]
            }})
            .to_string(),
        );
        let extensions = load(workspace.path(), user.path()).await;
        assert!(extensions.diagnostics.is_empty(), "{:?}", extensions.diagnostics);
        let hooks = ShellHooks::new(extensions.hook_runner(None)).expect("hooks are configured");
        let session = SessionId::new();
        let cancellation = CancellationToken::new();

        assert!(hooks.observes_tool("write_file"));
        assert!(!hooks.observes_tool("read_file"));
        let call = ToolCall::new("write_file", json!({"path": "a", "content": "b"}));
        assert_eq!(
            hooks.before_tool(session, &call, &cancellation).await,
            ToolGate::Block("no writes today".into())
        );
        match hooks.on_prompt(session, "hello", &cancellation).await {
            PromptGate::AddContext(context) => assert!(context.contains("style guide")),
            other => panic!("expected context, got {other:?}"),
        }
        assert_eq!(
            hooks.on_stop(session, false, &cancellation).await.as_deref(),
            Some("run the tests first")
        );
    }

    #[tokio::test]
    async fn no_configured_hooks_means_no_hook_adapter() {
        let workspace = tempfile::tempdir().unwrap();
        let user = tempfile::tempdir().unwrap();
        let extensions = load(workspace.path(), user.path()).await;
        assert!(ShellHooks::new(extensions.hook_runner(None)).is_none());
    }
}
