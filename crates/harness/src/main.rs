use std::{
    io::Write,
    path::{Path, PathBuf},
    process::ExitCode,
    sync::Arc,
};

use anyhow::{Context, Result, anyhow};
use clap::{Args, Parser, Subcommand, ValueEnum};
use harness_core::{Event, EventKind, RunId, RuntimeConfig, SessionId};
use harness_provider::{AnthropicProvider, ModelProvider, OpenAiProvider, ScriptedProvider};
use harness_runtime::{Agent, FileSessionStore, RunReport, SessionStore};
use harness_tools::{Checkpoint, Workspace, standard_registry};
use serde_json::json;
use tokio::{signal, sync::broadcast::error::RecvError};
use tokio_util::sync::CancellationToken;
use tracing_subscriber::EnvFilter;

#[derive(Debug, Parser)]
#[command(name = "harness", version, about = "A fast, safe, inspectable coding-agent harness")]
struct Cli {
    /// Workspace used for new sessions.
    #[arg(long, global = true, default_value = ".")]
    workspace: PathBuf,
    /// Directory containing Harness state (defaults to ~/.harness).
    #[arg(long, global = true, env = "HARNESS_DATA_DIR")]
    data_dir: Option<PathBuf>,
    /// Emit machine-readable results instead of interactive output.
    #[arg(long, global = true)]
    json: bool,
    /// Increase diagnostic logging (-v or -vv). Logs always go to stderr.
    #[arg(short, long, global = true, action = clap::ArgAction::Count)]
    verbose: u8,
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Start or resume a coding-agent run.
    Run(RunArgs),
    /// List saved sessions, most recently updated first.
    Sessions,
    /// Display a saved session transcript.
    Show { session: SessionId },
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
}

#[derive(Clone, Debug, Args)]
struct RunArgs {
    /// Task for the agent to accomplish.
    prompt: String,
    /// Resume this session instead of creating a new one.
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
    /// Disable the automatic per-run file checkpoint.
    #[arg(long)]
    no_checkpoint: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum)]
enum ProviderKind {
    Mock,
    Openai,
    Anthropic,
}

#[tokio::main]
async fn main() -> ExitCode {
    let cli = Cli::parse();
    init_logging(cli.verbose);
    match execute(cli).await {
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
    match &cli.command {
        Command::Run(args) => run(&cli, store, args.clone(), &data_dir).await,
        Command::Sessions => sessions(&cli, store).await,
        Command::Show { session } => show(&cli, store, *session).await,
        Command::Checkpoints => checkpoints(&cli, &data_dir).await,
        Command::Rollback { checkpoint, force } => {
            rollback(&cli, &data_dir, *checkpoint, *force).await
        }
        Command::Doctor => doctor(&cli, &data_dir).await,
    }
}

async fn run(
    cli: &Cli,
    store: Arc<FileSessionStore>,
    args: RunArgs,
    data_dir: &Path,
) -> Result<()> {
    let model = args.model.unwrap_or_else(|| match args.provider {
        ProviderKind::Mock => "mock".into(),
        ProviderKind::Openai => "gpt-4.1-mini".into(),
        ProviderKind::Anthropic => "claude-sonnet-4-5".into(),
    });
    let config = RuntimeConfig {
        model,
        max_steps: args.max_steps.unwrap_or(32),
        max_output_tokens: args.max_output_tokens.unwrap_or(16_384),
        ..RuntimeConfig::default()
    };
    let provider = make_provider(args.provider)?;
    let mut agent = Agent::new(provider, store.clone(), standard_registry(), config);
    if !args.no_checkpoint {
        agent = agent.with_checkpoint_root(data_dir.join("checkpoints"));
    }
    let mut session = match args.session {
        Some(id) => store.load(id).await.with_context(|| format!("load session {id}"))?,
        None => agent.create_session(cli.workspace.clone()).await?,
    };
    if !cli.json {
        eprintln!("session {} ({})", session.id, session.id.short());
    }
    let session_id = session.id;
    let mut events = agent.subscribe();
    let cancellation = CancellationToken::new();
    let run_cancellation = cancellation.clone();
    let run = agent.run(&mut session, args.prompt, run_cancellation);
    tokio::pin!(run);
    let mut interrupted = false;
    let result = loop {
        tokio::select! {
            biased;
            signal = signal::ctrl_c() => {
                signal.context("listen for Ctrl-C")?;
                if interrupted {
                    return Err(anyhow!("second interrupt; abandoning run future"));
                }
                interrupted = true;
                cancellation.cancel();
                if !cli.json {
                    eprintln!("\ncancelling; waiting for durable shutdown (Ctrl-C again to abandon)");
                }
            }
            event = events.recv() => {
                match event {
                    Ok(event) => if !cli.json { print_event(&event)?; },
                    Err(RecvError::Lagged(count)) => if !cli.json {
                        eprintln!("warning: display lagged by {count} events; replay the session to inspect all output");
                    },
                    Err(RecvError::Closed) => {}
                }
            }
            result = &mut run => break result,
        }
    };
    let report = result.map_err(|error| anyhow!(error))?;
    if cli.json {
        println!("{}", serde_json::to_string_pretty(&report_json(&session_id, &report))?);
    } else {
        println!();
    }
    Ok(())
}

fn make_provider(kind: ProviderKind) -> Result<Arc<dyn ModelProvider>> {
    match kind {
        ProviderKind::Mock => Ok(Arc::new(ScriptedProvider::text(
            "Harness is operational. This is the deterministic offline provider; use --provider openai and set OPENAI_API_KEY for live coding runs.",
        ))),
        ProviderKind::Openai => {
            Ok(Arc::new(OpenAiProvider::from_env().map_err(|error| anyhow!(error))?))
        }
        ProviderKind::Anthropic => {
            Ok(Arc::new(AnthropicProvider::from_env().map_err(|error| anyhow!(error))?))
        }
    }
}

async fn sessions(cli: &Cli, store: Arc<FileSessionStore>) -> Result<()> {
    let sessions = store.list().await?;
    if cli.json {
        let sessions = sessions
            .iter()
            .map(|session| {
                json!({
                    "id": session.id,
                    "title": session.title,
                    "status": session.status,
                    "updated_at": session.updated_at,
                    "message_count": session.message_count,
                })
            })
            .collect::<Vec<_>>();
        println!("{}", serde_json::to_string_pretty(&sessions)?);
        return Ok(());
    }
    if sessions.is_empty() {
        println!("No sessions yet. Start one with `harness run \"your task\"`.");
        return Ok(());
    }
    for session in sessions {
        println!(
            "{}\t{:?}\t{} messages\t{}\t{}",
            session.id.short(),
            session.status,
            session.message_count,
            session.updated_at.format("%Y-%m-%d %H:%M:%S"),
            session.title,
        );
    }
    Ok(())
}

async fn show(cli: &Cli, store: Arc<FileSessionStore>, id: SessionId) -> Result<()> {
    let session = store.load(id).await?;
    if cli.json {
        println!("{}", serde_json::to_string_pretty(&session)?);
        return Ok(());
    }
    println!("{}\t{}\t{}", session.id, session.title, session.workspace.display());
    for message in session.messages {
        println!("\n[{:?}] {}", message.role, message.text());
        for call in message.tool_calls {
            println!("  tool {} {}", call.name, call.arguments);
        }
    }
    Ok(())
}

async fn checkpoints(cli: &Cli, data_dir: &Path) -> Result<()> {
    let workspace = Workspace::new(&cli.workspace).map_err(|error| anyhow!(error))?;
    let checkpoints = Checkpoint::list(data_dir.join("checkpoints"), &workspace)
        .await
        .map_err(|error| anyhow!(error))?;
    if cli.json {
        println!("{}", serde_json::to_string_pretty(&checkpoints)?);
        return Ok(());
    }
    if checkpoints.is_empty() {
        println!("No checkpoints for {}.", workspace.root().display());
        return Ok(());
    }
    for checkpoint in checkpoints {
        println!(
            "{}\t{} files\t{}",
            checkpoint.id,
            checkpoint.file_count,
            checkpoint.updated_at.format("%Y-%m-%d %H:%M:%S"),
        );
    }
    Ok(())
}

async fn rollback(cli: &Cli, data_dir: &Path, id: RunId, force: bool) -> Result<()> {
    let workspace = Workspace::new(&cli.workspace).map_err(|error| anyhow!(error))?;
    let report = Checkpoint::restore(data_dir.join("checkpoints"), &workspace, id, force)
        .await
        .map_err(|error| anyhow!(error))?;
    if cli.json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else if report.restored.is_empty() {
        println!("Checkpoint {id} contains no file changes.");
    } else {
        println!("Restored {} file(s) from {id}:", report.restored.len());
        for path in report.restored {
            println!("  {path}");
        }
    }
    Ok(())
}

async fn doctor(cli: &Cli, data_dir: &Path) -> Result<()> {
    let workspace = std::fs::canonicalize(&cli.workspace)
        .with_context(|| format!("canonicalize workspace {}", cli.workspace.display()))?;
    let metadata = tokio::fs::metadata(data_dir)
        .await
        .with_context(|| format!("access data directory {}", data_dir.display()))?;
    let report = json!({
        "workspace": workspace,
        "workspace_is_directory": workspace.is_dir(),
        "data_dir": data_dir,
        "data_dir_is_directory": metadata.is_dir(),
        "openai_key_configured": std::env::var_os("OPENAI_API_KEY").is_some(),
        "openai_base_url": std::env::var("OPENAI_BASE_URL").unwrap_or_else(|_| "https://api.openai.com/v1".into()),
        "anthropic_key_configured": std::env::var_os("ANTHROPIC_API_KEY").is_some(),
        "version": env!("CARGO_PKG_VERSION"),
    });
    if cli.json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        println!("workspace: {}", workspace.display());
        println!("data directory: {}", data_dir.display());
        println!(
            "OpenAI credentials: {}",
            if report["openai_key_configured"] == true { "configured" } else { "not configured" }
        );
        println!(
            "Anthropic credentials: {}",
            if report["anthropic_key_configured"] == true {
                "configured"
            } else {
                "not configured"
            }
        );
        println!("Harness: {}", env!("CARGO_PKG_VERSION"));
    }
    Ok(())
}

fn print_event(event: &Event) -> Result<()> {
    match &event.kind {
        EventKind::TextDelta { delta, .. } => {
            print!("{delta}");
            std::io::stdout().flush().context("flush streamed response")?;
        }
        EventKind::ToolCallStarted(call) => {
            let arguments = call.arguments.to_string();
            let excerpt = arguments.chars().take(240).collect::<String>();
            eprintln!("\n→ {} {}", call.name, excerpt);
        }
        EventKind::ToolCallFinished(result) => {
            eprintln!(
                "  {} in {} ms{}",
                if result.is_error { "failed" } else { "completed" },
                result.duration.as_millis(),
                if result.truncated { " (output truncated)" } else { "" },
            );
            if result.is_error {
                eprintln!("  {}", result.output.chars().take(500).collect::<String>());
            }
        }
        EventKind::Warning { message } | EventKind::Error { message, .. } => {
            eprintln!("warning: {message}");
        }
        EventKind::RunFinished { usage, .. } => {
            eprintln!(
                "\nusage: {} input, {} output, {} cached tokens",
                usage.input_tokens, usage.output_tokens, usage.cache_read_tokens
            );
        }
        _ => {}
    }
    Ok(())
}

fn report_json(session: &SessionId, report: &RunReport) -> serde_json::Value {
    json!({
        "session_id": session,
        "run_id": report.run_id,
        "checkpoint_id": report.checkpoint_id,
        "finish_reason": report.reason,
        "steps": report.steps,
        "response": report.response,
        "usage": report.usage,
    })
}

fn default_data_dir() -> PathBuf {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".harness")
}

fn init_logging(verbosity: u8) {
    let default = match verbosity {
        0 => "warn",
        1 => "harness=info,harness_runtime=info",
        _ => "harness=debug,harness_runtime=debug,harness_provider=debug",
    };
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(default));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .with_target(verbosity > 1)
        .try_init();
}
