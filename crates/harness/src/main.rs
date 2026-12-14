//! The `harness` command-line interface.

mod app;
mod approval;
mod chat;
mod cli;
mod config;
mod eval;
mod extensions;
mod input;
mod integrations;
mod manage;
mod provider;
mod render;
mod sandbox;
mod serve;
mod setup;
mod tui;

use std::{
    io::{IsTerminal, Read},
    process::ExitCode,
};

use anyhow::{Context, Result, anyhow};
use clap::Parser;
use harness_core::{FinishReason, SessionId};
use harness_runtime::{PermissionMode, RunReport, RuntimeError, Steering};
use serde_json::json;
use tracing_subscriber::EnvFilter;

use crate::{
    app::{App, Frontend, default_data_dir},
    cli::{Cli, Command, RunArgs, TuiArgs},
    render::{EventSink, JsonLines, Renderer},
};

#[tokio::main]
async fn main() -> ExitCode {
    let cli = Cli::parse();
    init_logging(cli.verbose);
    match execute(cli).await {
        Ok(code) => code,
        Err(error) => {
            eprintln!("error: {error:#}");
            ExitCode::FAILURE
        }
    }
}

/// Exit status for a run that stopped at a limit instead of finishing.
///
/// Not 2: the argument parser exits 2 on usage errors, and a script that
/// resumes on "stopped at a limit" must not mistake a typo for it.
const EXIT_INCOMPLETE: u8 = 3;
/// Exit status for a cancelled run, matching the shell convention for SIGINT.
const EXIT_CANCELLED: u8 = 130;

async fn execute(cli: Cli) -> Result<ExitCode> {
    let data_dir = cli.data_dir.clone().unwrap_or_else(default_data_dir);
    let workspace = cli.workspace.as_path();
    // A bare `harness` is `harness tui`; parse it as such so the environment
    // variables behind the flags (HARNESS_MODEL, HARNESS_MODE, …) apply.
    let command = match cli.command {
        Some(command) => command,
        None => Command::Tui(default_tui_args()?),
    };
    match command {
        Command::Tui(args) => {
            if cli.json {
                return Err(anyhow!("--json needs a one-shot command: use `harness run`"));
            }
            if !(std::io::stdin().is_terminal() && std::io::stdout().is_terminal()) {
                return Err(anyhow!(
                    "the terminal UI needs a terminal; use `harness run \"task\"` in scripts"
                ));
            }
            let bridge = tui::ApprovalBridge::new();
            let frontend = Frontend::Custom(bridge.clone());
            let app = App::build(workspace, data_dir, &args.agent, frontend).await?;
            let outcome = tui::run(&app, &args.agent, bridge, args.theme, !args.no_mouse).await;
            app.shutdown().await;
            outcome
        }
        Command::Run(args) => return run(workspace, data_dir, args, cli.json).await,
        Command::Chat(args) => {
            if cli.json {
                return Err(anyhow!("--json needs a one-shot command: use `harness run`"));
            }
            let app = App::build(workspace, data_dir, &args.agent, Frontend::Plain).await?;
            if !app.interactive && args.prompt.is_none() {
                return Err(anyhow!(
                    "interactive chat needs a terminal; use `harness run \"task\"` in scripts"
                ));
            }
            let outcome = chat::run(&app, &args.agent, args.prompt).await;
            app.shutdown().await;
            outcome
        }
        Command::Serve(args) => {
            if cli.json {
                return Err(anyhow!("--json does not apply to `harness serve`"));
            }
            if args.agent.resume.is_some() || args.agent.continue_last {
                return Err(anyhow!(
                    "--resume and --continue do not apply to `harness serve`; clients choose \
                     sessions through the API (`GET /v1/sessions`, `POST /v1/sessions/{{id}}/runs`)"
                ));
            }
            serve::run(workspace, data_dir, args).await
        }
        Command::Sessions { all } => manage::sessions(&data_dir, all, cli.json).await,
        Command::Show { session } => {
            let id = manage::resolve(&data_dir, &session).await?;
            manage::show(&data_dir, id, cli.json).await
        }
        Command::Export { session, format, events, output } => {
            let id = manage::resolve(&data_dir, &session).await?;
            manage::export(&data_dir, id, format, events, output.as_deref()).await
        }
        Command::Delete { session } => {
            let id = manage::resolve(&data_dir, &session).await?;
            manage::delete(&data_dir, id).await
        }
        Command::Fork { session } => {
            let id = manage::resolve(&data_dir, &session).await?;
            manage::fork(&data_dir, id, cli.json).await
        }
        Command::Verify { session } => {
            let id = manage::resolve(&data_dir, &session).await?;
            return manage::verify(&data_dir, id, cli.json).await;
        }
        Command::Checkpoints => manage::checkpoints(workspace, &data_dir, cli.json).await,
        Command::Rollback { checkpoint, force } => {
            manage::rollback(workspace, &data_dir, checkpoint, force, cli.json).await
        }
        Command::Doctor => manage::doctor(workspace, &data_dir, cli.json).await,
        Command::Models => manage::models(cli.json),
        Command::Mcp(command) => manage::mcp(workspace, &data_dir, command, cli.json).await,
        Command::Eval(command) => return eval::run(command).await,
        Command::Config(args) => setup::show_config(workspace, &data_dir, &args.agent, cli.json),
        Command::Init { force } => setup::init(workspace, force),
        Command::Completions { shell } => {
            let mut command = <Cli as clap::CommandFactory>::command();
            clap_complete::generate(shell, &mut command, "harness", &mut std::io::stdout());
            Ok(())
        }
    }
    .map(|()| ExitCode::SUCCESS)
}

async fn run(
    workspace: &std::path::Path,
    data_dir: std::path::PathBuf,
    args: RunArgs,
    as_json: bool,
) -> Result<ExitCode> {
    if as_json && args.stream_json {
        return Err(anyhow!("--json and --stream-json cannot be used together"));
    }
    let prompt = read_prompt(&args.prompt)?;
    let quiet = as_json || args.stream_json;
    let frontend = if quiet { Frontend::Quiet } else { Frontend::Plain };
    let app = App::build(workspace, data_dir, &args.agent, frontend).await?;
    let mut session = app.open_session(&args.agent).await?;
    let session_id = session.id;
    let mut sink: Option<Box<dyn EventSink>> = if args.stream_json {
        Some(Box::new(JsonLines))
    } else if as_json {
        None
    } else {
        Some(Box::new(Renderer::new(app.style, app.selection.pricing)))
    };
    if !quiet {
        eprintln!(
            "{}",
            app.style.dim(&format!(
                "session {} · {} · mode {}",
                session_id.short(),
                app.selection.label(),
                app.agent.permissions().mode()
            ))
        );
        let needs_approval =
            !matches!(app.agent.permissions().mode(), PermissionMode::Auto | PermissionMode::Plan);
        if !app.interactive && needs_approval {
            eprintln!(
                "{} no terminal to approve tool calls: edits and commands will be refused. \
                 Pass --mode accept-edits or --mode auto to pre-approve them.",
                app.style.yellow("note:")
            );
        }
    }
    let outcome = app.run_prompt(&mut session, prompt, Steering::new(), sink.as_deref_mut()).await;
    app.shutdown().await;
    let report = match outcome {
        Ok(report) => report,
        Err(RuntimeError::Cancelled) => {
            if !quiet {
                eprintln!("{}", app.style.dim("cancelled"));
            }
            return Ok(ExitCode::from(EXIT_CANCELLED));
        }
        Err(error) => return Err(anyhow!(error)),
    };
    if as_json {
        println!("{}", serde_json::to_string_pretty(&report_json(session_id, &report))?);
    } else if args.stream_json {
        let mut result = report_json(session_id, &report);
        result["type"] = json!("result");
        println!("{result}");
    }
    Ok(match report.reason {
        FinishReason::Completed => ExitCode::SUCCESS,
        _ => ExitCode::from(EXIT_INCOMPLETE),
    })
}

/// The options of `harness tui` with no arguments, including any that come
/// from environment variables.
fn default_tui_args() -> Result<TuiArgs> {
    match Cli::try_parse_from(["harness", "tui"])?.command {
        Some(Command::Tui(args)) => Ok(args),
        _ => Ok(TuiArgs::default()),
    }
}

/// The prompt argument, or all of standard input when it is `-`.
fn read_prompt(argument: &str) -> Result<String> {
    let prompt = if argument == "-" {
        let mut text = String::new();
        std::io::stdin().read_to_string(&mut text).context("read the prompt from stdin")?;
        text
    } else {
        argument.to_owned()
    };
    if prompt.trim().is_empty() {
        return Err(anyhow!("the prompt is empty"));
    }
    Ok(prompt)
}

fn report_json(session: SessionId, report: &RunReport) -> serde_json::Value {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blank_prompts_are_rejected() {
        assert!(read_prompt("  ").is_err());
        assert_eq!(read_prompt("do it").unwrap(), "do it");
    }
}
