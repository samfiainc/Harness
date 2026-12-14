//! The line-oriented interactive session.

use anyhow::{Result, anyhow};
use harness_core::{RunId, Session};
use harness_runtime::{PermissionMode, RuntimeError, Steering};
use harness_tools::{Checkpoint, Workspace};

use crate::{
    app::App,
    cli::AgentArgs,
    render::{Renderer, format_tokens, format_usage_and_cost},
};

/// What the user typed at the prompt.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Line {
    Empty,
    Prompt(String),
    Help,
    Quit,
    New,
    Status,
    /// `/mode` shows the mode; `/mode <name>` changes it.
    Mode(Option<String>),
    Undo,
    Unknown(String),
}

/// Parse one line of chat input.
#[must_use]
pub fn parse_line(line: &str) -> Line {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return Line::Empty;
    }
    let Some(command) = trimmed.strip_prefix('/') else {
        return Line::Prompt(trimmed.to_owned());
    };
    let (name, argument) = match command.split_once(char::is_whitespace) {
        Some((name, rest)) => (name, Some(rest.trim()).filter(|rest| !rest.is_empty())),
        None => (command, None),
    };
    match name.to_ascii_lowercase().as_str() {
        "help" | "?" => Line::Help,
        "quit" | "exit" | "q" => Line::Quit,
        "new" | "clear" => Line::New,
        "status" | "cost" | "usage" => Line::Status,
        "mode" => Line::Mode(argument.map(str::to_owned)),
        "undo" | "rollback" => Line::Undo,
        // A path such as `/usr/bin` is a prompt, not a command.
        _ if name.contains('/') => Line::Prompt(trimmed.to_owned()),
        _ => Line::Unknown(name.to_owned()),
    }
}

const HELP: &str = "\
Commands
  /help            show this help
  /mode [name]     show or set the permission mode: plan, ask, accept-edits, auto
  /status          session, model, and token usage
  /undo            restore the files changed by the last run
  /new             start a fresh session
  /quit            leave (Ctrl-D also works)
While the agent is working, Ctrl-C cancels the run.";

/// Run the interactive loop until the user quits or input ends.
pub async fn run(app: &App, args: &AgentArgs, first_prompt: Option<String>) -> Result<()> {
    let style = app.style;
    let mut session = app.open_session(args).await?;
    let mut renderer = Renderer::new(style, app.selection.pricing);
    let mut last_checkpoint: Option<RunId> = None;
    eprintln!(
        "{} {} · {} · mode {} · session {}",
        style.bold("harness"),
        env!("CARGO_PKG_VERSION"),
        app.selection.label(),
        app.agent.permissions().mode(),
        session.id.short(),
    );
    eprintln!("{}", style.dim("Type a task, or /help for commands."));

    let mut pending = first_prompt;
    let mut expanded_command = false;
    loop {
        let line = match pending.take() {
            Some(prompt) => prompt,
            None => match app.input.read_line(format!("\n{} ", style.cyan("›"))).await {
                Some(line) => line,
                None => break,
            },
        };
        // An expanded custom command is always a prompt, even if its
        // template happens to start with a slash.
        let parsed = if std::mem::take(&mut expanded_command) {
            Line::Prompt(line.clone())
        } else {
            parse_line(&line)
        };
        match parsed {
            Line::Empty => {}
            Line::Quit => break,
            Line::Help => {
                eprintln!("{HELP}");
                if !app.commands.is_empty() {
                    eprintln!("Custom commands");
                    for command in app.commands.commands() {
                        eprintln!("  /{:<15} {}", command.name, command.description);
                    }
                }
            }
            Line::Unknown(name) => match app.commands.expand_input(line.trim(), &app.workspace) {
                Some(Ok(expanded)) => {
                    for warning in &expanded.warnings {
                        eprintln!("{} {warning}", style.yellow("warning:"));
                    }
                    pending = Some(expanded.prompt);
                    expanded_command = true;
                }
                Some(Err(error)) => eprintln!("{} /{name}: {error}", style.red("error:")),
                None => eprintln!("{} unknown command /{name}; try /help", style.yellow("?")),
            },
            Line::New => {
                session = app.agent.create_session(app.workspace.clone()).await?;
                app.agent.permissions().clear_grants();
                last_checkpoint = None;
                eprintln!("started session {}", session.id.short());
            }
            Line::Status => print_status(app, &session),
            Line::Mode(None) => eprintln!("mode: {}", app.agent.permissions().mode()),
            Line::Mode(Some(name)) => match name.parse::<PermissionMode>() {
                Ok(mode) => {
                    app.agent.permissions().set_mode(mode);
                    eprintln!("mode: {mode}");
                }
                Err(error) => eprintln!("{} {error}", style.red("error:")),
            },
            Line::Undo => match last_checkpoint.take() {
                Some(id) => undo(app, id).await,
                None => eprintln!("nothing to undo in this session yet"),
            },
            Line::Prompt(prompt) => {
                let outcome = app
                    .run_prompt(&mut session, prompt, Steering::new(), Some(&mut renderer))
                    .await;
                match outcome {
                    Ok(report) => last_checkpoint = report.checkpoint_id.or(last_checkpoint),
                    Err(RuntimeError::Cancelled) => eprintln!("{}", style.dim("cancelled")),
                    // The session stays usable after a failed run; say what
                    // happened and keep the conversation open.
                    Err(error) => eprintln!("{} {error}", style.red("error:")),
                }
            }
        }
    }
    eprintln!("{}", style.dim(&format!("resume with: harness chat --resume {}", session.id)));
    Ok(())
}

fn print_status(app: &App, session: &Session) {
    eprintln!("session   {} ({})", session.id, session.title);
    eprintln!("model     {}", app.selection.label());
    eprintln!("mode      {}", app.agent.permissions().mode());
    eprintln!("workspace {}", session.workspace.display());
    eprintln!("messages  {}", session.messages.len());
    eprintln!("tokens    {}", format_usage_and_cost(session.usage, app.selection.pricing));
    if let Some(window) = app.selection.context_window {
        eprintln!("context   {} token window", format_tokens(window.into()));
    }
    let grants = app.agent.permissions().grants();
    if !grants.is_empty() {
        let rules: Vec<String> = grants.iter().map(ToString::to_string).collect();
        eprintln!("allowed   {}", rules.join(", "));
    }
}

async fn undo(app: &App, id: RunId) {
    let restored = async {
        let workspace = Workspace::new(&app.workspace).map_err(|error| anyhow!(error))?;
        Checkpoint::restore(app.data_dir.join("checkpoints"), &workspace, id, false)
            .await
            .map_err(|error| anyhow!(error))
    }
    .await;
    match restored {
        Ok(report) if report.restored.is_empty() => eprintln!("the last run changed no files"),
        Ok(report) => {
            eprintln!("restored {} file(s):", report.restored.len());
            for path in report.restored {
                eprintln!("  {path}");
            }
        }
        Err(error) => eprintln!("{} {error:#}", app.style.red("error:")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines_parse_into_prompts_and_commands() {
        let cases = [
            ("", Line::Empty),
            ("   \n", Line::Empty),
            ("fix the bug\n", Line::Prompt("fix the bug".into())),
            ("/help", Line::Help),
            ("/?", Line::Help),
            ("/QUIT", Line::Quit),
            ("/exit", Line::Quit),
            ("/new", Line::New),
            ("/cost", Line::Status),
            ("/mode", Line::Mode(None)),
            ("/mode   auto ", Line::Mode(Some("auto".into()))),
            ("/undo", Line::Undo),
            ("/frobnicate now", Line::Unknown("frobnicate".into())),
            ("/usr/bin/env is missing", Line::Prompt("/usr/bin/env is missing".into())),
        ];
        for (input, expected) in cases {
            assert_eq!(parse_line(input), expected, "{input:?}");
        }
    }
}
