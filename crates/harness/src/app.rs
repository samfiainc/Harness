//! Building an agent from command-line options and driving a run.

use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::{Context, Result, anyhow};
use harness_core::{RuntimeConfig, Session, ToolKind};
use harness_ext::CommandCatalog;
use harness_lsp::{LspManager, lsp_tools};
use harness_mcp::{McpManager, McpServerState};
use harness_provider::{ProviderRegistry, ReasoningConfig};
use harness_runtime::{
    Agent, ApprovalHandler, ContextSettings, FileSessionStore, PermissionMode, Permissions,
    RuleAction, RunOptions, RunReport, RuntimeError, SessionStore, Steering, builtin_subagents,
    standard_command_classifier,
};
use harness_tools::{SessionToolState, ShellConfig, Workspace, registry_with_state};
use tokio::{signal, sync::broadcast::error::RecvError};
use tokio_util::sync::CancellationToken;

use crate::{
    approval::TerminalApprovals,
    cli::{AgentArgs, SandboxLevel},
    config,
    extensions::{self, ShellHooks},
    input::Input,
    integrations::{self, LspDiagnostics},
    provider::{self, ModelSelection},
    render::{EventSink, Style},
    sandbox,
};

/// Context window assumed for models the catalog does not list. If the real
/// window is smaller, the provider's overflow error triggers compaction.
const DEFAULT_CONTEXT_WINDOW: u64 = 128_000;

/// The language-server tools; all of them only read.
const LSP_TOOLS: &[&str] = &[
    "lsp_diagnostics",
    "lsp_definition",
    "lsp_references",
    "lsp_hover",
    "lsp_symbols",
    "lsp_rename",
];

/// How many recent sessions `--continue` inspects for a workspace match.
const CONTINUE_SEARCH_LIMIT: usize = 200;

/// Who answers approval requests, and whether startup notes are printed.
pub enum Frontend {
    /// Line-oriented terminal: prompts on stderr when a person is present.
    Plain,
    /// Machine-readable output: nothing is printed and nothing can be
    /// approved, so calls that need approval are refused.
    Quiet,
    /// A frontend that supplies its own approval handler.
    Custom(Arc<dyn ApprovalHandler>),
}

/// Everything a command needs to run the agent.
pub struct App {
    pub agent: Agent,
    pub store: Arc<FileSessionStore>,
    pub selection: ModelSelection,
    pub workspace: PathBuf,
    pub data_dir: PathBuf,
    pub style: Style,
    pub input: Arc<Input>,
    /// Whether approval prompts can be answered.
    pub interactive: bool,
    /// Custom slash commands from the user and the project.
    pub commands: CommandCatalog,
    /// The context window being managed, when compaction is enabled.
    pub context_window: Option<u64>,
    mcp: Option<McpManager>,
    lsp: Option<Arc<LspManager>>,
}

impl App {
    /// Construct the agent described by `args`.
    ///
    pub async fn build(
        workspace: &Path,
        data_dir: PathBuf,
        args: &AgentArgs,
        frontend: Frontend,
    ) -> Result<Self> {
        let quiet = matches!(frontend, Frontend::Quiet);
        let workspace = Workspace::new(workspace)
            .map_err(|error| anyhow!("invalid workspace {}: {error}", workspace.display()))?
            .root()
            .to_path_buf();
        let style = Style::detect();
        let resolved = config::apply(args.clone(), &workspace, &data_dir)?;
        if !quiet {
            for note in &resolved.notes {
                eprintln!("{} {note}", style.yellow("note:"));
            }
        }
        let args = &resolved.args;
        let store = Arc::new(
            FileSessionStore::new(data_dir.join("sessions"))
                .await
                .with_context(|| format!("open session store at {}", data_dir.display()))?,
        );
        let registry = ProviderRegistry::from_process_env();
        let selection =
            provider::select(args.provider.as_deref(), args.model.as_deref(), &registry)?;
        let model_provider = selection.provider.clone();

        let mut config =
            RuntimeConfig { model: selection.model.clone(), ..RuntimeConfig::default() };
        if let Some(max_steps) = args.max_steps {
            config.max_steps = max_steps;
        } else {
            config.max_steps = 200;
        }
        if let Some(max_output_tokens) = args.max_output_tokens {
            config.max_output_tokens = max_output_tokens;
        }
        let max_output_tokens = u64::from(config.max_output_tokens);

        let input = Arc::new(Input::spawn());
        let approvals: Option<Arc<dyn ApprovalHandler>> = match frontend {
            Frontend::Quiet => None,
            Frontend::Plain => TerminalApprovals::if_interactive(style, input.clone())
                .map(|approvals| Arc::new(approvals) as Arc<dyn ApprovalHandler>),
            Frontend::Custom(handler) => Some(handler),
        };
        let interactive = approvals.is_some();
        let permissions = permissions(args)?;

        // Extensions: instructions, skills, custom commands and agents, hooks.
        let extensions = extensions::load(&workspace, &data_dir).await;
        if !quiet {
            for diagnostic in &extensions.diagnostics {
                eprintln!("{} {diagnostic}", style.yellow("extensions:"));
            }
        }
        // One shell configuration (and sandbox) and one set of session state
        // for every process-running tool.
        let mut shell = ShellConfig::new();
        let level = args.sandbox.unwrap_or(SandboxLevel::Off);
        let home = sandbox::home_dir();
        if let Some(policy) =
            sandbox::policy(level, &workspace, home.as_deref(), &args.sandbox_writable)?
        {
            shell = shell.sandbox(policy).map_err(|error| {
                let name = clap::ValueEnum::to_possible_value(&level)
                    .map_or_else(String::new, |value| value.get_name().to_owned());
                // The library's own remedy talks about its API; say what to
                // do on the command line instead.
                let reason = match &error {
                    harness_sandbox::SandboxError::Unavailable { reason, .. } => reason.clone(),
                    other => other.to_string(),
                };
                anyhow!(
                    "--sandbox {name} cannot be enforced on this machine: {reason}. Commands \
                     were not run unconfined; pass `--sandbox off` to run without a sandbox"
                )
            })?;
        }
        let tool_state = SessionToolState { shell, ..SessionToolState::default() };
        let mut registry = registry_with_state(tool_state);
        extensions::register_skill_tool(&extensions, &mut registry);

        // MCP servers contribute tools; language servers contribute tools and
        // post-edit diagnostics.
        let mcp = if args.no_mcp {
            None
        } else {
            let setup = integrations::load_mcp(&workspace, &data_dir, resolved.project_trusted);
            if !quiet {
                for issue in &setup.servers.issues {
                    eprintln!("{} {issue}", style.yellow("mcp:"));
                }
            }
            integrations::start_mcp(setup).await
        };
        let mut mcp_instructions = String::new();
        if let Some(manager) = &mcp {
            let statuses = manager.statuses();
            if !quiet {
                for status in &statuses {
                    if !matches!(status.state, McpServerState::Ready | McpServerState::Disabled) {
                        eprintln!(
                            "{} {}",
                            style.yellow("mcp:"),
                            integrations::describe_status(status)
                        );
                    }
                }
            }
            mcp_instructions = integrations::mcp_instructions(&statuses);
            for tool in manager.tools() {
                if let Err(error) = registry.register_shared(tool) {
                    tracing::warn!(%error, "skipped an MCP tool");
                }
            }
        }
        let lsp = if args.lsp {
            match integrations::start_lsp(&workspace, resolved.project_trusted) {
                Ok(manager) => {
                    for tool in lsp_tools(manager.clone()) {
                        if let Err(error) = registry.register_shared(tool) {
                            tracing::warn!(%error, "skipped an LSP tool");
                        }
                    }
                    registry.classify(ToolKind::Read, LSP_TOOLS);
                    Some(manager)
                }
                Err(error) => {
                    if !quiet {
                        eprintln!(
                            "{} language servers are unavailable: {error:#}",
                            style.yellow("lsp:")
                        );
                    }
                    None
                }
            }
        } else {
            None
        };
        let subagents = extensions::subagent_types(&extensions.agents, &registry);
        // Project hooks are commands shipped with the repository, so they run
        // only for projects the user has explicitly trusted.
        let trusted_hooks = resolved
            .project_trusted
            .then(|| extensions.hooks.project_fingerprint().map(str::to_owned))
            .flatten();
        let hook_runner = extensions.hook_runner(trusted_hooks.as_deref());
        if hook_runner.requires_trust() && !quiet {
            eprintln!(
                "{} this project defines hooks in .harness/hooks.json; they are disabled until \
                 you add the project to `trusted_projects` in {}",
                style.yellow("note:"),
                config::user_path(&data_dir).display()
            );
        }

        let mut agent = Agent::new(model_provider, store.clone(), registry, config)
            .with_permissions(permissions)
            .with_repository_instructions(false)
            .with_prompt_section("", extensions.system_prompt_sections());
        if let Some(hooks) = ShellHooks::new(hook_runner) {
            agent = agent.with_hooks(hooks);
        }
        if let Some(manager) = &lsp {
            agent = agent.with_hooks(LspDiagnostics::new(manager.clone(), &workspace));
        }
        if let Some(level) = args.reasoning {
            agent = agent.with_reasoning(ReasoningConfig::new(level.into()));
        }
        if !mcp_instructions.is_empty() {
            agent = agent.with_prompt_section("MCP servers", mcp_instructions);
        }
        if let Some(approvals) = approvals {
            agent = agent.with_approval_handler(approvals);
        }
        if !args.no_checkpoint {
            agent = agent.with_checkpoint_root(data_dir.join("checkpoints"));
        }
        let context_window = (!args.no_compaction).then(|| {
            args.context_window
                .or(selection.context_window.map(u64::from))
                .unwrap_or(DEFAULT_CONTEXT_WINDOW)
        });
        if let Some(window) = context_window {
            agent = agent.with_context(ContextSettings::for_window(window, max_output_tokens));
        }
        if !args.no_subagents {
            agent = agent.with_subagents(if subagents.is_empty() {
                builtin_subagents()
            } else {
                subagents
            });
        }
        if let Some(extra) = &args.append_system_prompt {
            agent = agent.with_prompt_section("Additional instructions", extra.clone());
        }
        Ok(Self {
            agent,
            store,
            selection,
            workspace,
            data_dir,
            style,
            input,
            interactive,
            commands: extensions.commands.clone(),
            context_window,
            mcp,
            lsp,
        })
    }

    /// Stop the MCP and language servers this process started.
    pub async fn shutdown(&self) {
        if let Some(manager) = &self.mcp {
            manager.shutdown().await;
        }
        if let Some(manager) = &self.lsp {
            manager.shutdown().await;
        }
    }

    /// Open the session selected by `--resume` / `--continue`, or create one.
    pub async fn open_session(&self, args: &AgentArgs) -> Result<Session> {
        let existing = match &args.resume {
            Some(reference) => {
                let known = self.store.list().await?.into_iter().map(|summary| summary.id);
                let id = reference.resolve(known).map_err(|message| anyhow!(message))?;
                Some(self.store.load(id).await.with_context(|| format!("load session {id}"))?)
            }
            None if args.continue_last => Some(self.latest_session().await?.ok_or_else(|| {
                anyhow!("no earlier session for {} to continue", self.workspace.display())
            })?),
            None => None,
        };
        match existing {
            Some(mut session) => {
                if self.agent.recover_interrupted(&mut session).await? {
                    eprintln!(
                        "{} the previous run of this session was interrupted; continuing from \
                         its last saved state",
                        self.style.yellow("note:")
                    );
                }
                Ok(session)
            }
            None => Ok(self.agent.create_session(self.workspace.clone()).await?),
        }
    }

    async fn latest_session(&self) -> Result<Option<Session>> {
        for summary in self.store.list().await?.into_iter().take(CONTINUE_SEARCH_LIMIT) {
            if summary.parent_id.is_some() {
                continue;
            }
            let session = self.store.load(summary.id).await?;
            if session.workspace == self.workspace {
                return Ok(Some(session));
            }
        }
        Ok(None)
    }

    /// Run one prompt, streaming events through `renderer` (when given) and
    /// cancelling cleanly on Ctrl-C.
    pub async fn run_prompt(
        &self,
        session: &mut Session,
        prompt: String,
        steering: Steering,
        mut renderer: Option<&mut (dyn EventSink + 'static)>,
    ) -> Result<RunReport, RuntimeError> {
        let mut events = self.agent.subscribe();
        let cancellation = CancellationToken::new();
        let options =
            RunOptions { cancellation: cancellation.clone(), steering, ..RunOptions::default() };
        let run = self.agent.run_with(session, prompt, options);
        tokio::pin!(run);
        let mut interrupted = false;
        let result = loop {
            tokio::select! {
                biased;
                signal = signal::ctrl_c() => {
                    if signal.is_err() || interrupted {
                        // A second interrupt abandons the durable shutdown.
                        std::process::exit(130);
                    }
                    interrupted = true;
                    cancellation.cancel();
                    if let Some(renderer) = renderer.as_mut() {
                        renderer.break_line();
                        eprintln!(
                            "{}",
                            self.style.dim("cancelling… (Ctrl-C again to quit immediately)")
                        );
                    }
                }
                event = events.recv() => match event {
                    Ok(event) => {
                        if let Some(renderer) = renderer.as_mut() {
                            let _ = renderer.event(&event);
                        }
                    }
                    Err(RecvError::Lagged(count)) => {
                        tracing::warn!(count, "display lagged behind the event stream");
                    }
                    Err(RecvError::Closed) => {}
                },
                result = &mut run => break result,
            }
        };
        // Show whatever was emitted between the last poll and completion.
        while let Ok(event) = events.try_recv() {
            if let Some(renderer) = renderer.as_mut() {
                let _ = renderer.event(&event);
            }
        }
        if let Some(renderer) = renderer {
            renderer.break_line();
        }
        result
    }
}

/// Permissions from `--mode` and the rule flags.
pub fn permissions(args: &AgentArgs) -> Result<Permissions> {
    let mode = args.mode.unwrap_or(PermissionMode::Ask);
    let permissions = Permissions::new(mode)
        .with_command_classifier(standard_command_classifier())
        .with_rules(args.allow.iter().map(String::as_str), RuleAction::Allow)?
        .with_rules(args.ask.iter().map(String::as_str), RuleAction::Ask)?
        .with_rules(args.deny.iter().map(String::as_str), RuleAction::Deny)?;
    Ok(permissions)
}

/// `~/.harness`, falling back to the current directory when no home is known.
#[must_use]
pub fn default_data_dir() -> PathBuf {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".harness")
}

#[cfg(test)]
mod tests {
    use harness_core::ToolCall;
    use harness_core::ToolKind;
    use harness_runtime::PermissionOutcome;
    use serde_json::json;

    use super::*;

    #[test]
    fn rule_flags_become_permissions_and_bad_rules_fail_early() {
        let args = AgentArgs {
            mode: Some(PermissionMode::AcceptEdits),
            allow: vec!["bash(cargo test*)".into()],
            deny: vec!["write_file(*.env)".into()],
            ..AgentArgs::default()
        };
        let permissions = permissions(&args).unwrap();
        assert_eq!(permissions.mode(), PermissionMode::AcceptEdits);
        let test = ToolCall::new("bash", json!({"command": "cargo test -q"}));
        assert_eq!(permissions.evaluate(&test, ToolKind::Execute), PermissionOutcome::Allow);
        let env = ToolCall::new("write_file", json!({"path": "prod.env"}));
        assert!(matches!(
            permissions.evaluate(&env, ToolKind::Edit),
            PermissionOutcome::Deny { .. }
        ));

        let bad = AgentArgs { allow: vec!["bash(".into()], ..AgentArgs::default() };
        assert!(super::permissions(&bad).is_err());
        assert_eq!(super::permissions(&AgentArgs::default()).unwrap().mode(), PermissionMode::Ask);
    }
}
