//! Sub-agents: delegating a self-contained task to a fresh agent.
//!
//! A sub-agent runs in its own session with its own context window, so the
//! exploration it does (dozens of file reads and searches) never crowds the
//! parent's context: only its final report comes back. Sub-agents share the
//! parent's permissions and approval handler, record file changes into the
//! parent's checkpoint, and cannot spawn further sub-agents.

use std::{sync::Arc, time::Duration};

use async_trait::async_trait;
use harness_core::{FinishReason, ToolKind, ToolSpec};
use harness_tools::{Tool, ToolContext, ToolError, ToolOutput, ToolRegistry};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{Agent, RunOptions, RuntimeError};

/// The name of the delegation tool.
pub const TASK_TOOL: &str = "task";

/// How long one delegated task may run before it is cancelled.
const TASK_TIMEOUT: Duration = Duration::from_secs(30 * 60);

/// Which of the parent's tools a sub-agent may use.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ToolAccess {
    /// Only tools classified [`ToolKind::Read`].
    ReadOnly,
    /// Every tool the parent has (except delegation itself).
    All,
    /// Exactly these tools, when the parent has them.
    Only(Vec<String>),
}

impl ToolAccess {
    fn permits(&self, name: &str, kind: ToolKind) -> bool {
        name != TASK_TOOL
            && match self {
                Self::ReadOnly => kind.is_read_only(),
                Self::All => true,
                Self::Only(names) => names.iter().any(|allowed| allowed == name),
            }
    }
}

/// A kind of sub-agent the model can delegate to.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SubagentType {
    /// Identifier the model passes as `agent`, e.g. `explore`.
    pub name: String,
    /// When to use it; shown to the model in the tool description.
    pub description: String,
    /// The sub-agent's system prompt.
    pub prompt: String,
    pub access: ToolAccess,
    pub max_steps: usize,
}

/// The built-in sub-agent types: a read-only explorer and a general worker.
#[must_use]
pub fn builtin_subagents() -> Vec<SubagentType> {
    vec![
        SubagentType {
            name: "explore".into(),
            description: "Fast read-only research: find where something is implemented, trace \
                          how a feature works, or survey a codebase area. Cannot modify anything."
                .into(),
            prompt: EXPLORE_PROMPT.into(),
            access: ToolAccess::ReadOnly,
            max_steps: 60,
        },
        SubagentType {
            name: "general".into(),
            description: "A capable worker with the full tool set for a self-contained, \
                          multi-step task whose intermediate output you do not need to see."
                .into(),
            prompt: GENERAL_PROMPT.into(),
            access: ToolAccess::All,
            max_steps: 100,
        },
    ]
}

const EXPLORE_PROMPT: &str = "\
You are a read-only research sub-agent inside a coding harness. Another agent delegated a question to you and will see ONLY your final message, never your tool calls.

- Investigate with the read-only tools. Run independent searches and reads in parallel.
- Be thorough but efficient: start broad (search, list), then read only what matters.
- You cannot and must not modify files or run commands.
- Finish with a direct, complete answer: the findings, with `path:line` references for every claim, and anything notable you ruled out. Do not ask follow-up questions; state assumptions instead.";

const GENERAL_PROMPT: &str = "\
You are a sub-agent inside a coding harness. Another agent delegated a self-contained task to you and will see ONLY your final message, never your tool calls.

- Complete the task end to end, following the conventions of the surrounding code, and verify your work when the project has tests or a build.
- Stay within the task you were given; do not make unrelated changes.
- Finish with a concise report: what you did, the files you changed (as `path:line`), what you verified, and anything left undone or uncertain. Do not ask follow-up questions; state assumptions instead.";

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct TaskArguments {
    /// A 3–8 word label for the task.
    description: String,
    /// The full, self-contained instructions.
    prompt: String,
    #[serde(default)]
    agent: Option<String>,
}

/// The `task` tool: runs a sub-agent to completion and returns its report.
pub struct TaskTool {
    template: Agent,
    types: Arc<Vec<SubagentType>>,
}

impl TaskTool {
    /// `template` supplies the provider, store, permissions, and the tools
    /// sub-agents draw from. It must not itself contain the task tool.
    #[must_use]
    pub fn new(template: Agent, types: Vec<SubagentType>) -> Self {
        Self { template, types: Arc::new(types) }
    }

    fn resolve(&self, name: Option<&str>) -> Result<&SubagentType, ToolError> {
        match name {
            None => self.types.first(),
            Some(name) => self.types.iter().find(|candidate| candidate.name == name),
        }
        .ok_or_else(|| {
            let known: Vec<&str> = self.types.iter().map(|kind| kind.name.as_str()).collect();
            ToolError::invalid(
                TASK_TOOL,
                format!(
                    "unknown agent `{}`; available agents: {}",
                    name.unwrap_or_default(),
                    known.join(", ")
                ),
            )
        })
    }
}

#[async_trait]
impl Tool for TaskTool {
    fn spec(&self) -> ToolSpec {
        let mut description = String::from(
            "Delegate a self-contained task to a sub-agent that works in a fresh context and \
             returns only its final report. Use it to keep your own context small (broad \
             codebase research, multi-file investigations) and to run independent tasks in \
             parallel by issuing several `task` calls in one turn. The sub-agent knows nothing \
             about this conversation: put everything it needs in `prompt`, and say exactly what \
             to report back. Do not delegate a quick lookup you can do with one or two tool \
             calls.\n\nAgents:",
        );
        for kind in self.types.iter() {
            description.push_str(&format!("\n- {}: {}", kind.name, kind.description));
        }
        let names: Vec<&str> = self.types.iter().map(|kind| kind.name.as_str()).collect();
        ToolSpec {
            name: TASK_TOOL.into(),
            description,
            input_schema: json!({
                "type": "object",
                "properties": {
                    "description": {
                        "type": "string",
                        "description": "A short (3-8 word) label for the task."
                    },
                    "prompt": {
                        "type": "string",
                        "description": "Complete, self-contained instructions for the sub-agent."
                    },
                    "agent": {
                        "type": "string",
                        "enum": names,
                        "description": "Which agent to use. Defaults to the first one listed."
                    }
                },
                "required": ["description", "prompt"],
                "additionalProperties": false
            }),
        }
    }

    async fn execute(
        &self,
        arguments: Value,
        context: &ToolContext,
    ) -> Result<ToolOutput, ToolError> {
        let arguments: TaskArguments = serde_json::from_value(arguments)
            .map_err(|error| ToolError::invalid(TASK_TOOL, error))?;
        if arguments.prompt.trim().is_empty() {
            return Err(ToolError::invalid(TASK_TOOL, "prompt must not be empty"));
        }
        let kind = self.resolve(arguments.agent.as_deref())?;

        let tools: ToolRegistry =
            self.template.tools().subset(|name, tool_kind| kind.access.permits(name, tool_kind));
        let mut config = self.template.config().clone();
        config.system_prompt.clone_from(&kind.prompt);
        config.max_steps = kind.max_steps;
        let child = self.template.derive(tools, config);

        let title = format!("↳ {}: {}", kind.name, arguments.description.trim());
        let mut session = child
            .create_session_with(
                context.workspace.root().to_path_buf(),
                context.session_id,
                Some(title),
            )
            .await
            .map_err(failed)?;
        // The registry abandons this call when the run is cancelled or the
        // call times out. The child must not be abandoned with it: it has to
        // record the end of its own run and report what it spent. So it runs
        // as its own task, which is told to stop if this call goes away.
        let cancellation = context.cancellation.child_token();
        let stop_child = cancellation.clone().drop_guard();
        let mut delegation =
            context.session_id.map(|parent| self.template.begin_delegation(parent));
        let options = RunOptions {
            cancellation,
            checkpoint: context.checkpoint.clone(),
            ..RunOptions::default()
        };
        let prompt = arguments.prompt;
        let child_run = tokio::spawn(async move {
            let outcome = child.run_with(&mut session, prompt, options).await;
            // Whatever happened, the tokens were spent on the parent's behalf.
            if let Some(delegation) = &mut delegation {
                delegation.charge(session.usage);
            }
            (outcome, session)
        });
        let (outcome, session) = child_run
            .await
            .map_err(|error| ToolError::Failed(format!("the sub-agent crashed: {error}")))?;
        drop(stop_child);
        let report = match outcome {
            Ok(report) => report,
            Err(RuntimeError::Cancelled) => return Err(ToolError::Cancelled),
            Err(error) => return Err(failed(error)),
        };

        let mut output = if report.response.trim().is_empty() {
            "(the sub-agent finished without a final message)".to_owned()
        } else {
            report.response
        };
        match report.reason {
            FinishReason::MaxSteps => output.push_str(
                "\n\n[The sub-agent hit its step limit before finishing; the report above may \
                 be incomplete.]",
            ),
            FinishReason::MaxTokens => output.push_str(
                "\n\n[The sub-agent's final message was cut off by the output token limit.]",
            ),
            _ => {}
        }
        let truncated = output.len() > context.max_output_bytes;
        if truncated {
            let mut end = context.max_output_bytes;
            while !output.is_char_boundary(end) {
                end -= 1;
            }
            output.truncate(end);
            output.push_str("\n… [report truncated]");
        }
        Ok(ToolOutput::text(output).truncated(truncated).with_structured(json!({
            "agent": kind.name,
            "session_id": session.id,
            "finish_reason": report.reason,
            "steps": report.steps,
            "usage": report.usage,
        })))
    }

    fn timeout(&self) -> Option<Duration> {
        Some(TASK_TIMEOUT)
    }
}

fn failed(error: RuntimeError) -> ToolError {
    ToolError::Failed(format!("the sub-agent failed: {error}"))
}

impl Agent {
    /// Give this agent a `task` tool that delegates to `types`.
    ///
    /// Delegation is scheduled like a read-only tool, so several sub-agents
    /// requested in one turn run concurrently; each sub-agent's own tool calls
    /// are still individually gated by the shared permissions.
    ///
    /// Sub-agents inherit this agent's permissions, approval handler, hooks,
    /// and context settings as they are when a run starts, whether those were
    /// configured before or after this call.
    ///
    /// # Panics
    /// If the agent already has a tool named `task`.
    #[must_use]
    pub fn with_subagents(mut self, types: Vec<SubagentType>) -> Self {
        if types.is_empty() {
            return self;
        }
        assert!(!self.tools().contains(TASK_TOOL), "an agent has at most one task tool");
        self.set_subagent_types(Some(Arc::new(types)));
        self.install_task_tool()
    }

    /// (Re)build the `task` tool from this agent's current configuration.
    pub(crate) fn install_task_tool(mut self) -> Self {
        let Some(types) = self.subagent_types().cloned() else { return self };
        let mut tools = self.tools().subset(|name, _| name != TASK_TOOL);
        let mut template = self.clone();
        template.replace_tools(tools.subset(|_, _| true));
        template.set_subagent_types(None);
        tools
            .register(TaskTool { template, types })
            .expect("the previous task tool was just removed");
        tools.classify(ToolKind::Read, &[TASK_TOOL]);
        self.replace_tools(tools);
        self
    }
}
