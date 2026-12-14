//! Slash commands: the registry, the parser, and the seam for runtime-backed commands.

use std::fmt;

use async_trait::async_trait;
use harness_core::Session;
use harness_runtime::PermissionMode;

use crate::ThemeName;

/// The file format `/export` writes.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ExportFormat {
    #[default]
    Markdown,
    Json,
}

impl ExportFormat {
    /// The file extension, without the dot.
    #[must_use]
    pub const fn extension(self) -> &'static str {
        match self {
            Self::Markdown => "md",
            Self::Json => "json",
        }
    }
}

impl fmt::Display for ExportFormat {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Markdown => "markdown",
            Self::Json => "json",
        })
    }
}

/// What `/copy` puts on the clipboard.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum CopyTarget {
    /// The whole last response, as Markdown source.
    #[default]
    Response,
    /// The last fenced code block the model wrote, without its fence.
    Code,
}

/// A parsed slash command.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Command {
    /// Show key bindings and commands.
    Help,
    /// Clear the visible transcript (the session itself is untouched).
    Clear,
    /// Start a fresh session in the same workspace.
    New,
    /// Open the session picker.
    Sessions,
    /// Show the current model, or switch to the named one.
    Model(Option<String>),
    /// Show the permission mode, or switch to the named one.
    Mode(Option<PermissionMode>),
    /// Collapse or expand the task list panel.
    Tasks,
    /// Write the session transcript to a file in the workspace.
    Export(ExportFormat),
    /// Copy the session and continue in the copy.
    Fork,
    /// Show model, mode, session, workspace, usage, and session grants.
    Status,
    /// List the approvals remembered for this session, or forget them.
    Permissions { clear: bool },
    /// Summarise the conversation to free context, with optional focus instructions.
    Compact(Option<String>),
    /// Show the workspace's uncommitted changes.
    Diff,
    /// Roll the workspace back to the last checkpoint.
    Undo,
    /// Show token usage and estimated cost.
    Cost,
    /// Copy the last assistant message, or its last code block, to the clipboard.
    Copy(CopyTarget),
    /// Leave the application.
    Quit,
    /// Switch theme, or cycle to the next one.
    Theme(Option<ThemeName>),
}

impl Command {
    /// The registry entry describing this command.
    #[must_use]
    pub fn spec(&self) -> &'static CommandSpec {
        let name = match self {
            Self::Help => "help",
            Self::Clear => "clear",
            Self::New => "new",
            Self::Sessions => "sessions",
            Self::Model(_) => "model",
            Self::Mode(_) => "mode",
            Self::Tasks => "tasks",
            Self::Export(_) => "export",
            Self::Fork => "fork",
            Self::Status => "status",
            Self::Permissions { .. } => "permissions",
            Self::Compact(_) => "compact",
            Self::Diff => "diff",
            Self::Undo => "undo",
            Self::Cost => "cost",
            Self::Copy(_) => "copy",
            Self::Quit => "quit",
            Self::Theme(_) => "theme",
        };
        COMMANDS.iter().find(|spec| spec.name == name).unwrap_or(&COMMANDS[0])
    }

    /// Whether the command needs the runtime and is therefore routed to the
    /// [`CommandHandler`] rather than handled by the interface itself.
    #[must_use]
    pub const fn needs_runtime(&self) -> bool {
        matches!(self, Self::Model(Some(_)) | Self::Compact(_) | Self::Undo)
    }

    /// Whether the command may only run while no agent run is active.
    #[must_use]
    pub const fn requires_idle(&self) -> bool {
        matches!(
            self,
            Self::New
                | Self::Sessions
                | Self::Model(Some(_))
                | Self::Compact(_)
                | Self::Undo
                | Self::Export(_)
                | Self::Fork
        )
    }
}

impl fmt::Display for Command {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "/{}", self.spec().name)
    }
}

/// Static description of one command, used for parsing, completion, and help.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CommandSpec {
    pub name: &'static str,
    pub aliases: &'static [&'static str],
    /// Argument placeholder shown in help, e.g. `[name]`; empty when there is none.
    pub argument: &'static str,
    pub summary: &'static str,
}

impl CommandSpec {
    #[must_use]
    pub fn usage(&self) -> String {
        if self.argument.is_empty() {
            format!("/{}", self.name)
        } else {
            format!("/{} {}", self.name, self.argument)
        }
    }
}

/// Every slash command, in the order shown by `/help` and the completion popup.
pub const COMMANDS: &[CommandSpec] = &[
    CommandSpec {
        name: "help",
        aliases: &["?"],
        argument: "",
        summary: "Show key bindings and commands",
    },
    CommandSpec {
        name: "clear",
        aliases: &[],
        argument: "",
        summary: "Clear the visible transcript",
    },
    CommandSpec {
        name: "new",
        aliases: &[],
        argument: "",
        summary: "Start a new session in this workspace",
    },
    CommandSpec {
        name: "sessions",
        aliases: &["resume"],
        argument: "",
        summary: "Pick a session to resume",
    },
    CommandSpec {
        name: "fork",
        aliases: &[],
        argument: "",
        summary: "Copy this session and continue in the copy",
    },
    CommandSpec {
        name: "export",
        aliases: &[],
        argument: "[markdown|json]",
        summary: "Write the transcript to a file in the workspace",
    },
    CommandSpec {
        name: "status",
        aliases: &[],
        argument: "",
        summary: "Show model, mode, session, usage, and grants",
    },
    CommandSpec {
        name: "permissions",
        aliases: &[],
        argument: "[clear]",
        summary: "List or clear this session's remembered approvals",
    },
    CommandSpec {
        name: "model",
        aliases: &[],
        argument: "[name]",
        summary: "Show or switch the model",
    },
    CommandSpec {
        name: "mode",
        aliases: &[],
        argument: "[plan|ask|accept-edits|auto]",
        summary: "Show or switch the permission mode",
    },
    CommandSpec {
        name: "tasks",
        aliases: &["todos"],
        argument: "",
        summary: "Collapse or expand the task list",
    },
    CommandSpec {
        name: "compact",
        aliases: &[],
        argument: "[focus]",
        summary: "Summarise the conversation to free context",
    },
    CommandSpec {
        name: "diff",
        aliases: &[],
        argument: "",
        summary: "Show uncommitted workspace changes",
    },
    CommandSpec {
        name: "undo",
        aliases: &["rewind"],
        argument: "",
        summary: "Roll back to the last checkpoint",
    },
    CommandSpec {
        name: "cost",
        aliases: &["usage"],
        argument: "",
        summary: "Show token usage and estimated cost",
    },
    CommandSpec {
        name: "copy",
        aliases: &[],
        argument: "[code]",
        summary: "Copy the last response, or its last code block",
    },
    CommandSpec {
        name: "theme",
        aliases: &[],
        argument: "[dark|light|no-color]",
        summary: "Switch the colour theme",
    },
    CommandSpec { name: "quit", aliases: &["exit", "q"], argument: "", summary: "Exit Harness" },
];

/// Why input beginning with `/` could not be turned into a [`Command`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum CommandError {
    /// No command has this name. `suggestion` is the closest registered name, if any.
    Unknown { name: String, suggestion: Option<&'static str> },
    /// The command takes no argument but one was given.
    UnexpectedArgument { command: &'static str, argument: String },
    /// The argument was not acceptable.
    InvalidArgument { command: &'static str, message: String },
}

impl fmt::Display for CommandError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unknown { name, suggestion: Some(suggestion) } => {
                write!(formatter, "unknown command /{name} — did you mean /{suggestion}?")
            }
            Self::Unknown { name, suggestion: None } => {
                write!(formatter, "unknown command /{name} — type /help to list commands")
            }
            Self::UnexpectedArgument { command, argument } => {
                write!(formatter, "/{command} takes no argument (got `{argument}`)")
            }
            Self::InvalidArgument { command, message } => {
                write!(formatter, "/{command}: {message}")
            }
        }
    }
}

impl std::error::Error for CommandError {}

/// Whether submitted input should be treated as a slash command rather than a prompt.
///
/// Input such as `/usr/bin/env is missing` is a prompt: a command name is a single word
/// of letters (or `?`) directly after the slash.
#[must_use]
pub fn is_command(input: &str) -> bool {
    let Some(rest) = input.trim_start().strip_prefix('/') else { return false };
    let name = rest.split_whitespace().next().unwrap_or("");
    !rest.starts_with(char::is_whitespace)
        && !name.is_empty()
        && (name == "?"
            || name.chars().all(|character| character.is_ascii_alphabetic() || character == '-'))
}

/// Parses input for which [`is_command`] holds.
pub fn parse(input: &str) -> Result<Command, CommandError> {
    let rest = input.trim().trim_start_matches('/');
    let (name, argument) = match rest.split_once(char::is_whitespace) {
        Some((name, argument)) => (name, argument.trim()),
        None => (rest, ""),
    };
    let lowered = name.to_ascii_lowercase();
    let Some(spec) = find(&lowered) else {
        return Err(CommandError::Unknown { name: name.to_owned(), suggestion: suggest(&lowered) });
    };
    let argument_text = (!argument.is_empty()).then(|| argument.to_owned());
    let no_argument = |command: Command| match &argument_text {
        Some(argument) => {
            Err(CommandError::UnexpectedArgument { command: spec.name, argument: argument.clone() })
        }
        None => Ok(command),
    };
    match spec.name {
        "help" => no_argument(Command::Help),
        "clear" => no_argument(Command::Clear),
        "new" => no_argument(Command::New),
        "sessions" => no_argument(Command::Sessions),
        "model" => Ok(Command::Model(argument_text)),
        "mode" => match argument_text {
            None => Ok(Command::Mode(None)),
            Some(name) => name.parse().map(|mode| Command::Mode(Some(mode))).map_err(
                |error: harness_runtime::PermissionError| CommandError::InvalidArgument {
                    command: "mode",
                    message: error.to_string(),
                },
            ),
        },
        "compact" => Ok(Command::Compact(argument_text)),
        "tasks" => no_argument(Command::Tasks),
        "fork" => no_argument(Command::Fork),
        "status" => no_argument(Command::Status),
        "export" => match argument_text.as_deref().map(str::to_ascii_lowercase).as_deref() {
            None | Some("markdown" | "md") => Ok(Command::Export(ExportFormat::Markdown)),
            Some("json") => Ok(Command::Export(ExportFormat::Json)),
            Some(other) => Err(CommandError::InvalidArgument {
                command: "export",
                message: format!("unknown format `{other}`; expected markdown or json"),
            }),
        },
        "permissions" => match argument_text.as_deref().map(str::to_ascii_lowercase).as_deref() {
            None | Some("list") => Ok(Command::Permissions { clear: false }),
            Some("clear" | "reset") => Ok(Command::Permissions { clear: true }),
            Some(other) => Err(CommandError::InvalidArgument {
                command: "permissions",
                message: format!("unknown action `{other}`; expected nothing or `clear`"),
            }),
        },
        "diff" => no_argument(Command::Diff),
        "undo" => no_argument(Command::Undo),
        "cost" => no_argument(Command::Cost),
        "copy" => match argument_text.as_deref().map(str::to_ascii_lowercase).as_deref() {
            None | Some("response" | "all") => Ok(Command::Copy(CopyTarget::Response)),
            Some("code" | "block") => Ok(Command::Copy(CopyTarget::Code)),
            Some(other) => Err(CommandError::InvalidArgument {
                command: "copy",
                message: format!("unknown target `{other}`; expected nothing or `code`"),
            }),
        },
        "quit" => no_argument(Command::Quit),
        _ => match argument_text {
            None => Ok(Command::Theme(None)),
            Some(name) => name.parse().map(|theme| Command::Theme(Some(theme))).map_err(|error| {
                CommandError::InvalidArgument { command: "theme", message: error.to_string() }
            }),
        },
    }
}

fn find(name: &str) -> Option<&'static CommandSpec> {
    COMMANDS.iter().find(|spec| spec.name == name || spec.aliases.contains(&name))
}

/// Whether `name` (without the slash, any case) is a built-in command or alias.
#[must_use]
pub(crate) fn is_builtin(name: &str) -> bool {
    find(&name.to_ascii_lowercase()).is_some()
}

/// The word directly after a leading slash: the name a custom command is looked up
/// by. `None` when the input does not start with `/name`.
#[must_use]
pub(crate) fn slash_word(input: &str) -> Option<&str> {
    let rest = input.trim_start().strip_prefix('/')?;
    let name = rest.split_whitespace().next()?;
    (!rest.starts_with(char::is_whitespace)).then_some(name)
}

/// Slash commands supplied by the host (for example prompt templates from
/// `.harness/commands`). They expand to a prompt that is sent to the model; built-in
/// commands with the same name take precedence.
pub trait CustomCommands: Send + Sync {
    /// The available commands as `(name, description)`, names without the slash.
    fn list(&self) -> Vec<(String, String)>;

    /// Expands a submitted line such as `/review src/lib.rs` into the prompt to send.
    /// `None` means the line names no custom command; `Err` explains why a known
    /// command could not be expanded (for example a missing argument).
    fn expand(&self, line: &str) -> Option<Result<String, String>>;
}

/// Commands whose name or alias starts with `prefix`, in registry order.
#[must_use]
pub fn matching(prefix: &str) -> Vec<&'static CommandSpec> {
    let prefix = prefix.to_ascii_lowercase();
    COMMANDS
        .iter()
        .filter(|spec| {
            spec.name.starts_with(&prefix)
                || spec.aliases.iter().any(|alias| alias.starts_with(&prefix))
        })
        .collect()
}

/// The registered name closest to a mistyped one (edit distance at most two).
fn suggest(name: &str) -> Option<&'static str> {
    COMMANDS
        .iter()
        .map(|spec| (edit_distance(name, spec.name), spec.name))
        .filter(|(distance, _)| *distance <= 2)
        .min_by_key(|(distance, _)| *distance)
        .map(|(_, name)| name)
}

/// Edit distance in which swapping two neighbouring letters counts as one edit, the
/// most common typo (`/modle`).
fn edit_distance(left: &str, right: &str) -> usize {
    let left: Vec<char> = left.chars().take(32).collect();
    let right: Vec<char> = right.chars().take(32).collect();
    let mut before: Vec<usize> = Vec::new();
    let mut previous: Vec<usize> = (0..=right.len()).collect();
    for (left_index, left_character) in left.iter().enumerate() {
        let mut row = vec![left_index + 1; right.len() + 1];
        for (right_index, right_character) in right.iter().enumerate() {
            let substitution =
                previous[right_index] + usize::from(left_character != right_character);
            let mut best =
                substitution.min(previous[right_index + 1] + 1).min(row[right_index] + 1);
            if left_index > 0
                && right_index > 0
                && *left_character == right[right_index - 1]
                && left[left_index - 1] == *right_character
            {
                best = best.min(before[right_index - 1] + 1);
            }
            row[right_index + 1] = best;
        }
        before = std::mem::replace(&mut previous, row);
    }
    previous[right.len()]
}

/// The result of asking the runtime to carry out a command.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum CommandOutcome {
    /// The command ran. `message` is shown to the user; `reload` asks the interface to
    /// re-read the session's event history because the conversation changed.
    Completed { message: Option<String>, reload: bool },
    /// The runtime cannot perform this command (yet).
    NotAvailable,
    /// The command was attempted and failed.
    Failed(String),
}

/// The seam through which runtime-backed commands (`/model <name>`, `/compact`, `/undo`)
/// are executed. The interface calls it only while no run is active and passes the
/// session it owns, so an implementation may mutate it (switch its model, replace its
/// messages with a summary) before returning.
#[async_trait]
pub trait CommandHandler: Send + Sync {
    async fn execute(&self, command: &Command, session: &mut Session) -> CommandOutcome;
}

/// The default handler: every runtime-backed command reports that it is not available.
#[derive(Clone, Copy, Debug, Default)]
pub struct UnavailableCommands;

#[async_trait]
impl CommandHandler for UnavailableCommands {
    async fn execute(&self, _command: &Command, _session: &mut Session) -> CommandOutcome {
        CommandOutcome::NotAvailable
    }
}

/// The notice shown when the runtime does not support a command.
#[must_use]
pub fn not_available_message(command: &Command) -> String {
    format!("{command} is not available: this build's runtime does not support it yet")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_registered_command_parses_and_maps_back_to_its_spec() {
        for spec in COMMANDS {
            let command = parse(&format!("/{}", spec.name)).unwrap();
            assert_eq!(command.spec(), spec);
            assert_eq!(command.to_string(), format!("/{}", spec.name));
            for alias in spec.aliases {
                assert_eq!(parse(&format!("/{alias}")).unwrap(), command);
            }
            assert!(!spec.summary.is_empty());
            assert!(spec.usage().starts_with('/'));
        }
        let mut names: Vec<&str> = COMMANDS
            .iter()
            .flat_map(|spec| std::iter::once(spec.name).chain(spec.aliases.iter().copied()))
            .collect();
        let total = names.len();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), total, "names and aliases are unique");
    }

    #[test]
    fn arguments_are_parsed_and_validated() {
        assert_eq!(parse("/model  claude-opus  "), Ok(Command::Model(Some("claude-opus".into()))));
        assert_eq!(parse("/MODEL"), Ok(Command::Model(None)));
        assert_eq!(
            parse("/compact keep the API notes"),
            Ok(Command::Compact(Some("keep the API notes".into())))
        );
        assert_eq!(parse("/theme light"), Ok(Command::Theme(Some(ThemeName::Light))));
        assert_eq!(parse("/theme"), Ok(Command::Theme(None)));
        assert_eq!(parse("/mode"), Ok(Command::Mode(None)));
        assert_eq!(parse("/mode AUTO"), Ok(Command::Mode(Some(PermissionMode::Auto))));
        assert_eq!(
            parse("/mode accept-edits"),
            Ok(Command::Mode(Some(PermissionMode::AcceptEdits)))
        );
        let error = parse("/mode reckless").unwrap_err();
        assert!(error.to_string().contains("expected plan, ask, accept-edits, or auto"), "{error}");
        assert_eq!(parse("/export"), Ok(Command::Export(ExportFormat::Markdown)));
        assert_eq!(parse("/export JSON"), Ok(Command::Export(ExportFormat::Json)));
        assert_eq!(parse("/export md"), Ok(Command::Export(ExportFormat::Markdown)));
        assert!(
            parse("/export pdf").unwrap_err().to_string().contains("expected markdown or json")
        );
        assert_eq!(
            (ExportFormat::Json.extension(), ExportFormat::Json.to_string()),
            ("json", "json".to_owned())
        );
        assert_eq!(parse("/permissions"), Ok(Command::Permissions { clear: false }));
        assert_eq!(parse("/permissions clear"), Ok(Command::Permissions { clear: true }));
        assert!(parse("/permissions grant").unwrap_err().to_string().contains("`clear`"));
        assert_eq!(parse("/copy"), Ok(Command::Copy(CopyTarget::Response)));
        assert_eq!(parse("/copy code"), Ok(Command::Copy(CopyTarget::Code)));
        assert!(parse("/copy everything").unwrap_err().to_string().contains("`code`"));
        assert_eq!(parse("/fork"), Ok(Command::Fork));
        assert_eq!(parse("/status"), Ok(Command::Status));
        assert!(matches!(
            parse("/theme neon"),
            Err(CommandError::InvalidArgument { command: "theme", .. })
        ));
        assert_eq!(
            parse("/quit now"),
            Err(CommandError::UnexpectedArgument { command: "quit", argument: "now".into() })
        );
    }

    #[test]
    fn unknown_commands_suggest_the_nearest_name() {
        let error = parse("/modle").unwrap_err();
        assert_eq!(
            error,
            CommandError::Unknown { name: "modle".into(), suggestion: Some("model") }
        );
        assert!(error.to_string().contains("did you mean /model"));
        assert_eq!(edit_distance("modle", "model"), 1, "a transposition is one edit");
        assert_eq!(edit_distance("", "abc"), 3);
        assert_eq!(edit_distance("kitten", "sitting"), 3);
        let error = parse("/zzzzzzzz").unwrap_err();
        assert!(error.to_string().contains("/help"));
    }

    #[test]
    fn paths_and_prose_are_not_commands() {
        assert!(is_command("/help"));
        assert!(is_command("  /theme dark"));
        assert!(is_command("/?"));
        assert!(is_command("/unknowncommand"));
        assert!(!is_command("/usr/bin/env is missing"));
        assert!(!is_command("/ leading slash"));
        assert!(!is_command("/"));
        assert!(!is_command("/tmp2 x"));
        assert!(!is_command("what does /help do"));
    }

    #[test]
    fn slash_words_identify_custom_command_candidates() {
        assert_eq!(slash_word("/review src/lib.rs"), Some("review"));
        assert_eq!(slash_word("  /team:deploy_v2"), Some("team:deploy_v2"));
        assert_eq!(slash_word("/usr/bin/env is missing"), Some("usr/bin/env"));
        assert_eq!(slash_word("/ leading"), None);
        assert_eq!(slash_word("/"), None);
        assert_eq!(slash_word("plain"), None);
        assert!(is_builtin("HELP") && is_builtin("resume") && !is_builtin("review"));
    }

    #[test]
    fn prefix_matching_covers_aliases_in_registry_order() {
        let names =
            |prefix: &str| matching(prefix).iter().map(|spec| spec.name).collect::<Vec<_>>();
        assert_eq!(names("c"), ["clear", "compact", "cost", "copy"]);
        assert_eq!(names("re"), ["sessions", "undo"]);
        assert_eq!(names("").len(), COMMANDS.len());
        assert!(names("zz").is_empty());
    }

    #[test]
    fn runtime_and_idle_requirements_are_classified() {
        assert!(Command::Undo.needs_runtime());
        assert!(Command::Compact(None).needs_runtime());
        assert!(Command::Model(Some("x".into())).needs_runtime());
        assert!(!Command::Model(None).needs_runtime());
        assert!(!Command::Diff.needs_runtime());
        assert!(Command::New.requires_idle());
        assert!(
            Command::Fork.requires_idle() && Command::Export(ExportFormat::Json).requires_idle()
        );
        assert!(!Command::Status.requires_idle());
        assert!(!Command::Permissions { clear: true }.requires_idle());
        assert!(!Command::Help.requires_idle());
        assert!(!Command::Model(None).requires_idle());
    }

    #[tokio::test]
    async fn the_default_handler_reports_commands_as_not_available() {
        let mut session = Session::new("/workspace".into(), "mock");
        for command in [Command::Undo, Command::Compact(None), Command::Model(Some("m".into()))] {
            let outcome = UnavailableCommands.execute(&command, &mut session).await;
            assert_eq!(outcome, CommandOutcome::NotAvailable);
            let message = not_available_message(&command);
            assert!(message.contains("not available"), "{message}");
            assert!(message.starts_with(&command.to_string()));
        }
    }
}
