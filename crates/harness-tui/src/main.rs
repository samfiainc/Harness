use std::{path::PathBuf, process::ExitCode, sync::Arc};

use anyhow::{Context, Result, anyhow};
use clap::{Parser, ValueEnum};
use harness_core::{RuntimeConfig, SessionId};
use harness_provider::{AnthropicProvider, ModelProvider, OpenAiProvider, ScriptedProvider};
use harness_runtime::{Agent, FileSessionStore, SessionStore};
use harness_tools::standard_registry;
use harness_tui::{CheckpointCommands, ThemeName, TuiOptions};

#[derive(Debug, Parser)]
#[command(name = "harness-tui", version, about = "Interactive terminal interface for Harness")]
struct Cli {
    /// Workspace used for new sessions.
    #[arg(long, default_value = ".")]
    workspace: PathBuf,
    /// Directory containing Harness state (defaults to ~/.harness).
    #[arg(long, env = "HARNESS_DATA_DIR")]
    data_dir: Option<PathBuf>,
    /// Resume this session and replay its durable transcript.
    #[arg(long)]
    session: Option<SessionId>,
    /// Model provider. The scripted provider is deterministic and offline.
    #[arg(long, value_enum, default_value_t = ProviderKind::Mock)]
    provider: ProviderKind,
    /// Exact model identifier (or set HARNESS_MODEL).
    #[arg(long, env = "HARNESS_MODEL")]
    model: Option<String>,
    /// Maximum model/tool iterations before stopping.
    #[arg(long)]
    max_steps: Option<usize>,
    /// Maximum tokens requested per model completion.
    #[arg(long)]
    max_output_tokens: Option<u32>,
    /// Colour theme: dark, light, or no-color. Defaults to HARNESS_THEME, and to
    /// no-color when NO_COLOR is set.
    #[arg(long)]
    theme: Option<ThemeName>,
    /// The model's context window in tokens, to show context usage.
    #[arg(long)]
    context_window: Option<u64>,
    /// Do not capture the mouse (keeps the terminal's own text selection).
    #[arg(long)]
    no_mouse: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum)]
enum ProviderKind {
    Mock,
    Openai,
    Anthropic,
}

#[tokio::main]
async fn main() -> ExitCode {
    match execute(Cli::parse()).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("error: {error:#}");
            ExitCode::FAILURE
        }
    }
}

async fn execute(cli: Cli) -> Result<()> {
    let data_dir = cli.data_dir.clone().unwrap_or_else(default_data_dir);
    let store = Arc::new(
        FileSessionStore::new(data_dir.join("sessions"))
            .await
            .with_context(|| format!("open session store at {}", data_dir.display()))?,
    );
    let model = cli.model.unwrap_or_else(|| match cli.provider {
        ProviderKind::Mock => "mock".into(),
        ProviderKind::Openai => "gpt-4.1-mini".into(),
        ProviderKind::Anthropic => "claude-sonnet-4-5".into(),
    });
    let config = RuntimeConfig {
        model,
        max_steps: cli.max_steps.unwrap_or(32),
        max_output_tokens: cli.max_output_tokens.unwrap_or(16_384),
        ..RuntimeConfig::default()
    };
    // Per-run file checkpoints back the /undo command.
    let checkpoints = data_dir.join("checkpoints");
    let agent =
        Agent::new(make_provider(cli.provider)?, store.clone(), standard_registry(), config)
            .with_checkpoint_root(&checkpoints);
    let session = match cli.session {
        Some(id) => store.load(id).await.with_context(|| format!("load session {id}"))?,
        None => agent.create_session(cli.workspace).await?,
    };
    let options = TuiOptions::default()
        .with_theme(cli.theme)
        .with_data_dir(data_dir)
        .with_context_window(cli.context_window)
        .with_mouse(!cli.no_mouse)
        .with_command_handler(Arc::new(CheckpointCommands::new(checkpoints)));
    harness_tui::run(agent, session, options).await
}

fn make_provider(kind: ProviderKind) -> Result<Arc<dyn ModelProvider>> {
    match kind {
        ProviderKind::Mock => Ok(Arc::new(ScriptedProvider::text(
            "Harness TUI is operational. This deterministic offline response confirms streaming, rendering, and session persistence.",
        ))),
        ProviderKind::Openai => {
            Ok(Arc::new(OpenAiProvider::from_env().map_err(|error| anyhow!(error))?))
        }
        ProviderKind::Anthropic => {
            Ok(Arc::new(AnthropicProvider::from_env().map_err(|error| anyhow!(error))?))
        }
    }
}

fn default_data_dir() -> PathBuf {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".harness")
}
