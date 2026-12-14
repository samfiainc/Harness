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
    AppState, ApprovalResponder, Command, CommandHandler, CommandOutcome, NoticeLevel, Overlay,
    PromptHistory, RunState, SessionChoice, SessionPicker, ThemeName, TranscriptView,
    UnavailableCommands, UnconfiguredApprovals, clipboard, commands, completion, gitinfo, history,
    keys::{self, Action},
    terminal::{self, TerminalGuard},
    ui,
};

/// Redraws are coalesced to at most this rate (60 frames per second).
const FRAME_INTERVAL: Duration = Duration::from_micros(16_667);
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
        shell.refresh_workspace();
        shell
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
            Command::Copy => self.copy_last_response(),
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

    fn copy_last_response(&mut self) {
        let Some(text) = self.state.last_assistant_text().map(str::to_owned) else {
            self.state.push_notice(NoticeLevel::Warning, "there is no response to copy yet");
            return;
        };
        match clipboard::osc52(&text) {
            Some(sequence) => {
                self.terminal_output.push(sequence);
                self.state.push_notice(
                    NoticeLevel::Info,
                    format!("copied {} characters to the clipboard", text.chars().count()),
                );
            }
            None => self.state.push_notice(
                NoticeLevel::Warning,
                format!(
                    "the response is too large to copy through the terminal ({} bytes; the limit is {})",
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
                let choices = sessions
                    .into_iter()
                    .map(|summary| SessionChoice {
                        id: summary.id,
                        detail: format!(
                            "{} · {} msg{} · {}",
                            relative_age(now.saturating_sub(summary.updated_at.timestamp())),
                            summary.message_count,
                            if summary.message_count == 1 { "" } else { "s" },
                            summary.id.short()
                        ),
                        title: summary.title,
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
        self.refresh_workspace();
    }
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
    terminal.clear().context("clear terminal")?;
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
            Flow::Repaint => terminal.clear().context("clear terminal")?,
            Flow::Quit => return Ok(()),
            Flow::Suspend => {
                guard.pause();
                let suspended = terminal::suspend_process().await;
                guard.resume()?;
                terminal.clear().context("clear terminal")?;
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
