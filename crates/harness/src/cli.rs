//! Command-line surface.

use std::path::PathBuf;

use clap::{Args, Parser, Subcommand, ValueEnum};
use harness_core::{RunId, SessionId};
use harness_runtime::PermissionMode;

#[derive(Debug, Parser)]
#[command(
    name = "harness",
    version,
    about = "A fast, safe, inspectable coding-agent harness",
    after_help = "Run `harness` with no arguments for the terminal UI, `harness chat` for a \
                  line-oriented session, or `harness run \"task\"` for a one-shot run."
)]
pub struct Cli {
    /// Workspace the agent works in.
    #[arg(long, short = 'C', global = true, default_value = ".")]
    pub workspace: PathBuf,
    /// Directory containing Harness state (defaults to ~/.harness).
    #[arg(long, global = true, env = "HARNESS_DATA_DIR")]
    pub data_dir: Option<PathBuf>,
    /// Emit machine-readable results instead of interactive output.
    #[arg(long, global = true)]
    pub json: bool,
    /// Increase diagnostic logging (-v or -vv). Logs always go to stderr.
    #[arg(short, long, global = true, action = clap::ArgAction::Count)]
    pub verbose: u8,
    #[command(subcommand)]
    pub command: Option<Command>,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Run one task to completion and exit.
    Run(RunArgs),
    /// Start the full-screen terminal UI (the default command).
    Tui(TuiArgs),
    /// Start a line-oriented interactive session.
    Chat(ChatArgs),
    /// Serve the HTTP, SSE, and WebSocket API for IDEs, web UIs, and scripts.
    Serve(ServeArgs),
    /// List saved sessions, most recently updated first.
    Sessions {
        /// Include the sessions of sub-agents.
        #[arg(long)]
        all: bool,
    },
    /// Display a saved session transcript.
    Show { session: SessionRef },
    /// Write a session transcript as Markdown or JSON, with secrets redacted.
    Export {
        session: SessionRef,
        /// Output format.
        #[arg(long, value_enum, default_value_t = ExportFormat::Markdown)]
        format: ExportFormat,
        /// Include the full event log, not only the conversation.
        #[arg(long)]
        events: bool,
        /// Write to this file instead of standard output.
        #[arg(long, short = 'o', value_name = "FILE")]
        output: Option<PathBuf>,
    },
    /// Permanently delete a saved session.
    Delete { session: SessionRef },
    /// Copy a session so the original and the copy can continue separately.
    Fork { session: SessionRef },
    /// Check a session's event log for corruption and internal consistency.
    Verify { session: SessionRef },
    /// List per-run file checkpoints for this workspace.
    Checkpoints,
    /// Restore files changed by a run, refusing later edits unless forced.
    Rollback {
        checkpoint: RunId,
        /// Overwrite changes made after the agent run.
        #[arg(long)]
        force: bool,
    },
    /// Check local workspace, storage, and provider configuration.
    Doctor,
    /// List the models in the built-in catalog.
    Models,
    /// Inspect and trust Model Context Protocol servers.
    #[command(subcommand)]
    Mcp(McpCommand),
    /// Measure the agent on a suite of tasks with independent verifiers.
    #[command(subcommand)]
    Eval(EvalCommand),
    /// Show the configuration that would be used here, and where each part
    /// comes from, without starting anything.
    Config(ConfigArgs),
    /// Create a starter `.harness/settings.json` and `AGENTS.md` in the workspace.
    Init {
        /// Overwrite files that already exist.
        #[arg(long)]
        force: bool,
    },
    /// Print a shell completion script, e.g. `harness completions zsh`.
    Completions { shell: clap_complete::Shell },
}

/// How much reasoning to request from the model.
#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Reasoning {
    Low,
    Medium,
    High,
    Max,
}

impl From<Reasoning> for harness_provider::ReasoningEffort {
    fn from(level: Reasoning) -> Self {
        match level {
            Reasoning::Low => Self::Low,
            Reasoning::Medium => Self::Medium,
            Reasoning::High => Self::High,
            Reasoning::Max => Self::Max,
        }
    }
}

/// How tightly shell commands are confined.
#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SandboxLevel {
    /// No sandbox.
    Off,
    /// Writes only inside the workspace and a private temporary directory;
    /// network allowed.
    Workspace,
    /// Like `workspace`, with no network access and a read-only `.git`.
    Strict,
    /// No writes at all outside a private temporary directory.
    ReadOnly,
}

#[derive(Clone, Debug, Subcommand)]
pub enum EvalCommand {
    /// Run a suite. Repeating the command with the same --out resumes it.
    Run {
        /// Directory containing `suite.json` and `tasks/`.
        suite: PathBuf,
        /// Where results, reports, and per-attempt artifacts are written.
        #[arg(long, short = 'o')]
        out: PathBuf,
        /// A label for what is being measured, e.g. the model name.
        #[arg(long, default_value = "harness")]
        subject: String,
        /// Attempts per task.
        #[arg(long, default_value_t = 1)]
        attempts: u32,
        /// Attempts running at once.
        #[arg(long, default_value_t = 1)]
        parallel: usize,
        /// Run only this task. Repeatable.
        #[arg(long = "task", value_name = "ID")]
        tasks: Vec<String>,
        /// Override every task's time limit, in seconds.
        #[arg(long, value_name = "SECS")]
        timeout: Option<u64>,
        /// Keep the workspaces of failed attempts for inspection.
        #[arg(long)]
        keep_failed: bool,
        /// Replay each task's scripted reference solution instead of calling
        /// a model: an offline regression test of the harness itself.
        #[arg(long, conflicts_with_all = ["model", "provider"])]
        reference: bool,
        /// Model to evaluate, as `provider/model`.
        #[arg(long, short = 'm')]
        model: Option<String>,
        /// Model provider.
        #[arg(long)]
        provider: Option<String>,
    },
    /// Re-render REPORT.md from a run directory's results.
    Report { run: PathBuf },
    /// Compare two runs of the same suite, task by task.
    Compare {
        baseline: PathBuf,
        candidate: PathBuf,
        /// Where the comparison is written.
        #[arg(long, short = 'o')]
        out: PathBuf,
        /// Significance level for the paired test.
        #[arg(long, default_value_t = 0.05)]
        alpha: f64,
    },
}

#[derive(Clone, Debug, Subcommand)]
pub enum McpCommand {
    /// Start the configured servers and report their state and tools.
    List,
    /// Approve a server defined by this project so it may be started.
    Trust { name: String },
    /// Withdraw the approval of a project server.
    Untrust { name: String },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum)]
pub enum ExportFormat {
    Markdown,
    Json,
}

/// A session named on the command line: a full id, or any unique prefix of
/// one, such as the short id `harness sessions` prints.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SessionRef(pub String);

impl std::str::FromStr for SessionRef {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let text = text.trim();
        let hex = text.strip_prefix("ses_").unwrap_or(text).replace('-', "");
        if hex.is_empty() || hex.len() > 32 || !hex.chars().all(|c| c.is_ascii_hexdigit()) {
            return Err(format!(
                "`{text}` is not a session id; use an id or id prefix from `harness sessions`"
            ));
        }
        Ok(Self(hex.to_ascii_lowercase()))
    }
}

impl SessionRef {
    /// The one session among `known` that this reference names.
    pub fn resolve(&self, known: impl IntoIterator<Item = SessionId>) -> Result<SessionId, String> {
        let matches: Vec<SessionId> = known
            .into_iter()
            .filter(|id| id.into_uuid().simple().to_string().starts_with(&self.0))
            .collect();
        match matches.as_slice() {
            [id] => Ok(*id),
            [] => Err(format!("no session matches `{}`", self.0)),
            many => Err(format!(
                "`{}` matches {} sessions; use more characters of the id",
                self.0,
                many.len()
            )),
        }
    }
}

/// Options shared by every command that drives the agent.
#[derive(Clone, Debug, Default, Args)]
pub struct AgentArgs {
    /// Model to use, as `provider/model` (for example `anthropic/claude-fable-5-2`)
    /// or a bare model name together with --provider.
    #[arg(long, short = 'm', env = "HARNESS_MODEL")]
    pub model: Option<String>,
    /// Model provider, e.g. anthropic, openai, gemini, openrouter, ollama, or mock
    /// (`harness doctor` lists all). Detected from the configured API keys when omitted.
    #[arg(long, env = "HARNESS_PROVIDER")]
    pub provider: Option<String>,
    /// How much the agent may do without asking: plan, ask, accept-edits, or auto.
    #[arg(long, env = "HARNESS_MODE", value_name = "MODE")]
    pub mode: Option<PermissionMode>,
    /// Always allow tool calls matching this rule, e.g. `bash(cargo test*)`. Repeatable.
    #[arg(long = "allow", value_name = "RULE")]
    pub allow: Vec<String>,
    /// Always ask before tool calls matching this rule. Repeatable.
    #[arg(long = "ask", value_name = "RULE")]
    pub ask: Vec<String>,
    /// Never allow tool calls matching this rule, e.g. `write_file(*.env)`. Repeatable.
    #[arg(long = "deny", value_name = "RULE")]
    pub deny: Vec<String>,
    /// Resume this session instead of creating a new one.
    #[arg(long, short = 'r', value_name = "SESSION", conflicts_with = "continue_last")]
    pub resume: Option<SessionRef>,
    /// Resume the most recent session for this workspace.
    #[arg(long = "continue", short = 'c')]
    pub continue_last: bool,
    /// Maximum model/tool iterations per run.
    #[arg(long)]
    pub max_steps: Option<usize>,
    /// Maximum tokens requested per model completion.
    #[arg(long)]
    pub max_output_tokens: Option<u32>,
    /// Disable the automatic per-run file checkpoint.
    #[arg(long)]
    pub no_checkpoint: bool,
    /// Ask the model to reason before answering: low, medium, high, or max.
    /// Models that cannot reason ignore it.
    #[arg(long, value_enum, value_name = "EFFORT", env = "HARNESS_REASONING")]
    pub reasoning: Option<Reasoning>,
    /// Size of the model's context window in tokens, for models the built-in
    /// catalog does not know.
    #[arg(long, value_name = "TOKENS")]
    pub context_window: Option<u64>,
    /// Never prune or summarise the conversation; fail when it no longer fits.
    #[arg(long)]
    pub no_compaction: bool,
    /// Confine shell commands with the operating system's sandbox: `workspace`
    /// (writes only inside the workspace), `strict` (also no network and a
    /// read-only .git), or `read-only`. Off by default.
    #[arg(long, value_enum, value_name = "LEVEL")]
    pub sandbox: Option<SandboxLevel>,
    /// An extra directory sandboxed commands may write to. Repeatable.
    #[arg(long = "sandbox-writable", value_name = "DIR")]
    pub sandbox_writable: Vec<PathBuf>,
    /// Do not start the MCP servers configured in mcp.json files.
    #[arg(long)]
    pub no_mcp: bool,
    /// Start language servers: adds code-navigation tools and appends new
    /// compiler errors to the result of every edit.
    #[arg(long)]
    pub lsp: bool,
    /// Do not offer the model sub-agents to delegate to.
    #[arg(long)]
    pub no_subagents: bool,
    /// Append text to the system prompt.
    #[arg(long, value_name = "TEXT")]
    pub append_system_prompt: Option<String>,
}

#[derive(Clone, Debug, Args)]
pub struct RunArgs {
    /// Task for the agent. Use `-` to read it from standard input.
    pub prompt: String,
    /// Print every event as one JSON object per line while the run is in
    /// progress, ending with a `result` line. For programmatic consumers.
    #[arg(long, conflicts_with = "json")]
    pub stream_json: bool,
    #[command(flatten)]
    pub agent: AgentArgs,
}

#[derive(Clone, Debug, Default, Args)]
pub struct ConfigArgs {
    #[command(flatten)]
    pub agent: AgentArgs,
}

#[derive(Clone, Debug, Default, Args)]
pub struct TuiArgs {
    #[command(flatten)]
    pub agent: AgentArgs,
    /// Colour theme: dark, light, or no-color. Defaults to HARNESS_THEME, and
    /// to no-color when NO_COLOR is set.
    #[arg(long)]
    pub theme: Option<harness_tui::ThemeName>,
    /// Do not capture the mouse (keeps the terminal's own text selection).
    #[arg(long)]
    pub no_mouse: bool,
}

#[derive(Clone, Debug, Default, Args)]
pub struct ServeArgs {
    #[command(flatten)]
    pub agent: AgentArgs,
    /// Address to listen on. Defaults to HARNESS_SERVER_BIND, then
    /// 127.0.0.1:4096. Binding a non-loopback address requires
    /// HARNESS_SERVER_TOKEN.
    #[arg(long, value_name = "ADDR")]
    pub bind: Option<std::net::SocketAddr>,
}

#[derive(Clone, Debug, Default, Args)]
pub struct ChatArgs {
    /// Optional first message.
    pub prompt: Option<String>,
    #[command(flatten)]
    pub agent: AgentArgs,
}

#[cfg(test)]
mod tests {
    use clap::CommandFactory;

    use super::*;

    #[test]
    fn command_definition_is_internally_consistent() {
        Cli::command().debug_assert();
    }

    #[test]
    fn bare_invocation_has_no_subcommand() {
        let cli = Cli::try_parse_from(["harness"]).unwrap();
        assert!(cli.command.is_none());
    }

    #[test]
    fn run_parses_modes_rules_and_resume_flags() {
        let cli = Cli::try_parse_from([
            "harness",
            "run",
            "fix it",
            "--mode",
            "accept-edits",
            "--allow",
            "bash(cargo test*)",
            "--allow",
            "bash(ls*)",
            "--deny",
            "write_file(*.env)",
            "-c",
            "-m",
            "openai/gpt-x",
        ])
        .unwrap();
        let Some(Command::Run(run)) = cli.command else { panic!("expected run") };
        assert_eq!(run.prompt, "fix it");
        assert_eq!(run.agent.mode, Some(PermissionMode::AcceptEdits));
        assert_eq!(run.agent.allow.len(), 2);
        assert_eq!(run.agent.deny, ["write_file(*.env)"]);
        assert!(run.agent.continue_last);
        assert_eq!(run.agent.model.as_deref(), Some("openai/gpt-x"));
    }

    #[test]
    fn session_references_accept_full_ids_and_unique_prefixes() {
        let first = SessionId::new();
        let second = SessionId::new();
        let known = [first, second];
        let simple = first.into_uuid().simple().to_string();
        for spelling in [first.to_string(), simple.clone(), first.into_uuid().to_string()] {
            let reference: SessionRef = spelling.parse().unwrap();
            assert_eq!(reference.resolve(known), Ok(first), "{spelling}");
        }
        let short: SessionRef = first.short().parse().unwrap();
        assert_eq!(short.resolve(known), Ok(first));
        assert!(short.resolve([second]).unwrap_err().contains("no session matches"));
        // A prefix shared by several sessions is ambiguous, not a guess.
        let twin = SessionId::from(uuid_with_prefix(&simple[..8]));
        assert!(short.resolve([first, twin]).unwrap_err().contains("matches 2 sessions"));
        for bad in ["", "ses_", "not-hex", "zzzz", &"a".repeat(33)] {
            assert!(bad.parse::<SessionRef>().is_err(), "{bad:?}");
        }
    }

    fn uuid_with_prefix(prefix: &str) -> uuid::Uuid {
        let padded = format!("{prefix}{}", "f".repeat(32 - prefix.len()));
        uuid::Uuid::parse_str(&padded).unwrap()
    }

    #[test]
    fn resume_and_continue_conflict() {
        let id = harness_core::SessionId::new().to_string();
        assert!(Cli::try_parse_from(["harness", "run", "x", "-c", "--resume", &id]).is_err());
    }

    #[test]
    fn unknown_modes_are_rejected_with_the_valid_choices() {
        let error = Cli::try_parse_from(["harness", "run", "x", "--mode", "chaos"]).unwrap_err();
        assert!(error.to_string().contains("accept-edits"));
    }
}
