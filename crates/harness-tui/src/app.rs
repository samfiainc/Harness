//! The thin async shell: owns the terminal, the agent, and background tasks, and moves
//! data between them and the pure [`AppState`].

use std::{
    fmt, io,
    path::{Path, PathBuf},
    process::Stdio,
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, anyhow};
use chrono_free::relative_age;
use crossterm::event::EventStream;
use futures::StreamExt;
use harness_core::{Event, ModelPricing, Session, SessionId};
use harness_runtime::{Agent, PermissionMode, RunReport, RuntimeError};
use ratatui::{Terminal, backend::CrosstermBackend};
use tokio::{
    io::AsyncReadExt,
    sync::{broadcast, broadcast::error::RecvError, mpsc},
};
use tokio_util::sync::CancellationToken;

use crate::{
    AppState, ApprovalResponder, Command, CommandHandler, CommandOutcome, CopyTarget,
    CustomCommands, ExportFormat, NoticeLevel, Overlay, PromptHistory, RunState, SessionChoice,
    SessionPicker, Submission, ThemeName, TranscriptView, UnavailableCommands,
    UnconfiguredApprovals, clipboard, commands, completion, gitinfo, history,
    keys::{self, Action},
    terminal::{self, TerminalGuard},
    ui,
};

/// Redraws are coalesced to at most this rate (60 frames per second).
const FRAME_INTERVAL: Duration = Duration::from_micros(16_667);
/// Session grants listed by `/status` and `/permissions` before the rest are counted.
const MAX_LISTED_GRANTS: usize = 50;
/// Custom commands taken from the host.
const MAX_CUSTOM_COMMANDS: usize = 500;
/// File names `/export` tries before giving up on finding an unused one.
const MAX_EXPORT_NAMES: usize = 1_000;
/// Appended to the title of a forked session so the picker can tell the two apart.
const FORK_SUFFIX: &str = " (fork)";
/// Bytes of `git diff` output shown by `/diff`.
const MAX_DIFF_BYTES: u64 = 256 * 1024;
/// How long `/diff` waits for git.
const DIFF_TIMEOUT: Duration = Duration::from_secs(15);

/// Configuration for [`run`]. Start from [`TuiOptions::default`] and override fields, or
/// use the builder-style methods.
#[derive(Clone)]
pub struct TuiOptions {
    /// Theme to start with; `None` resolves `NO_COLOR` and `HARNESS_THEME`.
    pub theme: Option<ThemeName>,
    /// Directory for interface state (prompt history). `None` keeps history in memory.
    pub data_dir: Option<PathBuf>,
    /// Pricing for the session's model, enabling the cost estimate.
    pub pricing: Option<ModelPricing>,
    /// The model's context window in tokens, enabling the context usage estimate.
    pub context_window: Option<u64>,
    /// Capture the mouse (wheel scrolling, click to expand). Disable to keep the
    /// terminal's native text selection.
    pub mouse: bool,
    /// Prompts kept in history.
    pub history_limit: usize,
    /// Executes runtime-backed slash commands (`/model <name>`, `/compact`, `/undo`).
    pub command_handler: Arc<dyn CommandHandler>,
    /// Receives the user's tool approval decisions.
    pub approval_responder: Arc<dyn ApprovalResponder>,
    /// Slash commands supplied by the host (for example `.harness/commands`), offered
    /// in the completion popup and expanded into prompts.
    pub custom_commands: Option<Arc<dyn CustomCommands>>,
}

impl Default for TuiOptions {
    fn default() -> Self {
        Self {
            theme: None,
            data_dir: None,
            pricing: None,
            context_window: None,
            mouse: true,
            history_limit: history::DEFAULT_HISTORY_LIMIT,
            command_handler: Arc::new(UnavailableCommands),
            approval_responder: Arc::new(UnconfiguredApprovals),
            custom_commands: None,
        }
    }
}

impl fmt::Debug for TuiOptions {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("TuiOptions")
            .field("theme", &self.theme)
            .field("data_dir", &self.data_dir)
            .field("pricing", &self.pricing)
            .field("context_window", &self.context_window)
            .field("mouse", &self.mouse)
            .field("history_limit", &self.history_limit)
            .field("custom_commands", &self.custom_commands.is_some())
            .finish_non_exhaustive()
    }
}

impl TuiOptions {
    #[must_use]
    pub fn with_theme(mut self, theme: Option<ThemeName>) -> Self {
        self.theme = theme;
        self
    }

    #[must_use]
    pub fn with_data_dir(mut self, data_dir: impl Into<PathBuf>) -> Self {
        self.data_dir = Some(data_dir.into());
        self
    }

    #[must_use]
    pub fn with_pricing(mut self, pricing: Option<ModelPricing>) -> Self {
        self.pricing = pricing;
        self
    }

    #[must_use]
    pub fn with_context_window(mut self, tokens: Option<u64>) -> Self {
        self.context_window = tokens;
        self
    }

    #[must_use]
    pub fn with_mouse(mut self, mouse: bool) -> Self {
        self.mouse = mouse;
        self
    }

    #[must_use]
    pub fn with_command_handler(mut self, handler: Arc<dyn CommandHandler>) -> Self {
        self.command_handler = handler;
        self
    }

    #[must_use]
    pub fn with_approval_responder(mut self, responder: Arc<dyn ApprovalResponder>) -> Self {
        self.approval_responder = responder;
        self
    }

    #[must_use]
    pub fn with_custom_commands(mut self, commands: Arc<dyn CustomCommands>) -> Self {
        self.custom_commands = Some(commands);
        self
    }
}

/// Decides when to draw: at most once per frame interval, and only after a change.
#[derive(Clone, Copy, Debug)]
pub(crate) struct FrameScheduler {
    interval: Duration,
    dirty: bool,
    last_draw: Option<Instant>,
}

impl FrameScheduler {
    pub(crate) const fn new(interval: Duration) -> Self {
        Self { interval, dirty: true, last_draw: None }
    }

    /// Notes that something visible changed.
    pub(crate) fn request(&mut self) {
        self.dirty = true;
    }

    /// When the next frame should be drawn, or `None` if nothing changed.
    pub(crate) fn deadline(&self, now: Instant) -> Option<Instant> {
        self.dirty.then(|| self.last_draw.map_or(now, |last| (last + self.interval).max(now)))
    }

    pub(crate) fn drawn(&mut self, now: Instant) {
        self.dirty = false;
        self.last_draw = Some(now);
    }
}

/// Results delivered to the event loop by background tasks.
enum Background {
    RunFinished { session: Box<Session>, result: std::result::Result<RunReport, RuntimeError> },
    CommandFinished { session: Box<Session>, command: Command, outcome: CommandOutcome },
    Workspace { root: PathBuf, files: Vec<String>, branch: Option<String> },
    Diff(std::result::Result<String, String>),
    HistoryWriteFailed(String),
}

/// What the loop should do after handling something.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Flow {
    Continue,
    /// Clear the terminal before the next frame.
    Repaint,
    Suspend,
    Quit,
}

struct ActiveRun {
    /// `None` for a runtime command, which cannot be interrupted.
    cancellation: Option<CancellationToken>,
}

impl Drop for ActiveRun {
    fn drop(&mut self) {
        if let Some(cancellation) = &self.cancellation {
            cancellation.cancel();
        }
    }
}

/// Everything the event loop owns except the terminal, so the whole flow can be driven
/// by tests without one.
struct Shell {
    agent: Agent,
    options: TuiOptions,
    state: AppState,
    view: TranscriptView,
    /// Held here while idle; moved into the task of an active run or command.
    session: Option<Session>,
    active: Option<ActiveRun>,
    background: mpsc::UnboundedSender<Background>,
    history_writer: Option<mpsc::UnboundedSender<String>>,
    /// Escape sequences waiting to be written to the terminal (clipboard).
    terminal_output: Vec<String>,
}

impl Shell {
    fn new(
        agent: Agent,
        session: Session,
        history_events: Vec<Event>,
        options: TuiOptions,
        background: mpsc::UnboundedSender<Background>,
    ) -> Self {
        let mut state = AppState::resume(&session, history_events);
        state.set_theme(ThemeName::from_env(options.theme));
        state.set_pricing(options.pricing);
        state.set_context_window(options.context_window);
        state.set_permission_mode(agent.permissions().mode());
        let mut shell = Self {
            agent,
            options,
            state,
            view: TranscriptView::new(),
            session: Some(session),
            active: None,
            background,
            history_writer: None,
            terminal_output: Vec::new(),
        };
        shell.measure_context();
        shell.refresh_custom_commands();
        shell.refresh_workspace();
        shell
    }

    /// Re-reads the host's custom commands for the completion popup and the help.
    fn refresh_custom_commands(&mut self) {
        if let Some(custom) = &self.options.custom_commands {
            let mut commands = custom.list();
            commands.retain(|(name, _)| !name.is_empty() && !name.contains(char::is_whitespace));
            commands.truncate(MAX_CUSTOM_COMMANDS);
            self.state.set_custom_commands(commands);
        }
    }

    /// Expands a host-supplied slash command and sends the result as a prompt.
    fn run_custom(&mut self, line: String) {
        let expanded =
            self.options.custom_commands.as_ref().and_then(|custom| custom.expand(&line));
        let name = commands::slash_word(&line).unwrap_or_default().to_owned();
        let failure = match expanded {
            Some(Ok(prompt)) if prompt.trim().is_empty() => {
                format!("/{name} expanded to an empty prompt; nothing was sent")
            }
            Some(Ok(prompt)) if prompt.len() > crate::MAX_INPUT_BYTES => format!(
                "/{name} expanded to {} bytes, more than a prompt may hold ({})",
                prompt.len(),
                crate::MAX_INPUT_BYTES
            ),
            Some(Ok(prompt)) => match self.state.submit_prompt(prompt) {
                Submission::Run(prompt) => return self.start_run(prompt),
                Submission::Nothing => String::new(),
                _ => return,
            },
            Some(Err(error)) => format!("/{name}: {error}"),
            None => {
                // The command vanished since it was listed (its file was removed).
                self.refresh_custom_commands();
                format!("/{name} is no longer available")
            }
        };
        if !failure.is_empty() {
            self.state.push_notice(NoticeLevel::Error, failure);
        }
        // Hand the line back so it can be fixed or sent again.
        if self.state.input().is_empty() {
            self.state.input_mut().set(&line);
        }
    }

    /// Measures what would be sent to the model now: the session's model view (the
    /// transcript after compaction), not the whole transcript and not a run's
    /// cumulative usage. Only possible while the shell holds the session.
    fn measure_context(&mut self) {
        if let Some(session) = &self.session {
            let view = harness_runtime::context_view(&session.messages);
            self.state.set_context_view_tokens(harness_context::estimate_messages(&view));
        }
    }

    /// Starts the task that appends prompts to the history file, one at a time and in
    /// order. Returns its handle so shutdown can wait for pending writes.
    fn start_history_writer(&mut self) -> Option<tokio::task::JoinHandle<()>> {
        let path = self.options.data_dir.as_ref()?.join(history::HISTORY_FILE_NAME);
        let limit = self.options.history_limit;
        let (sender, mut receiver) = mpsc::unbounded_channel::<String>();
        let background = self.background.clone();
        self.history_writer = Some(sender);
        Some(tokio::spawn(async move {
            let mut reported = false;
            while let Some(entry) = receiver.recv().await {
                let path = path.clone();
                let written =
                    tokio::task::spawn_blocking(move || history::append(&path, &entry, limit))
                        .await;
                let failure = match written {
                    Ok(Ok(())) => None,
                    Ok(Err(error)) => Some(error.to_string()),
                    Err(error) => Some(error.to_string()),
                };
                if let Some(failure) = failure.filter(|_| !reported) {
                    reported = true;
                    let _ = background.send(Background::HistoryWriteFailed(failure));
                }
            }
        }))
    }

    /// Re-indexes workspace files and re-reads the git branch off the event loop.
    fn refresh_workspace(&self) {
        let root = self.state.workspace().to_path_buf();
        let background = self.background.clone();
        tokio::task::spawn_blocking(move || {
            let files = completion::index_workspace(&root, completion::MAX_INDEXED_FILES);
            let branch = gitinfo::current_branch(&root);
            let _ = background.send(Background::Workspace { root, files, branch });
        });
    }

    fn persist_history(&mut self) {
        for entry in self.state.take_unsaved_history() {
            if let Some(writer) = &self.history_writer {
                let _ = writer.send(entry);
            }
        }
    }

    fn start_run(&mut self, prompt: String) {
        let Some(session) = self.session.take() else {
            self.state.complete_run();
            self.state
                .push_notice(NoticeLevel::Error, "the session is busy; the prompt was not sent");
            return;
        };
        let cancellation = CancellationToken::new();
        let run_cancellation = cancellation.clone();
        let agent = self.agent.clone();
        let background = self.background.clone();
        tokio::spawn(async move {
            let mut session = session;
            let result = agent.run(&mut session, prompt, run_cancellation).await;
            let _ = background.send(Background::RunFinished { session: Box::new(session), result });
        });
        self.active = Some(ActiveRun { cancellation: Some(cancellation) });
    }

    fn on_runtime_event(&mut self, event: Event) -> bool {
        self.state.apply(event)
    }

    async fn on_lag(&mut self, missed: u64) {
        let session_id = self.state.session_id();
        match self.agent.store().events(session_id).await {
            Ok(history) => {
                let running = self.state.run_state();
                self.state.replay(history);
                // The durable log may trail the live run by a few events.
                if running != RunState::Idle && self.active.is_some() {
                    self.state.begin_run();
                }
                self.state.push_notice(
                    NoticeLevel::Warning,
                    format!(
                        "display fell behind by {missed} events; reloaded from the session log"
                    ),
                );
            }
            Err(error) => self.state.push_notice(
                NoticeLevel::Error,
                format!("display fell behind by {missed} events and reloading failed: {error}"),
            ),
        }
    }

    async fn on_background(&mut self, message: Background) {
        match message {
            Background::RunFinished { session, result } => {
                self.state.sync_session(&session);
                self.session = Some(*session);
                self.active = None;
                self.measure_context();
                match result {
                    Ok(_) | Err(RuntimeError::Cancelled) => {}
                    // Provider and protocol failures are already shown from durable
                    // Error events; these are not.
                    Err(
                        error @ (RuntimeError::Store(_)
                        | RuntimeError::InvalidState(_)
                        | RuntimeError::Workspace(_)
                        | RuntimeError::Checkpoint(_)),
                    ) => self.state.push_notice(NoticeLevel::Error, format!("run failed: {error}")),
                    Err(_) => {}
                }
                self.state.complete_run();
                self.refresh_workspace();
                if let Some(prompt) = self.state.next_queued() {
                    self.start_run(prompt);
                }
            }
            Background::CommandFinished { session, command, outcome } => {
                self.state.sync_session(&session);
                let session_id = session.id;
                self.session = Some(*session);
                self.active = None;
                self.state.complete_run();
                match outcome {
                    CommandOutcome::Completed { message, reload } => {
                        if reload {
                            match self.agent.store().events(session_id).await {
                                Ok(events) => self.state.replay(events),
                                Err(error) => self.state.push_notice(
                                    NoticeLevel::Error,
                                    format!("{command} succeeded but reloading the session failed: {error}"),
                                ),
                            }
                            self.refresh_workspace();
                        }
                        let message = message.unwrap_or_else(|| format!("{command} completed"));
                        self.state.push_notice(NoticeLevel::Info, message);
                    }
                    CommandOutcome::NotAvailable => self.state.push_notice(
                        NoticeLevel::Warning,
                        commands::not_available_message(&command),
                    ),
                    CommandOutcome::Failed(error) => {
                        self.state
                            .push_notice(NoticeLevel::Error, format!("{command} failed: {error}"));
                    }
                }
                // A command may have rewritten the conversation (/compact, /undo).
                self.measure_context();
                if let Some(prompt) = self.state.next_queued() {
                    self.start_run(prompt);
                }
            }
            Background::Workspace { root, files, branch } => {
                // Ignore results for a workspace we have since switched away from.
                if root == self.state.workspace() {
                    self.state.set_files(Arc::new(files));
                    self.state.set_git_branch(branch);
                }
            }
            Background::Diff(Ok(diff)) if diff.trim().is_empty() => {
                self.state.push_notice(NoticeLevel::Info, "no uncommitted changes");
            }
            Background::Diff(Ok(diff)) => self.state.push_diff("uncommitted changes", diff),
            Background::Diff(Err(error)) => {
                self.state.push_notice(NoticeLevel::Error, format!("/diff failed: {error}"));
            }
            Background::HistoryWriteFailed(error) => self.state.push_notice(
                NoticeLevel::Warning,
                format!("prompt history could not be saved: {error}"),
            ),
        }
    }

    async fn on_action(&mut self, action: Action) -> Flow {
        match action {
            Action::None => {}
            Action::Run(prompt) => self.start_run(prompt),
            Action::Command(command) => return self.execute(command).await,
            Action::Cancel => match &self.active {
                Some(ActiveRun { cancellation: Some(cancellation) }) => {
                    cancellation.cancel();
                    self.state.cancel();
                }
                Some(ActiveRun { cancellation: None }) => self.state.push_notice(
                    NoticeLevel::Warning,
                    "this command cannot be interrupted; press Ctrl+C again to quit",
                ),
                // The state believes a run is active but no task is behind it.
                None => self.state.complete_run(),
            },
            Action::Quit => return Flow::Quit,
            Action::Approve(response) => {
                if let Err(error) = self.options.approval_responder.respond(response) {
                    self.state.push_notice(
                        NoticeLevel::Error,
                        format!("the approval decision was not delivered: {error}"),
                    );
                }
            }
            Action::OpenSession(id) => self.open_session(id).await,
            Action::Suspend => return Flow::Suspend,
            Action::Redraw => return Flow::Repaint,
            Action::Custom(line) => self.run_custom(line),
            Action::CycleMode => {
                let mode = self.agent.permissions().mode().next();
                self.set_mode(mode);
            }
        }
        Flow::Continue
    }

    async fn execute(&mut self, command: Command) -> Flow {
        match command {
            Command::Quit => return Flow::Quit,
            Command::Help => self.state.set_overlay(Overlay::Help),
            Command::Clear => {
                self.state.clear_transcript();
                return Flow::Repaint;
            }
            Command::Theme(theme) => {
                let theme = theme.unwrap_or_else(|| self.state.theme().name.next());
                self.state.set_theme(theme);
                self.state.push_notice(NoticeLevel::Info, format!("theme: {theme}"));
            }
            Command::Cost => {
                self.state.push_notice(NoticeLevel::Info, ui::cost_report(&self.state))
            }
            Command::Model(None) => {
                let model = self.state.model().to_owned();
                self.state.push_notice(NoticeLevel::Info, format!("model: {model}"));
            }
            Command::Mode(None) => {
                let mode = self.agent.permissions().mode();
                self.state.set_permission_mode(mode);
                self.state.push_notice(
                    NoticeLevel::Info,
                    format!("permission mode: {mode} — {}", mode_summary(mode)),
                );
            }
            Command::Mode(Some(mode)) => {
                self.set_mode(mode);
                self.state.push_notice(
                    NoticeLevel::Info,
                    format!("permission mode: {mode} — {}", mode_summary(mode)),
                );
            }
            Command::Tasks => {
                if self.state.todos().is_empty() {
                    self.state.push_notice(
                        NoticeLevel::Info,
                        "there is no task list yet — the model writes one with todo_write",
                    );
                } else {
                    self.state.toggle_todos();
                }
            }
            Command::Export(format) => self.export(format).await,
            Command::Fork => self.fork().await,
            Command::Status => {
                let report = self.status_report();
                self.state.push_notice(NoticeLevel::Info, report);
            }
            Command::Permissions { clear: false } => {
                let grants = self.agent.permissions().grants();
                let text = if grants.is_empty() {
                    "no approvals are remembered for this session".to_owned()
                } else {
                    let mut text = format!(
                        "Session grants ({}) — tool calls matching these run without asking:",
                        grants.len()
                    );
                    for grant in grants.iter().take(MAX_LISTED_GRANTS) {
                        text.push_str(&format!("\n  {grant}"));
                    }
                    if grants.len() > MAX_LISTED_GRANTS {
                        text.push_str(&format!(
                            "\n  … and {} more",
                            grants.len() - MAX_LISTED_GRANTS
                        ));
                    }
                    text.push_str("\n/permissions clear forgets them");
                    text
                };
                self.state.push_notice(NoticeLevel::Info, text);
            }
            Command::Permissions { clear: true } => {
                let permissions = self.agent.permissions();
                let count = permissions.grants().len();
                permissions.clear_grants();
                self.state.push_notice(
                    NoticeLevel::Info,
                    match count {
                        0 => "there were no session grants to clear".to_owned(),
                        1 => "cleared 1 session grant; that tool call will ask again".to_owned(),
                        count => format!(
                            "cleared {count} session grants; those tool calls will ask again"
                        ),
                    },
                );
            }
            Command::Copy(target) => self.copy(target),
            Command::Diff => self.spawn_diff(),
            Command::Sessions => self.open_picker().await,
            Command::New => self.new_session().await,
            command @ (Command::Model(Some(_)) | Command::Compact(_) | Command::Undo) => {
                self.spawn_runtime_command(command);
            }
        }
        Flow::Continue
    }

    /// Switches the permission mode. It takes effect immediately, including for a run
    /// that is already in progress.
    fn set_mode(&mut self, mode: PermissionMode) {
        self.agent.permissions().set_mode(mode);
        self.state.set_permission_mode(mode);
    }

    /// The `/status` report: what is running, where, under which permissions, and what
    /// it has cost so far.
    fn status_report(&self) -> String {
        let state = &self.state;
        let permissions = self.agent.permissions();
        let mode = permissions.mode();
        let usage = state.usage();
        let mut workspace = state.workspace().display().to_string();
        if let Some(branch) = state.git_branch() {
            workspace.push_str(&format!(" ({branch})"));
        }
        let cost = match (state.pricing(), state.cost().total_micros()) {
            (Some(_), Some(total)) => ui::format_cost(total),
            (Some(_), None) => {
                format!("at least {}", ui::format_cost(state.cost().known_cost().total_micros()))
            }
            (None, _) => "no pricing configured for this model".to_owned(),
        };
        let context = match state.context_percent() {
            Some(percent) => {
                format!("about {} tokens (~{percent}% of the window)", state.context_tokens())
            }
            None => format!("about {} tokens", state.context_tokens()),
        };
        let grants = permissions.grants();
        let grants = if grants.is_empty() {
            "none".to_owned()
        } else {
            let mut listed: Vec<String> =
                grants.iter().take(MAX_LISTED_GRANTS).map(ToString::to_string).collect();
            if grants.len() > MAX_LISTED_GRANTS {
                listed.push(format!("… and {} more", grants.len() - MAX_LISTED_GRANTS));
            }
            listed.join(", ")
        };
        let run = match state.run_state() {
            RunState::Idle => "idle",
            RunState::Running => "running",
            RunState::Cancelling => "cancelling",
        };
        format!(
            "Status\n  model      {}\n  mode       {mode} — {}\n  session    {} · {} · {run}\n  workspace  {workspace}\n  tokens     input {} · output {} · cache read {} · cache write {}\n  cost       {cost}\n  context    {context}\n  grants     {grants}",
            state.model(),
            mode_summary(mode),
            state.session_id(),
            if state.title().is_empty() { "untitled" } else { state.title() },
            usage.input_tokens,
            usage.output_tokens,
            usage.cache_read_tokens,
            usage.cache_write_tokens,
        )
    }

    /// Writes the session transcript to a new file in the workspace.
    async fn export(&mut self, format: ExportFormat) {
        let Some(session) = self.session.as_ref() else {
            self.state.push_notice(NoticeLevel::Warning, "/export must wait for the run to finish");
            return;
        };
        let events = match self.agent.store().events(session.id).await {
            Ok(events) => events,
            Err(error) => {
                self.state.push_notice(
                    NoticeLevel::Error,
                    format!("/export failed: could not read the session's events: {error}"),
                );
                return;
            }
        };
        let options = harness_runtime::ExportOptions::default();
        let redactor = harness_runtime::NoRedaction;
        let rendered = match format {
            ExportFormat::Markdown => {
                harness_runtime::export_markdown(session, &events, options, &redactor)
            }
            ExportFormat::Json => {
                harness_runtime::export_json(session, &events, options, &redactor)
            }
        };
        let export = match rendered {
            Ok(export) => export,
            Err(error) => {
                self.state.push_notice(NoticeLevel::Error, format!("/export failed: {error}"));
                return;
            }
        };
        let workspace = self.state.workspace().to_path_buf();
        let stem = format!("harness-session-{}", session.id.short());
        let written = tokio::task::spawn_blocking(move || {
            write_export(&workspace, &stem, format.extension(), &export)
        })
        .await;
        match written {
            Ok(Ok(written)) => {
                let mut message = format!(
                    "exported the session as {format} to {} ({} bytes)",
                    written.path.display(),
                    written.bytes
                );
                if let Some(directory) = written.artifacts {
                    message.push_str(&format!(
                        "; {} oversized item{} it refers to {} in {}",
                        written.artifact_count,
                        if written.artifact_count == 1 { "" } else { "s" },
                        if written.artifact_count == 1 { "is" } else { "are" },
                        directory.display()
                    ));
                }
                self.state.push_notice(NoticeLevel::Info, message);
            }
            Ok(Err(error)) => {
                self.state.push_notice(NoticeLevel::Error, format!("/export failed: {error}"));
            }
            Err(error) => {
                self.state.push_notice(NoticeLevel::Error, format!("/export failed: {error}"));
            }
        }
    }

    /// Copies the session (snapshot and history) and continues in the copy.
    async fn fork(&mut self) {
        if self.active.is_some() || self.session.is_none() {
            self.state.push_notice(NoticeLevel::Warning, "finish or cancel the run before forking");
            return;
        }
        let source = self.state.session_id();
        let store = Arc::clone(self.agent.store());
        let forked = async {
            let mut forked = harness_runtime::fork_session(&*store, source).await?.session;
            if !forked.title.ends_with(FORK_SUFFIX) {
                forked.title.push_str(FORK_SUFFIX);
                store.save(&forked).await?;
            }
            let events = store.events(forked.id).await?;
            Ok::<_, harness_runtime::StoreError>((forked, events))
        };
        match forked.await {
            Ok((session, events)) => {
                let id = session.id;
                self.adopt(session, events);
                self.state.push_notice(
                    NoticeLevel::Info,
                    format!(
                        "forked session {} — you are now in the copy, {}; the original is unchanged",
                        source.short(),
                        id.short()
                    ),
                );
            }
            Err(error) => {
                self.state.push_notice(NoticeLevel::Error, format!("/fork failed: {error}"));
            }
        }
    }

    /// Copies the last response, or its last code block, through the terminal.
    fn copy(&mut self, target: CopyTarget) {
        let (what, text) = match target {
            CopyTarget::Response => {
                ("response", self.state.last_assistant_text().map(str::to_owned))
            }
            CopyTarget::Code => ("code block", self.state.last_code_block()),
        };
        let Some(text) = text.filter(|text| !text.is_empty()) else {
            self.state.push_notice(
                NoticeLevel::Warning,
                match target {
                    CopyTarget::Response => "there is no response to copy yet",
                    CopyTarget::Code => "no response contains a code block to copy",
                },
            );
            return;
        };
        match clipboard::osc52(&text) {
            Some(sequence) => {
                self.terminal_output.push(sequence);
                let detail = match target {
                    CopyTarget::Response => String::new(),
                    CopyTarget::Code => {
                        let lines = text.lines().count();
                        format!(" ({lines} line{} of code)", if lines == 1 { "" } else { "s" })
                    }
                };
                self.state.push_notice(
                    NoticeLevel::Info,
                    format!(
                        "copied {} characters to the clipboard{detail}",
                        text.chars().count()
                    ),
                );
            }
            None => self.state.push_notice(
                NoticeLevel::Warning,
                format!(
                    "the {what} is too large to copy through the terminal ({} bytes; the limit is {})",
                    text.len(),
                    clipboard::MAX_CLIPBOARD_BYTES
                ),
            ),
        }
    }

    fn spawn_diff(&self) {
        let workspace = self.state.workspace().to_path_buf();
        let background = self.background.clone();
        tokio::spawn(async move {
            let result = match tokio::time::timeout(DIFF_TIMEOUT, git_diff(&workspace)).await {
                Ok(result) => result,
                Err(_) => Err(format!("git did not finish within {}s", DIFF_TIMEOUT.as_secs())),
            };
            let _ = background.send(Background::Diff(result));
        });
    }

    fn spawn_runtime_command(&mut self, command: Command) {
        let Some(session) = self.session.take() else {
            self.state.push_notice(
                NoticeLevel::Warning,
                format!("{command} must wait for the run to finish"),
            );
            return;
        };
        let handler = Arc::clone(&self.options.command_handler);
        let background = self.background.clone();
        self.state.begin_run();
        self.active = Some(ActiveRun { cancellation: None });
        tokio::spawn(async move {
            let mut session = session;
            let outcome = handler.execute(&command, &mut session).await;
            let _ = background.send(Background::CommandFinished {
                session: Box::new(session),
                command,
                outcome,
            });
        });
    }

    async fn open_picker(&mut self) {
        match self.agent.store().list().await {
            Ok(mut sessions) => {
                sessions.sort_by_key(|summary| std::cmp::Reverse(summary.updated_at));
                let now = chrono_free::now_seconds();
                let current = self.state.session_id();
                let choices = sessions
                    .into_iter()
                    // Sub-agent sessions belong to the run that spawned them.
                    .filter(|summary| summary.parent_id.is_none())
                    .map(|summary| SessionChoice {
                        id: summary.id,
                        detail: format!(
                            "{}{} · {} msg{} · {}",
                            if summary.id == current { "current · " } else { "" },
                            relative_age(now.saturating_sub(summary.updated_at.timestamp())),
                            summary.message_count,
                            if summary.message_count == 1 { "" } else { "s" },
                            summary.id.short()
                        ),
                        title: if summary.title.trim().is_empty() {
                            "(untitled)".to_owned()
                        } else {
                            summary.title
                        },
                    })
                    .collect();
                self.state.set_overlay(Overlay::Sessions(SessionPicker::new(choices)));
            }
            Err(error) => {
                self.state
                    .push_notice(NoticeLevel::Error, format!("could not list sessions: {error}"));
            }
        }
    }

    async fn open_session(&mut self, id: SessionId) {
        if self.active.is_some() || self.session.is_none() {
            self.state.push_notice(
                NoticeLevel::Warning,
                "finish or cancel the run before switching sessions",
            );
            return;
        }
        let store = self.agent.store();
        let loaded = async {
            Ok::<_, harness_runtime::StoreError>((store.load(id).await?, store.events(id).await?))
        };
        match loaded.await {
            Ok((session, events)) => self.adopt(session, events),
            Err(error) => {
                self.state.push_notice(
                    NoticeLevel::Error,
                    format!("could not open session {}: {error}", id.short()),
                );
            }
        }
    }

    async fn new_session(&mut self) {
        if self.active.is_some() || self.session.is_none() {
            self.state.push_notice(
                NoticeLevel::Warning,
                "finish or cancel the run before starting a new session",
            );
            return;
        }
        let workspace = self.state.workspace().to_path_buf();
        match self.agent.create_session(workspace).await {
            Ok(session) => {
                let events = self.agent.store().events(session.id).await.unwrap_or_default();
                self.adopt(session, events);
                self.state.push_notice(NoticeLevel::Info, "started a new session");
            }
            Err(error) => {
                self.state.push_notice(
                    NoticeLevel::Error,
                    format!("could not start a new session: {error}"),
                );
            }
        }
    }

    fn adopt(&mut self, session: Session, events: Vec<Event>) {
        self.state.switch_session(&session, events);
        self.session = Some(session);
        self.measure_context();
        self.refresh_custom_commands();
        self.refresh_workspace();
    }
}

/// Where `/export` put the transcript.
#[derive(Debug)]
struct WrittenExport {
    path: PathBuf,
    bytes: usize,
    /// Directory holding oversized strings the transcript refers to, if there are any.
    artifacts: Option<PathBuf>,
    artifact_count: usize,
}

/// Writes an export to a new file `<stem>[-n].<extension>` in `workspace`, never
/// overwriting an existing file, readable only by the owner (a transcript can contain
/// anything the session saw). Oversized strings go to a sibling `.artifacts` directory
/// under the file names the transcript refers to them by.
fn write_export(
    workspace: &Path,
    stem: &str,
    extension: &str,
    export: &harness_runtime::TranscriptExport,
) -> io::Result<WrittenExport> {
    use std::io::Write;
    let create = |path: &Path| {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        options.open(path)
    };
    for attempt in 1..=MAX_EXPORT_NAMES {
        let name = if attempt == 1 { stem.to_owned() } else { format!("{stem}-{attempt}") };
        let path = workspace.join(format!("{name}.{extension}"));
        let mut file = match create(&path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => {
                return Err(io::Error::new(
                    error.kind(),
                    format!("could not create {}: {error}", path.display()),
                ));
            }
        };
        file.write_all(export.content.as_bytes())?;
        file.flush()?;
        let mut written =
            WrittenExport { path, bytes: export.content.len(), artifacts: None, artifact_count: 0 };
        if !export.artifacts.is_empty() {
            let directory = workspace.join(format!("{name}.artifacts"));
            std::fs::create_dir_all(&directory)?;
            for artifact in &export.artifacts {
                let file_name = Path::new(&artifact.reference.file_name);
                // The names come from the exporter; still refuse anything that is not a
                // plain file name, so nothing can be written outside the directory.
                let plain = file_name.components().count() == 1
                    && file_name.file_name().is_some_and(|name| name == file_name.as_os_str());
                if !plain {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!("unsafe artifact name {:?}", artifact.reference.file_name),
                    ));
                }
                let mut file = create(&directory.join(file_name))?;
                file.write_all(artifact.contents.as_bytes())?;
                written.artifact_count += 1;
            }
            written.artifacts = Some(directory);
        }
        return Ok(written);
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        format!(
            "{MAX_EXPORT_NAMES} exports named {stem}.{extension} already exist in {}",
            workspace.display()
        ),
    ))
}

/// What a permission mode lets the agent do without asking.
const fn mode_summary(mode: PermissionMode) -> &'static str {
    match mode {
        PermissionMode::Plan => "read-only: edits, commands and network calls are refused",
        PermissionMode::Ask => "reads run freely; everything else asks first",
        PermissionMode::AcceptEdits => "reads and file edits run freely; commands and network ask",
        PermissionMode::Auto => "everything runs without asking (deny rules still apply)",
    }
}

/// Uncommitted changes relative to `HEAD` (or the index in a repository with no commits),
/// bounded to [`MAX_DIFF_BYTES`].
async fn git_diff(workspace: &Path) -> std::result::Result<String, String> {
    for arguments in [
        &["diff", "--no-color", "--no-ext-diff", "HEAD"][..],
        &["diff", "--no-color", "--no-ext-diff"],
    ] {
        let mut child = tokio::process::Command::new("git")
            .arg("-C")
            .arg(workspace)
            .args(arguments)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .map_err(|error| format!("could not run git: {error}"))?;
        let mut output = Vec::new();
        if let Some(stdout) = child.stdout.take() {
            stdout
                .take(MAX_DIFF_BYTES)
                .read_to_end(&mut output)
                .await
                .map_err(|error| format!("could not read git output: {error}"))?;
        }
        // Past the limit git is still writing; stop it rather than wait.
        let _ = child.start_kill();
        let status = child.wait().await.map_err(|error| format!("git failed: {error}"))?;
        if status.success() || output.len() as u64 >= MAX_DIFF_BYTES {
            let mut diff = String::from_utf8_lossy(&output).into_owned();
            if output.len() as u64 >= MAX_DIFF_BYTES {
                diff.push_str("\n… diff truncated");
            }
            return Ok(diff);
        }
    }
    Err("this workspace is not a git repository".to_owned())
}

/// Clock helpers kept dependency-free: the interface only needs coarse ages.
mod chrono_free {
    use std::time::{SystemTime, UNIX_EPOCH};

    pub(super) fn now_seconds() -> i64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |elapsed| i64::try_from(elapsed.as_secs()).unwrap_or(i64::MAX))
    }

    pub(super) fn relative_age(seconds: i64) -> String {
        match seconds {
            i64::MIN..60 => "just now".to_owned(),
            60..3_600 => format!("{}m ago", seconds / 60),
            3_600..86_400 => format!("{}h ago", seconds / 3_600),
            _ => format!("{}d ago", seconds / 86_400),
        }
    }
}

/// Runs an interactive session until the user quits.
///
/// The runtime remains the source of truth: history is loaded from its durable event log,
/// every prompt is executed by [`Agent::run`], and cancellation is propagated through its
/// token. The terminal is restored on every exit path, including panics.
pub async fn run(agent: Agent, session: Session, options: TuiOptions) -> Result<()> {
    let session_id = session.id;
    let events = agent
        .store()
        .events(session_id)
        .await
        .with_context(|| format!("load event history for session {session_id}"))?;
    let prompt_history = load_history(&options).await;
    let mouse = options.mouse;
    let mut runtime_events = agent.subscribe();
    let (background_tx, mut background_rx) = mpsc::unbounded_channel();
    let mut shell = Shell::new(agent, session, events, options, background_tx);
    match prompt_history {
        Ok(history) => shell.state.set_history(history),
        Err(error) => shell.state.push_notice(
            NoticeLevel::Warning,
            format!("prompt history could not be loaded: {error}"),
        ),
    }
    let history_task = shell.start_history_writer();

    let guard = TerminalGuard::enter(mouse)?;
    let mut terminal = Terminal::new(CrosstermBackend::new(io::stdout()))
        .context("initialize terminal backend")?;
    terminal::repaint(&mut terminal).context("clear terminal")?;
    let outcome =
        event_loop(&mut shell, &mut terminal, &guard, &mut runtime_events, &mut background_rx)
            .await;
    drop(terminal);
    drop(guard);

    // Flush pending history writes; the writer ends when its sender is dropped.
    shell.persist_history();
    shell.history_writer = None;
    if let Some(task) = history_task {
        let _ = tokio::time::timeout(Duration::from_secs(2), task).await;
    }
    outcome
}

async fn load_history(options: &TuiOptions) -> io::Result<PromptHistory> {
    let Some(data_dir) = &options.data_dir else {
        return Ok(PromptHistory::new(options.history_limit));
    };
    let path = data_dir.join(history::HISTORY_FILE_NAME);
    let limit = options.history_limit;
    tokio::task::spawn_blocking(move || PromptHistory::load(&path, limit))
        .await
        .map_err(io::Error::other)?
}

async fn event_loop(
    shell: &mut Shell,
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    guard: &TerminalGuard,
    runtime_events: &mut broadcast::Receiver<Event>,
    background: &mut mpsc::UnboundedReceiver<Background>,
) -> Result<()> {
    let started = Instant::now();
    let mut frames = FrameScheduler::new(FRAME_INTERVAL);
    let mut terminal_events = EventStream::new();
    let mut runtime_closed = false;
    let mut animation = tokio::time::interval(crate::state::ANIMATION_FRAME);
    animation.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let termination = terminal::termination_signal();
    tokio::pin!(termination);

    loop {
        shell.persist_history();
        if !shell.terminal_output.is_empty() {
            use std::io::Write;
            let mut stdout = io::stdout();
            for sequence in shell.terminal_output.drain(..) {
                stdout.write_all(sequence.as_bytes()).context("write to terminal")?;
            }
            stdout.flush().context("flush terminal")?;
        }
        let deadline = frames.deadline(Instant::now());
        let flow = tokio::select! {
            () = async {
                match deadline {
                    Some(deadline) => tokio::time::sleep_until(deadline.into()).await,
                    None => std::future::pending().await,
                }
            } => {
                shell.state.tick(started.elapsed());
                terminal
                    .draw(|frame| {
                        ui::draw(frame, &mut shell.state, &mut shell.view);
                    })
                    .context("draw terminal interface")?;
                frames.drawn(Instant::now());
                if shell.view.is_settling() {
                    // Off-screen entries are still being re-wrapped: keep drawing.
                    frames.request();
                }
                continue;
            }
            () = &mut termination => Flow::Quit,
            message = background.recv() => {
                let message = message.ok_or_else(|| anyhow!("background channel closed"))?;
                // A finished run has already published all of its events. Apply them
                // before acting on its completion, so a queued prompt that starts now is
                // not mistaken for finished by the previous run's trailing events.
                loop {
                    match runtime_events.try_recv() {
                        Ok(event) => {
                            shell.on_runtime_event(event);
                        }
                        Err(broadcast::error::TryRecvError::Lagged(missed)) => {
                            shell.on_lag(missed).await;
                        }
                        Err(_) => break,
                    }
                }
                shell.on_background(message).await;
                Flow::Continue
            }
            event = runtime_events.recv(), if !runtime_closed => {
                match event {
                    Ok(event) => {
                        if !shell.on_runtime_event(event) {
                            // An event for another session changes nothing on screen.
                            continue;
                        }
                    }
                    Err(RecvError::Lagged(missed)) => shell.on_lag(missed).await,
                    Err(RecvError::Closed) => runtime_closed = true,
                }
                Flow::Continue
            }
            event = terminal_events.next() => {
                let event = event
                    .ok_or_else(|| anyhow!("terminal event stream ended"))?
                    .context("read terminal event")?;
                shell.state.tick(started.elapsed());
                let action = keys::handle_event(event, &mut shell.state, &shell.view);
                shell.on_action(action).await
            }
            _ = animation.tick(), if shell.state.is_animating() => {
                shell.state.tick(started.elapsed());
                Flow::Continue
            }
        };
        frames.request();
        match flow {
            Flow::Continue => {}
            Flow::Repaint => terminal::repaint(terminal).context("clear terminal")?,
            Flow::Quit => return Ok(()),
            Flow::Suspend => {
                guard.pause();
                let suspended = terminal::suspend_process().await;
                guard.resume()?;
                terminal::repaint(terminal).context("clear terminal")?;
                if !suspended {
                    shell
                        .state
                        .push_notice(NoticeLevel::Warning, "suspending is not supported here");
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use async_trait::async_trait;
    use harness_core::RuntimeConfig;
    use harness_provider::ScriptedProvider;
    use harness_runtime::MemoryStore;
    use harness_tools::standard_registry;

    use super::*;
    use crate::{
        ApprovalChoice, ApprovalResponse, ChannelApprovalResponder, TranscriptEntry,
        test_support::unique_temp_dir,
    };

    struct Harness {
        shell: Shell,
        background: mpsc::UnboundedReceiver<Background>,
        events: broadcast::Receiver<Event>,
        workspace: PathBuf,
    }

    async fn harness(provider: ScriptedProvider, options: TuiOptions) -> Harness {
        let workspace = unique_temp_dir("shell");
        let agent = Agent::new(
            Arc::new(provider),
            Arc::new(MemoryStore::new()),
            standard_registry(),
            RuntimeConfig::default(),
        );
        let events = agent.subscribe();
        let session = agent.create_session(workspace.clone()).await.unwrap();
        let history = agent.store().events(session.id).await.unwrap();
        let (sender, background) = mpsc::unbounded_channel();
        let shell = Shell::new(agent, session, history, options, sender);
        Harness { shell, background, events, workspace }
    }

    impl Harness {
        /// Pumps runtime events and background results until the shell is idle again.
        async fn settle(&mut self) {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
            loop {
                tokio::select! {
                    message = self.background.recv() => {
                        let message = message.unwrap();
                        let finished = matches!(
                            message,
                            Background::RunFinished { .. } | Background::CommandFinished { .. } | Background::Diff(_)
                        );
                        // As in the event loop: a finished run's events come first.
                        while let Ok(event) = self.events.try_recv() {
                            self.shell.on_runtime_event(event);
                        }
                        self.shell.on_background(message).await;
                        if finished && self.shell.active.is_none() {
                            while let Ok(event) = self.events.try_recv() {
                                self.shell.on_runtime_event(event);
                            }
                            return;
                        }
                    }
                    event = self.events.recv() => {
                        self.shell.on_runtime_event(event.unwrap());
                    }
                    () = tokio::time::sleep_until(deadline) => panic!("the shell did not settle"),
                }
            }
        }

        async fn submit(&mut self, text: &str) -> Flow {
            self.shell.state.input_mut().set(text);
            let action = match self.shell.state.submit() {
                crate::Submission::Run(prompt) => Action::Run(prompt),
                crate::Submission::Command(command) => Action::Command(command),
                crate::Submission::Custom(line) => Action::Custom(line),
                crate::Submission::Nothing | crate::Submission::Queued => Action::None,
            };
            self.shell.on_action(action).await
        }

        fn notices(&self) -> Vec<String> {
            self.shell
                .state
                .transcript()
                .iter()
                .filter_map(|entry| match entry {
                    TranscriptEntry::Notice { text, .. } => Some(text.clone()),
                    _ => None,
                })
                .collect()
        }

        fn messages(&self) -> Vec<String> {
            self.shell
                .state
                .transcript()
                .iter()
                .filter_map(|entry| match entry {
                    TranscriptEntry::Message { text, .. } => Some(text.clone()),
                    _ => None,
                })
                .collect()
        }
    }

    impl Drop for Harness {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.workspace);
        }
    }

    #[tokio::test]
    async fn a_prompt_runs_through_the_agent_and_queued_prompts_follow() {
        let provider = ScriptedProvider::text("First answer.");
        provider.push(harness_provider::text_response(
            "Second answer.",
            harness_core::Usage::default(),
        ));
        let mut harness = harness(provider, TuiOptions::default()).await;

        assert_eq!(harness.submit("first question").await, Flow::Continue);
        assert_eq!(harness.shell.state.run_state(), RunState::Running);
        assert!(harness.shell.session.is_none(), "the run owns the session");
        harness.submit("second question").await;
        assert_eq!(harness.shell.state.queued().len(), 1);

        // The queued prompt starts as soon as the first run returns; settle spans both.
        harness.settle().await;
        assert_eq!(
            harness.messages(),
            ["first question", "First answer.", "second question", "Second answer."]
        );
        assert_eq!(harness.shell.state.run_state(), RunState::Idle);
        assert!(harness.shell.session.is_some());
        assert_eq!(harness.shell.state.title(), "first question");
    }

    #[tokio::test]
    async fn cancelling_stops_the_run_and_returns_the_session() {
        let mut harness =
            harness(ScriptedProvider::text("never mind"), TuiOptions::default()).await;
        harness.submit("go").await;
        assert_eq!(harness.shell.on_action(Action::Cancel).await, Flow::Continue);
        harness.settle().await;
        assert_eq!(harness.shell.state.run_state(), RunState::Idle);
        assert!(harness.shell.session.is_some());
        assert!(harness.shell.active.is_none());
        // With nothing running, a stray cancel only repairs the state.
        harness.shell.state.begin_run();
        harness.shell.on_action(Action::Cancel).await;
        assert_eq!(harness.shell.state.run_state(), RunState::Idle);
    }

    #[tokio::test]
    async fn local_commands_update_the_interface() {
        let mut harness =
            harness(ScriptedProvider::text("The answer."), TuiOptions::default()).await;
        assert_eq!(harness.submit("/theme light").await, Flow::Continue);
        assert_eq!(harness.shell.state.theme().name, ThemeName::Light);
        harness.submit("/theme").await;
        assert_eq!(harness.shell.state.theme().name, ThemeName::NoColor);
        harness.submit("/model").await;
        harness.submit("/cost").await;
        harness.submit("/copy").await;
        let notices = harness.notices();
        assert!(notices.contains(&"theme: light".to_owned()));
        assert!(notices.contains(&"model: mock".to_owned()));
        assert!(notices.iter().any(|notice| notice.starts_with("Session usage")));
        assert!(notices.iter().any(|notice| notice.contains("no response to copy")));

        harness.submit("question").await;
        harness.settle().await;
        harness.submit("/copy").await;
        assert_eq!(harness.shell.terminal_output, [clipboard::osc52("The answer.").unwrap()]);
        assert!(harness.notices().iter().any(|notice| notice.contains("copied 11 characters")));

        harness.submit("/copy code").await;
        assert!(harness.notices().pop().unwrap().contains("no response contains a code block"));
        harness.submit("/tasks").await;
        assert!(harness.notices().pop().unwrap().contains("no task list yet"));
        harness.submit("/help").await;
        assert_eq!(*harness.shell.state.overlay(), Overlay::Help);
        assert_eq!(harness.submit("/clear").await, Flow::Repaint);
        assert!(harness.shell.state.transcript().is_empty());
        assert_eq!(harness.submit("/quit").await, Flow::Quit);
        assert_eq!(harness.shell.on_action(Action::Suspend).await, Flow::Suspend);
        assert_eq!(harness.shell.on_action(Action::Redraw).await, Flow::Repaint);
    }

    #[tokio::test]
    async fn the_permission_mode_follows_the_runtime_and_changes_it() {
        let mut harness = harness(ScriptedProvider::text("x"), TuiOptions::default()).await;
        let permissions = harness.shell.agent.permissions().clone();
        assert_eq!(permissions.mode(), PermissionMode::Auto, "a bare agent allows everything");
        assert_eq!(harness.shell.state.permission_mode(), PermissionMode::Auto);

        // Shift+Tab walks the cycle and the runtime sees every step.
        for expected in [
            PermissionMode::Plan,
            PermissionMode::Ask,
            PermissionMode::AcceptEdits,
            PermissionMode::Auto,
        ] {
            assert_eq!(harness.shell.on_action(Action::CycleMode).await, Flow::Continue);
            assert_eq!(permissions.mode(), expected);
            assert_eq!(harness.shell.state.permission_mode(), expected);
        }

        harness.submit("/mode plan").await;
        assert_eq!(permissions.mode(), PermissionMode::Plan);
        assert!(harness.notices().pop().unwrap().starts_with("permission mode: plan — read-only"));

        // A change made elsewhere (the host, a hook) is picked up when asked.
        permissions.set_mode(PermissionMode::AcceptEdits);
        harness.submit("/mode").await;
        assert_eq!(harness.shell.state.permission_mode(), PermissionMode::AcceptEdits);
        assert!(harness.notices().pop().unwrap().starts_with("permission mode: accept-edits"));

        // The mode can be changed while a run is active.
        harness.submit("go").await;
        harness.submit("/mode ask").await;
        assert_eq!(permissions.mode(), PermissionMode::Ask);
        harness.settle().await;
    }

    #[tokio::test]
    async fn copy_code_takes_the_last_code_block_of_the_newest_response_that_has_one() {
        let first = "Run this:\n\n```sh\ncargo build\n```\n\nthen:\n\n1. Test\n   ```bash\n   cargo test \\\n     --workspace\n   ```\n";
        let provider = ScriptedProvider::text(first);
        provider.push(harness_provider::text_response(
            "No code in this one.",
            harness_core::Usage::default(),
        ));
        let mut harness = harness(provider, TuiOptions::default()).await;
        harness.submit("how do I build?").await;
        harness.settle().await;
        harness.submit("thanks").await;
        harness.settle().await;

        harness.submit("/copy code").await;
        let code = "cargo test \\\n  --workspace";
        assert_eq!(harness.shell.terminal_output, [clipboard::osc52(code).unwrap()]);
        assert_eq!(
            harness.notices().pop().unwrap(),
            "copied 26 characters to the clipboard (2 lines of code)"
        );
        harness.submit("/copy").await;
        assert_eq!(
            harness.shell.terminal_output[1],
            clipboard::osc52("No code in this one.").unwrap(),
            "a bare /copy still takes the whole last response"
        );
    }

    #[tokio::test]
    async fn runtime_commands_report_not_available_by_default() {
        let mut harness = harness(ScriptedProvider::text("x"), TuiOptions::default()).await;
        for (input, name) in
            [("/undo", "/undo"), ("/compact focus", "/compact"), ("/model other", "/model")]
        {
            harness.submit(input).await;
            assert_eq!(harness.shell.state.run_state(), RunState::Running, "{name} shows as busy");
            harness.settle().await;
            let last = harness.notices().pop().unwrap();
            assert!(last.starts_with(name) && last.contains("not available"), "{last}");
            assert!(harness.shell.session.is_some());
        }
    }

    struct RecordingHandler {
        seen: Mutex<Vec<Command>>,
    }

    #[async_trait]
    impl CommandHandler for RecordingHandler {
        async fn execute(&self, command: &Command, session: &mut Session) -> CommandOutcome {
            self.seen.lock().unwrap().push(command.clone());
            match command {
                Command::Model(Some(model)) => {
                    session.model.clone_from(model);
                    CommandOutcome::Completed {
                        message: Some(format!("now using {model}")),
                        reload: false,
                    }
                }
                Command::Compact(_) => CommandOutcome::Completed { message: None, reload: true },
                _ => CommandOutcome::Failed("no checkpoint exists".into()),
            }
        }
    }

    #[tokio::test]
    async fn a_wired_command_handler_can_mutate_the_session() {
        let handler = Arc::new(RecordingHandler { seen: Mutex::new(Vec::new()) });
        let options = TuiOptions::default().with_command_handler(handler.clone());
        let mut harness = harness(ScriptedProvider::text("x"), options).await;

        harness.submit("/model big-model").await;
        assert_eq!(
            harness.shell.on_action(Action::Cancel).await,
            Flow::Continue,
            "runtime commands cannot be interrupted"
        );
        assert!(harness.notices().pop().unwrap().contains("cannot be interrupted"));
        harness.settle().await;
        assert_eq!(harness.shell.state.model(), "big-model");
        assert_eq!(harness.notices().pop().unwrap(), "now using big-model");

        harness.submit("/compact").await;
        harness.settle().await;
        assert_eq!(harness.notices().pop().unwrap(), "/compact completed");
        harness.submit("/undo").await;
        harness.settle().await;
        assert_eq!(harness.notices().pop().unwrap(), "/undo failed: no checkpoint exists");
        assert_eq!(handler.seen.lock().unwrap().len(), 3);
    }

    /// Stands in for the runtime's compaction: appends a summary marker that keeps
    /// only the last message verbatim, the way a real compaction persists itself.
    struct CompactingHandler;

    #[async_trait]
    impl CommandHandler for CompactingHandler {
        async fn execute(&self, _command: &Command, session: &mut Session) -> CommandOutcome {
            let kept = session.messages.last().map(|message| message.id);
            let mut marker = harness_context::summary_message("The user asked a question.", 1, "t");
            marker.metadata[harness_runtime::COMPACTION_METADATA_KEY] =
                serde_json::json!({ "kept_from": kept });
            session.messages.push(marker);
            CommandOutcome::Completed { message: None, reload: false }
        }
    }

    #[tokio::test]
    async fn the_context_estimate_is_measured_from_the_model_view() {
        let options = TuiOptions::default()
            .with_context_window(Some(100_000))
            .with_command_handler(Arc::new(CompactingHandler));
        let answer = "A long answer. ".repeat(2_000);
        let mut harness = harness(ScriptedProvider::text(answer), options).await;
        assert!(
            harness.shell.state.context_is_measured(),
            "measured as soon as there is a session"
        );
        assert_eq!(harness.shell.state.context_tokens(), 0);

        harness.submit(&"A long question. ".repeat(2_000)).await;
        harness.settle().await;
        let session = harness.shell.session.as_ref().unwrap();
        let whole = harness_context::estimate_messages(&session.messages);
        assert_eq!(harness.shell.state.context_tokens(), whole, "uncompacted: view == transcript");
        assert!(whole > 10_000);

        // After a compaction the transcript still holds everything, but the model is
        // sent the summary and the kept tail: the percentage must follow the view.
        harness.submit("/compact").await;
        harness.settle().await;
        let session = harness.shell.session.as_ref().unwrap();
        let view = harness_runtime::context_view(&session.messages);
        assert_eq!(view.len(), 2, "summary + the kept answer");
        let sent = harness_context::estimate_messages(&view);
        assert_eq!(harness.shell.state.context_tokens(), sent);
        assert!(sent < whole * 2 / 3, "{sent} vs {whole}");
        assert!(harness_context::estimate_messages(&session.messages) > whole);
        assert_eq!(
            harness.shell.state.context_percent(),
            Some(u8::try_from(sent * 100 / 100_000).unwrap())
        );
    }

    #[tokio::test]
    async fn sessions_can_be_created_listed_and_switched() {
        let mut harness =
            harness(ScriptedProvider::text("Answer in the first."), TuiOptions::default()).await;
        let first = harness.shell.state.session_id();
        harness.submit("remember this").await;
        harness.settle().await;

        harness.submit("/new").await;
        let second = harness.shell.state.session_id();
        assert_ne!(first, second);
        assert!(harness.messages().is_empty());
        assert!(harness.notices().contains(&"started a new session".to_owned()));

        harness.submit("/sessions").await;
        let Overlay::Sessions(picker) = harness.shell.state.overlay() else { panic!("no picker") };
        let titles: Vec<&str> =
            picker.visible().iter().map(|choice| choice.title.as_str()).collect();
        assert_eq!(titles.len(), 2);
        assert!(titles.contains(&"remember this"));
        assert!(picker.visible()[0].detail.contains("just now"));
        harness.shell.state.set_overlay(Overlay::None);

        harness.shell.on_action(Action::OpenSession(first)).await;
        assert_eq!(harness.shell.state.session_id(), first);
        assert_eq!(harness.messages(), ["remember this", "Answer in the first."]);
        assert_eq!(harness.shell.session.as_ref().map(|session| session.id), Some(first));

        harness.shell.on_action(Action::OpenSession(SessionId::new())).await;
        assert!(harness.notices().pop().unwrap().contains("could not open session"));
        assert_eq!(harness.shell.state.session_id(), first);
    }

    #[tokio::test]
    async fn the_picker_hides_sub_agent_sessions_and_marks_the_current_one() {
        let mut harness = harness(ScriptedProvider::text("x"), TuiOptions::default()).await;
        let current = harness.shell.state.session_id();
        let store = Arc::clone(harness.shell.agent.store());
        let mut child = Session::new(harness.workspace.clone(), "mock");
        child.title = "↳ explore: find the bug".into();
        child.parent_id = Some(current);
        store.save(&child).await.unwrap();
        let mut other = Session::new(harness.workspace.clone(), "mock");
        other.title = "Earlier work".into();
        store.save(&other).await.unwrap();

        harness.submit("/resume").await;
        let Overlay::Sessions(picker) = harness.shell.state.overlay() else { panic!("no picker") };
        let visible = picker.visible();
        assert_eq!(visible.len(), 2, "{visible:?}");
        assert!(visible.iter().all(|choice| choice.id != child.id));
        let mine = visible.iter().find(|choice| choice.id == current).unwrap();
        assert!(mine.detail.starts_with("current · just now · 0 msgs"), "{}", mine.detail);
        assert_eq!(mine.title, "New session");
        assert!(visible.iter().any(|choice| choice.title == "Earlier work"));
    }

    #[tokio::test]
    async fn export_writes_a_new_private_file_in_the_workspace_each_time() {
        let mut harness =
            harness(ScriptedProvider::text("The exported answer."), TuiOptions::default()).await;
        harness.submit("please export me").await;
        harness.settle().await;
        let short = harness.shell.state.session_id().short();

        harness.submit("/export").await;
        let markdown = harness.workspace.join(format!("harness-session-{short}.md"));
        let notice = harness.notices().pop().unwrap();
        assert!(notice.starts_with("exported the session as markdown to "), "{notice}");
        assert!(notice.contains(&markdown.display().to_string()), "{notice}");
        let content = std::fs::read_to_string(&markdown).unwrap();
        assert!(content.contains("please export me") && content.contains("The exported answer."));
        assert!(notice.contains(&format!("({} bytes)", content.len())));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&markdown).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600, "a transcript is private to its owner");
        }

        // A second export never overwrites the first.
        std::fs::write(&markdown, "edited by hand").unwrap();
        harness.submit("/export markdown").await;
        assert_eq!(std::fs::read_to_string(&markdown).unwrap(), "edited by hand");
        let second = harness.workspace.join(format!("harness-session-{short}-2.md"));
        assert!(std::fs::read_to_string(second).unwrap().contains("The exported answer."));

        harness.submit("/export json").await;
        let json = harness.workspace.join(format!("harness-session-{short}.json"));
        let parsed: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(json).unwrap()).unwrap();
        assert_eq!(parsed["schema_version"], harness_runtime::TRANSCRIPT_SCHEMA_VERSION);
        assert!(harness.notices().pop().unwrap().starts_with("exported the session as json"));

        // It needs the session, so it waits for a run to finish.
        harness.shell.state.begin_run();
        harness.submit("/export").await;
        assert!(harness.notices().pop().unwrap().contains("while a run is active"));
        harness.shell.state.complete_run();
    }

    #[test]
    fn exports_keep_oversized_content_beside_the_transcript_and_refuse_bad_names() {
        let workspace = unique_temp_dir("export");
        let artifact = |name: &str| harness_runtime::ExportArtifact {
            reference: harness_runtime::ArtifactReference { file_name: name.into(), byte_len: 5 },
            contents: "large".into(),
        };
        let export = harness_runtime::TranscriptExport {
            content: "# transcript\n".into(),
            artifacts: vec![artifact("artifact-0001.txt"), artifact("artifact-0002.txt")],
        };
        let written = write_export(&workspace, "session", "md", &export).unwrap();
        assert_eq!(written.path, workspace.join("session.md"));
        assert_eq!((written.bytes, written.artifact_count), (13, 2));
        let directory = written.artifacts.unwrap();
        assert_eq!(directory, workspace.join("session.artifacts"));
        assert_eq!(std::fs::read_to_string(directory.join("artifact-0002.txt")).unwrap(), "large");

        for name in ["../escape.txt", "/tmp/escape.txt", "a/b.txt", ".."] {
            let export = harness_runtime::TranscriptExport {
                content: String::new(),
                artifacts: vec![artifact(name)],
            };
            let error = write_export(&workspace, "unsafe", "md", &export).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidInput, "{name}");
        }
        assert!(!workspace.parent().unwrap().join("escape.txt").exists());

        let missing = workspace.join("does-not-exist");
        let export = harness_runtime::TranscriptExport { content: "x".into(), artifacts: vec![] };
        let error = write_export(&missing, "session", "md", &export).unwrap_err();
        assert!(error.to_string().contains("could not create"), "{error}");
        std::fs::remove_dir_all(workspace).unwrap();
    }

    #[tokio::test]
    async fn fork_copies_the_session_and_continues_in_the_copy() {
        let provider = ScriptedProvider::text("Answer one.");
        provider.push(harness_provider::text_response(
            "Answer in the fork.",
            harness_core::Usage::default(),
        ));
        let mut harness = harness(provider, TuiOptions::default()).await;
        harness.submit("question one").await;
        harness.settle().await;
        let original = harness.shell.state.session_id();

        harness.submit("/fork").await;
        let fork = harness.shell.state.session_id();
        assert_ne!(fork, original);
        assert_eq!(harness.shell.session.as_ref().map(|session| session.id), Some(fork));
        assert_eq!(harness.shell.state.title(), "question one (fork)");
        assert_eq!(harness.messages(), ["question one", "Answer one."], "history came along");
        let notice = harness.notices().pop().unwrap();
        assert!(notice.contains(&original.short()) && notice.contains(&fork.short()), "{notice}");

        // Work continues in the fork; the original is untouched.
        harness.submit("question two").await;
        harness.settle().await;
        assert_eq!(harness.messages().len(), 4);
        let store = Arc::clone(harness.shell.agent.store());
        assert_eq!(store.load(original).await.unwrap().messages.len(), 2);
        assert_eq!(store.load(fork).await.unwrap().messages.len(), 4);
        assert_eq!(store.load(original).await.unwrap().title, "question one");

        harness.shell.state.begin_run();
        harness.submit("/fork").await;
        assert!(harness.notices().pop().unwrap().contains("while a run is active"));
        harness.shell.state.complete_run();
    }

    #[tokio::test]
    async fn status_and_permissions_report_and_clear_session_grants() {
        let options = TuiOptions::default()
            .with_pricing(Some(ModelPricing::new(3_000_000, 15_000_000, 0, 0)))
            .with_context_window(Some(100_000));
        let mut harness = harness(ScriptedProvider::text("x"), options).await;
        let permissions = harness.shell.agent.permissions().clone();
        permissions.set_mode(PermissionMode::Ask);

        harness.submit("/permissions").await;
        assert_eq!(
            harness.notices().pop().unwrap(),
            "no approvals are remembered for this session"
        );
        harness.submit("/permissions clear").await;
        assert!(harness.notices().pop().unwrap().contains("no session grants to clear"));

        permissions
            .grant(harness_runtime::PermissionRule::parse("run_command(cargo test*)").unwrap());
        permissions.grant(harness_runtime::PermissionRule::parse("edit_file(src/**)").unwrap());
        harness.submit("/permissions").await;
        let listed = harness.notices().pop().unwrap();
        assert!(listed.starts_with("Session grants (2)"), "{listed}");
        assert!(listed.contains("\n  run_command(cargo test*)\n  edit_file(src/**)"), "{listed}");
        assert!(listed.ends_with("/permissions clear forgets them"));

        harness.submit("/status").await;
        let status = harness.notices().pop().unwrap();
        let session_id = harness.shell.state.session_id().to_string();
        for expected in [
            "model      mock",
            "mode       ask — reads run freely",
            session_id.as_str(),
            "· New session · idle",
            &harness.workspace.display().to_string(),
            "tokens     input 0 · output 0 · cache read 0 · cache write 0",
            "cost       $0.0000",
            "context    about 0 tokens (~0% of the window)",
            "grants     run_command(cargo test*), edit_file(src/**)",
        ] {
            assert!(status.contains(expected), "missing {expected:?} in:\n{status}");
        }

        harness.submit("/permissions clear").await;
        assert!(harness.notices().pop().unwrap().starts_with("cleared 2 session grants"));
        assert!(permissions.grants().is_empty());
        harness.submit("/status").await;
        assert!(harness.notices().pop().unwrap().ends_with("grants     none"));
    }

    /// Prompt templates as a host would supply them from `.harness/commands`.
    struct Templates {
        available: Mutex<Vec<(String, String)>>,
    }

    impl CustomCommands for Templates {
        fn list(&self) -> Vec<(String, String)> {
            self.available.lock().unwrap().clone()
        }

        fn expand(&self, line: &str) -> Option<Result<String, String>> {
            let (name, argument) = line
                .trim_start_matches('/')
                .split_once(' ')
                .unwrap_or((line.trim_start_matches('/'), ""));
            if !self.available.lock().unwrap().iter().any(|(known, _)| known == name) {
                return None;
            }
            Some(match name {
                "review" if argument.is_empty() => Err("usage: /review <path>".into()),
                "review" => Ok(format!("Review {argument} for bugs.")),
                "blank" => Ok("  ".into()),
                "huge" => Ok("x".repeat(crate::MAX_INPUT_BYTES + 1)),
                other => Ok(format!("Run the {other} template.")),
            })
        }
    }

    #[tokio::test]
    async fn custom_commands_expand_into_prompts_and_explain_failures() {
        let templates = Arc::new(Templates {
            available: Mutex::new(
                [
                    ("review", "Review a file"),
                    ("blank", ""),
                    ("huge", ""),
                    ("gone", ""),
                    ("has space", ""),
                    ("", ""),
                ]
                .map(|(name, description)| (name.to_owned(), description.to_owned()))
                .to_vec(),
            ),
        });
        let options = TuiOptions::default().with_custom_commands(templates.clone());
        assert!(format!("{options:?}").contains("custom_commands: true"));
        let provider = ScriptedProvider::text("Reviewed.");
        provider.push(harness_provider::text_response("Done.", harness_core::Usage::default()));
        let mut harness = harness(provider, options).await;
        let names: Vec<&str> =
            harness.shell.state.custom_commands().iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(names, ["review", "blank", "huge", "gone"], "unusable names are dropped");

        // The popup offers it, and the expansion is what the model is sent.
        harness.shell.state.input_mut().set("/rev");
        harness.shell.state.refresh_completion();
        let popup = harness.shell.state.completion().unwrap();
        assert_eq!(popup.items[0].label, "/review");
        harness.submit("/review src/lib.rs").await;
        assert_eq!(harness.shell.state.run_state(), RunState::Running);
        // A second one queues behind the run, already expanded.
        harness.submit("/gone").await;
        assert_eq!(harness.shell.state.queued().collect::<Vec<_>>(), ["Run the gone template."]);
        harness.settle().await;
        assert_eq!(
            harness.messages(),
            ["Review src/lib.rs for bugs.", "Reviewed.", "Run the gone template.", "Done."]
        );

        // Failures say why and hand the line back to be fixed.
        harness.submit("/review").await;
        assert_eq!(harness.notices().pop().unwrap(), "/review: usage: /review <path>");
        assert_eq!(harness.shell.state.input().value(), "/review");
        assert_eq!(harness.shell.state.run_state(), RunState::Idle);
        harness.submit("/blank").await;
        assert!(harness.notices().pop().unwrap().contains("expanded to an empty prompt"));
        harness.submit("/huge").await;
        assert!(harness.notices().pop().unwrap().contains("more than a prompt may hold"));

        // A command whose file disappeared is reported and dropped from the list.
        templates.available.lock().unwrap().retain(|(name, _)| name != "gone");
        harness.submit("/gone").await;
        assert_eq!(harness.notices().pop().unwrap(), "/gone is no longer available");
        assert!(!harness.shell.state.custom_commands().iter().any(|(name, _)| name == "gone"));
        harness.submit("/gone").await;
        assert!(harness.notices().pop().unwrap().starts_with("unknown command /gone"));
    }

    #[tokio::test]
    async fn approval_decisions_reach_the_responder_or_explain_why_not() {
        let response = |choice| ApprovalResponse {
            session_id: SessionId::new(),
            call_id: "call".into(),
            choice,
        };
        let mut unwired = harness(ScriptedProvider::text("x"), TuiOptions::default()).await;
        unwired.shell.on_action(Action::Approve(response(ApprovalChoice::AllowOnce))).await;
        assert!(unwired.notices().pop().unwrap().contains("not delivered"));

        let (responder, mut decisions) = ChannelApprovalResponder::channel();
        let options = TuiOptions::default().with_approval_responder(Arc::new(responder));
        let mut wired = harness(ScriptedProvider::text("x"), options).await;
        let decision = response(ApprovalChoice::DenyWithFeedback("use the other file".into()));
        wired.shell.on_action(Action::Approve(decision.clone())).await;
        assert_eq!(decisions.try_recv().unwrap(), decision);
        assert!(wired.notices().is_empty());
    }

    #[tokio::test]
    async fn the_workspace_is_indexed_and_diff_reports_non_repositories() {
        let mut harness = harness(ScriptedProvider::text("x"), TuiOptions::default()).await;
        std::fs::write(harness.workspace.join("notes.md"), "hi").unwrap();
        harness.shell.refresh_workspace();
        // Two refreshes are in flight (construction and this one); take both.
        for _ in 0..2 {
            let message = harness.background.recv().await.unwrap();
            harness.shell.on_background(message).await;
        }
        harness.shell.state.input_mut().set("@notes");
        harness.shell.state.refresh_completion();
        assert_eq!(harness.shell.state.completion().unwrap().items[0].label, "notes.md");

        harness.shell.state.input_mut().clear();
        harness.submit("/diff").await;
        harness.settle().await;
        let last = harness.notices().pop().unwrap();
        assert!(
            last.contains("not a git repository")
                || last.contains("no uncommitted changes")
                || last.contains("could not run git"),
            "{last}"
        );
    }

    #[tokio::test]
    async fn prompt_history_is_persisted_in_order_and_reloaded() {
        let data_dir = unique_temp_dir("history");
        let options = TuiOptions::default().with_data_dir(&data_dir);
        let provider = ScriptedProvider::text("a");
        provider.push(harness_provider::text_response("b", harness_core::Usage::default()));
        let mut harness = harness(provider, options.clone()).await;
        let writer = harness.shell.start_history_writer().unwrap();
        harness.submit("first prompt").await;
        harness.submit("second\nprompt").await;
        harness.submit("/cost").await;
        harness.shell.persist_history();
        harness.shell.history_writer = None;
        writer.await.unwrap();

        let reloaded = load_history(&options).await.unwrap();
        assert_eq!(reloaded.entries(), ["first prompt", "second\nprompt", "/cost"]);
        assert!(load_history(&TuiOptions::default()).await.unwrap().entries().is_empty());
        std::fs::remove_dir_all(data_dir).unwrap();
    }

    #[test]
    fn frames_are_coalesced_and_skipped_when_nothing_changed() {
        let start = Instant::now();
        let mut frames = FrameScheduler::new(Duration::from_millis(16));
        assert_eq!(frames.deadline(start), Some(start), "the first frame draws immediately");
        frames.drawn(start);
        assert_eq!(frames.deadline(start + Duration::from_secs(5)), None, "idle: no redraw");

        // A burst of changes right after a draw yields one frame at the next slot.
        for _ in 0..100 {
            frames.request();
        }
        let soon = start + Duration::from_millis(3);
        assert_eq!(frames.deadline(soon), Some(start + Duration::from_millis(16)));
        frames.drawn(start + Duration::from_millis(16));
        assert_eq!(frames.deadline(start + Duration::from_millis(17)), None);

        // After a quiet period the next change draws without delay.
        frames.request();
        let later = start + Duration::from_secs(1);
        assert_eq!(frames.deadline(later), Some(later));
    }

    #[test]
    fn ages_are_coarse_and_never_negative() {
        use super::chrono_free::relative_age;
        assert_eq!(relative_age(-5), "just now");
        assert_eq!(relative_age(59), "just now");
        assert_eq!(relative_age(125), "2m ago");
        assert_eq!(relative_age(7_300), "2h ago");
        assert_eq!(relative_age(200_000), "2d ago");
    }

    #[test]
    fn options_are_buildable_and_debuggable() {
        let options = TuiOptions::default()
            .with_theme(Some(ThemeName::Light))
            .with_mouse(false)
            .with_context_window(Some(200_000))
            .with_pricing(Some(ModelPricing::new(1, 2, 3, 4)));
        assert!(!options.mouse);
        let debug = format!("{options:?}");
        assert!(debug.contains("Light") && debug.contains("200000"));
    }
}
