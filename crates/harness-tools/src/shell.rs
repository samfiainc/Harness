//! Shell execution and the hardened process runner shared by every process tool.
//!
//! Nothing here is an operating-system sandbox: a spawned command keeps the user's
//! permissions. The runner only guarantees bounded output retention, a closed standard
//! input, a scrubbed environment, and that the whole process group is terminated when a
//! command times out, is cancelled, or its tool call is abandoned.

use std::{
    collections::{BTreeSet, VecDeque},
    ffi::{OsStr, OsString},
    path::Path,
    pin::Pin,
    process::{ExitStatus, Stdio},
    sync::{Arc, Mutex, PoisonError},
    time::{Duration, Instant},
};

use async_trait::async_trait;
use harness_core::ToolSpec;
use harness_sandbox::{
    SandboxBackend, SandboxCommand, SandboxError, SandboxPolicy, WrappedCommand,
};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    process::{Child, Command},
    task::JoinHandle,
    time,
};
use tokio_util::sync::CancellationToken;

use crate::{
    Tool, ToolContext, ToolError, ToolOutput, process_policy::validate_working_directory,
    tool::arguments,
};

/// How long a timed-out command gets between `SIGTERM` and `SIGKILL`.
pub(crate) const DEFAULT_KILL_GRACE: Duration = Duration::from_secs(1);
/// How long output readers may lag behind process exit before leftovers are killed.
const READER_GRACE: Duration = Duration::from_millis(250);
const READ_BUFFER_SIZE: usize = 8 * 1024;
const MAX_COMMAND_LINE_BYTES: usize = 128 * 1024;

// ---------------------------------------------------------------------------
// Bounded head + tail capture
// ---------------------------------------------------------------------------

/// Retains the first and last bytes of a stream and counts everything in between.
///
/// Memory use never exceeds `head_capacity + tail_capacity`, however much is pushed.
#[derive(Debug)]
pub(crate) struct HeadTail {
    head: Vec<u8>,
    tail: VecDeque<u8>,
    head_capacity: usize,
    tail_capacity: usize,
    total: u64,
}

/// Text produced from a [`HeadTail`] buffer.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct CapturedText {
    pub(crate) text: String,
    /// Bytes dropped from the middle of the stream.
    pub(crate) elided_bytes: u64,
    /// Bytes the process wrote in total.
    pub(crate) total_bytes: u64,
    /// Length of the leading part of `text` that precedes the elision marker.
    head_len: usize,
}

impl CapturedText {
    pub(crate) fn truncated(&self) -> bool {
        self.elided_bytes > 0
    }

    /// The text before the elision marker: everything when nothing was elided. Use this
    /// when the output is parsed rather than shown.
    pub(crate) fn head(&self) -> &str {
        &self.text[..self.head_len]
    }
}

impl HeadTail {
    pub(crate) fn new(head_capacity: usize, tail_capacity: usize) -> Self {
        Self {
            head: Vec::with_capacity(head_capacity.min(READ_BUFFER_SIZE)),
            tail: VecDeque::with_capacity(tail_capacity.min(READ_BUFFER_SIZE)),
            head_capacity,
            tail_capacity,
            total: 0,
        }
    }

    pub(crate) fn push(&mut self, mut bytes: &[u8]) {
        self.total = self.total.saturating_add(bytes.len() as u64);
        let room = self.head_capacity - self.head.len();
        let take = room.min(bytes.len());
        self.head.extend_from_slice(&bytes[..take]);
        bytes = &bytes[take..];
        if bytes.is_empty() || self.tail_capacity == 0 {
            return;
        }
        if bytes.len() >= self.tail_capacity {
            self.tail.clear();
            self.tail.extend(&bytes[bytes.len() - self.tail_capacity..]);
            return;
        }
        let overflow = (self.tail.len() + bytes.len()).saturating_sub(self.tail_capacity);
        self.tail.drain(..overflow);
        self.tail.extend(bytes);
    }

    pub(crate) fn elided_bytes(&self) -> u64 {
        self.total - (self.head.len() + self.tail.len()) as u64
    }

    /// Render the retained bytes as text, marking where the middle was dropped.
    ///
    /// Invalid UTF-8 becomes U+FFFD; a multi-byte character cut by the elision is removed
    /// rather than rendered as garbage.
    pub(crate) fn render(&self) -> CapturedText {
        let elided_bytes = self.elided_bytes();
        let tail = self.tail.iter().copied().collect::<Vec<_>>();
        let (text, head_len) = if elided_bytes == 0 {
            let mut all = self.head.clone();
            all.extend_from_slice(&tail);
            let text = String::from_utf8_lossy(&all).into_owned();
            let head_len = text.len();
            (text, head_len)
        } else {
            let head = complete_utf8_prefix(&self.head);
            let tail = skip_utf8_continuation(&tail);
            let mut text = String::from_utf8_lossy(head).into_owned();
            let head_len = text.len();
            if !text.is_empty() && !text.ends_with('\n') {
                text.push('\n');
            }
            text.push_str(&format!("… [{elided_bytes} bytes elided] …\n"));
            text.push_str(&String::from_utf8_lossy(tail));
            (text, head_len)
        };
        CapturedText { text, elided_bytes, total_bytes: self.total, head_len }
    }
}

/// Drop a trailing multi-byte character that was cut off mid-sequence.
pub(crate) fn complete_utf8_prefix(bytes: &[u8]) -> &[u8] {
    match std::str::from_utf8(bytes) {
        Err(error) if error.error_len().is_none() => &bytes[..error.valid_up_to()],
        _ => bytes,
    }
}

/// Drop leading continuation bytes left over from a character cut off mid-sequence.
pub(crate) fn skip_utf8_continuation(bytes: &[u8]) -> &[u8] {
    let skip = bytes.iter().take(3).take_while(|byte| (**byte & 0xC0) == 0x80).count();
    &bytes[skip..]
}

// ---------------------------------------------------------------------------
// Environment scrubbing
// ---------------------------------------------------------------------------

/// Decides which inherited environment variables a spawned process may see.
///
/// Variables whose names look like credentials are removed unless explicitly allowed, so
/// provider API keys held by the harness process never reach commands the model runs. See
/// [`is_sensitive_env_name`] for the exact rule.
#[derive(Clone, Debug, Default)]
pub struct EnvPolicy {
    allowed: BTreeSet<String>,
}

impl EnvPolicy {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Let one credential-like variable through, for example `GH_TOKEN`.
    #[must_use]
    pub fn allow(mut self, name: impl Into<String>) -> Self {
        self.allowed.insert(normalize_env_name(&name.into()));
        self
    }

    /// Whether a variable with this name is withheld from spawned processes.
    #[must_use]
    pub fn is_scrubbed(&self, name: &str) -> bool {
        is_sensitive_env_name(name) && !self.allowed.contains(&normalize_env_name(name))
    }

    /// Filter an inherited environment down to the variables a child may see.
    pub fn scrub<I, K, V>(&self, inherited: I) -> Vec<(OsString, OsString)>
    where
        I: IntoIterator<Item = (K, V)>,
        K: AsRef<OsStr>,
        V: AsRef<OsStr>,
    {
        inherited
            .into_iter()
            .filter(|(name, _)| !self.is_scrubbed(&name.as_ref().to_string_lossy()))
            .map(|(name, value)| (name.as_ref().to_os_string(), value.as_ref().to_os_string()))
            .collect()
    }

    /// Replace `command`'s environment with the scrubbed process environment plus the
    /// non-interactive defaults every harness-spawned process gets.
    pub(crate) fn apply(&self, command: &mut Command, workspace_root: &Path) {
        self.apply_from(command, workspace_root, std::env::vars_os());
    }

    pub(crate) fn apply_from<I, K, V>(
        &self,
        command: &mut Command,
        workspace_root: &Path,
        inherited: I,
    ) where
        I: IntoIterator<Item = (K, V)>,
        K: AsRef<OsStr>,
        V: AsRef<OsStr>,
    {
        command.env_clear();
        command.envs(self.scrub(inherited));
        for (name, value) in NON_INTERACTIVE_ENV {
            command.env(name, value);
        }
        command.env("HARNESS", "1").env("HARNESS_WORKSPACE", workspace_root);
    }
}

/// Variables forced on every spawned process so tools never prompt, page, or colourize.
pub(crate) const NON_INTERACTIVE_ENV: [(&str, &str); 6] = [
    ("CI", "1"),
    ("TERM", "dumb"),
    ("NO_COLOR", "1"),
    ("GIT_TERMINAL_PROMPT", "0"),
    ("PAGER", "cat"),
    ("GIT_PAGER", "cat"),
];

fn normalize_env_name(name: &str) -> String {
    name.to_ascii_uppercase()
}

/// Whether an environment variable name looks like it carries a credential.
///
/// Matching is case-insensitive. A name is sensitive when it ends in `_API_KEY`, `_TOKEN`,
/// `_SECRET`, `_PASSWORD`, `_PASSWD`, `_ACCESS_KEY`, `_PRIVATE_KEY` or `_CREDENTIALS`,
/// contains `_SECRET_` (as in `AWS_SECRET_ACCESS_KEY`), or is exactly one of those words
/// without the leading underscore.
#[must_use]
pub fn is_sensitive_env_name(name: &str) -> bool {
    const SUFFIXES: [&str; 8] = [
        "_API_KEY",
        "_TOKEN",
        "_SECRET",
        "_PASSWORD",
        "_PASSWD",
        "_ACCESS_KEY",
        "_PRIVATE_KEY",
        "_CREDENTIALS",
    ];
    let name = normalize_env_name(name);
    name.contains("_SECRET_")
        || SUFFIXES.iter().any(|suffix| name.ends_with(suffix) || name == suffix[1..])
}

// ---------------------------------------------------------------------------
// Process groups
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum GroupSignal {
    Terminate,
    Kill,
}

/// Owns the process group of a spawned child and kills it if dropped while armed.
///
/// A tool future can be dropped at any await point (the registry races every call against
/// its own timeout and cancellation). `kill_on_drop` only reaches the direct child, so this
/// guard takes care of grandchildren.
#[derive(Debug)]
pub(crate) struct ProcessGroup {
    id: Option<u32>,
    armed: bool,
}

impl ProcessGroup {
    /// Make `command` the leader of a new process group. Call before spawning.
    pub(crate) fn configure(command: &mut Command) {
        #[cfg(unix)]
        command.process_group(0);
        #[cfg(not(unix))]
        let _ = command;
    }

    /// Take responsibility for the group led by `child`.
    pub(crate) fn of(child: &Child) -> Self {
        Self { id: child.id(), armed: true }
    }

    /// Signal every process in the group and wait for the signal to be delivered.
    pub(crate) async fn signal(&self, signal: GroupSignal) {
        let Some(id) = self.id else { return };
        let (program, args) = group_signal_command(id, signal);
        let _ = Command::new(program)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .await;
    }

    /// The group has been reaped; dropping the guard must not signal a recycled ID.
    pub(crate) fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for ProcessGroup {
    fn drop(&mut self) {
        let (true, Some(id)) = (self.armed, self.id) else { return };
        let (program, args) = group_signal_command(id, GroupSignal::Kill);
        // Synchronous on purpose: this also runs while the runtime or the whole process is
        // shutting down, when a detached thread or task might never get to send the signal.
        let _ = std::process::Command::new(program)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

#[cfg(unix)]
fn group_signal_command(id: u32, signal: GroupSignal) -> (&'static str, Vec<String>) {
    let name = match signal {
        GroupSignal::Terminate => "TERM",
        GroupSignal::Kill => "KILL",
    };
    // A negative operand addresses the whole process group.
    ("kill", vec!["-s".into(), name.into(), "--".into(), format!("-{id}")])
}

#[cfg(not(unix))]
fn group_signal_command(id: u32, _signal: GroupSignal) -> (&'static str, Vec<String>) {
    ("taskkill", vec!["/PID".into(), id.to_string(), "/T".into(), "/F".into()])
}

/// Stop a child and its group: `SIGTERM`, then `SIGKILL` once `grace` has passed.
pub(crate) async fn terminate(
    child: &mut Child,
    group: &ProcessGroup,
    grace: Duration,
) -> std::io::Result<ExitStatus> {
    if !grace.is_zero() {
        group.signal(GroupSignal::Terminate).await;
        if let Ok(status) = time::timeout(grace, child.wait()).await {
            // The leader is gone; make sure nothing in its group survived the request.
            group.signal(GroupSignal::Kill).await;
            return status;
        }
    }
    group.signal(GroupSignal::Kill).await;
    let _ = child.start_kill();
    child.wait().await
}

// ---------------------------------------------------------------------------
// The shared runner
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Capture {
    /// Both streams share one pipe, preserving the order in which the process wrote them.
    Merged,
    /// Standard output and standard error are captured into separate buffers.
    Separate,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct ProcessLimits {
    pub(crate) timeout: Duration,
    pub(crate) kill_grace: Duration,
    /// `(head, tail)` bytes retained from standard output (or the merged stream).
    pub(crate) stdout: (usize, usize),
    /// `(head, tail)` bytes retained from standard error when captured separately.
    pub(crate) stderr: (usize, usize),
}

#[derive(Debug)]
pub(crate) struct ProcessOutcome {
    pub(crate) status: ExitStatus,
    pub(crate) timed_out: bool,
    /// Standard output, or both streams when captured with [`Capture::Merged`].
    pub(crate) stdout: CapturedText,
    pub(crate) stderr: CapturedText,
    pub(crate) duration: Duration,
    /// Background children outlived the command while holding its output open, and were
    /// killed so the call could return.
    pub(crate) lingering_killed: bool,
}

impl ProcessOutcome {
    #[cfg(unix)]
    pub(crate) fn signal(&self) -> Option<i32> {
        std::os::unix::process::ExitStatusExt::signal(&self.status)
    }

    #[cfg(not(unix))]
    pub(crate) fn signal(&self) -> Option<i32> {
        None
    }
}

/// Split a tool-level timeout into the time a command may run and its kill grace.
///
/// The registry abandons a tool call at `ceiling`, which would discard partial output. The
/// command is therefore stopped slightly earlier so the result can still be reported.
pub(crate) fn plan_timeout(
    requested_ms: Option<u64>,
    ceiling: Duration,
    kill_grace: Duration,
) -> (Duration, Duration) {
    let slack = Duration::from_millis(250);
    let reserve = (kill_grace + slack).min(ceiling / 2);
    let cap = ceiling.saturating_sub(reserve);
    let timeout = requested_ms.map_or(cap, Duration::from_millis).min(cap);
    let grace = kill_grace.min(reserve.saturating_sub(slack.min(reserve / 2)));
    (timeout.max(Duration::from_millis(1)), grace)
}

type BoxedReader = Pin<Box<dyn AsyncRead + Send>>;
type Sink = Arc<Mutex<HeadTail>>;

/// Run `command` to completion with a closed standard input and bounded capture.
///
/// The caller configures the program, arguments, working directory and environment; this
/// function owns standard streams, the process group, the timeout and cancellation. A
/// timeout is reported through [`ProcessOutcome::timed_out`] together with whatever output
/// was produced; cancellation returns [`ToolError::Cancelled`].
pub(crate) async fn run_process(
    mut command: Command,
    label: &str,
    capture: Capture,
    limits: ProcessLimits,
    cancellation: &CancellationToken,
) -> Result<ProcessOutcome, ToolError> {
    if cancellation.is_cancelled() {
        return Err(ToolError::Cancelled);
    }
    let io_error = |error| ToolError::io(label, error);
    command.stdin(Stdio::null()).kill_on_drop(true);
    ProcessGroup::configure(&mut command);

    let merged_reader = if capture == Capture::Merged {
        configure_merged_output(&mut command).map_err(io_error)?
    } else {
        None
    };
    if merged_reader.is_none() {
        command.stdout(Stdio::piped()).stderr(Stdio::piped());
    }

    let started = Instant::now();
    let mut child = command.spawn().map_err(io_error)?;
    // The command still holds the parent's copies of the pipe ends; release them so the
    // readers see end-of-file when the process exits.
    drop(command);
    let mut group = ProcessGroup::of(&child);

    let stdout_sink: Sink = Arc::new(Mutex::new(HeadTail::new(limits.stdout.0, limits.stdout.1)));
    let stderr_sink: Sink = Arc::new(Mutex::new(HeadTail::new(limits.stderr.0, limits.stderr.1)));
    let mut readers: Vec<JoinHandle<()>> = Vec::with_capacity(2);
    if let Some(reader) = merged_reader {
        readers.push(tokio::spawn(pump(reader, Arc::clone(&stdout_sink))));
    } else {
        let merged = capture == Capture::Merged;
        if let Some(stdout) = child.stdout.take() {
            readers.push(tokio::spawn(pump(Box::pin(stdout), Arc::clone(&stdout_sink))));
        }
        if let Some(stderr) = child.stderr.take() {
            let sink = if merged { &stdout_sink } else { &stderr_sink };
            readers.push(tokio::spawn(pump(Box::pin(stderr), Arc::clone(sink))));
        }
    }

    let deadline = time::sleep(limits.timeout);
    tokio::pin!(deadline);
    let mut timed_out = false;
    let status = tokio::select! {
        biased;
        () = cancellation.cancelled() => {
            let _ = terminate(&mut child, &group, Duration::ZERO).await;
            group.disarm();
            abort_all(&readers);
            return Err(ToolError::Cancelled);
        }
        () = &mut deadline => {
            timed_out = true;
            terminate(&mut child, &group, limits.kill_grace).await
        }
        status = child.wait() => status,
    };
    let status = match status {
        Ok(status) => status,
        Err(error) => {
            abort_all(&readers);
            return Err(io_error(error));
        }
    };

    // The leader has exited. Readers normally finish at once; if a background child still
    // holds the pipe open, kill what is left of the group instead of waiting on it.
    let mut lingering_killed = false;
    if !join_readers(&mut readers, READER_GRACE).await {
        lingering_killed = true;
        group.signal(GroupSignal::Kill).await;
        if !join_readers(&mut readers, READER_GRACE).await {
            abort_all(&readers);
        }
    }
    group.disarm();

    let stdout = lock(&stdout_sink).render();
    let stderr = lock(&stderr_sink).render();
    Ok(ProcessOutcome {
        status,
        timed_out,
        stdout,
        stderr,
        duration: started.elapsed(),
        lingering_killed,
    })
}

/// Point both output streams at one pipe so their relative order is preserved.
#[cfg(unix)]
fn configure_merged_output(command: &mut Command) -> std::io::Result<Option<BoxedReader>> {
    let (sender, receiver) = tokio::net::unix::pipe::pipe()?;
    let stdout = sender.into_blocking_fd()?;
    let stderr = stdout.try_clone()?;
    command.stdout(Stdio::from(stdout)).stderr(Stdio::from(stderr));
    Ok(Some(Box::pin(receiver)))
}

/// Without a shareable pipe the streams are read separately and interleaved on arrival.
#[cfg(not(unix))]
fn configure_merged_output(_command: &mut Command) -> std::io::Result<Option<BoxedReader>> {
    Ok(None)
}

async fn pump(mut reader: BoxedReader, sink: Sink) {
    let mut buffer = [0_u8; READ_BUFFER_SIZE];
    loop {
        match reader.read(&mut buffer).await {
            Ok(0) | Err(_) => return,
            Ok(read) => lock(&sink).push(&buffer[..read]),
        }
    }
}

fn lock(sink: &Sink) -> std::sync::MutexGuard<'_, HeadTail> {
    sink.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Wait up to `grace` for every reader; returns whether all of them finished.
async fn join_readers(readers: &mut Vec<JoinHandle<()>>, grace: Duration) -> bool {
    let deadline = time::Instant::now() + grace;
    while let Some(reader) = readers.last_mut() {
        if time::timeout_at(deadline, reader).await.is_err() {
            return false;
        }
        readers.pop();
    }
    true
}

fn abort_all(readers: &[JoinHandle<()>]) {
    for reader in readers {
        reader.abort();
    }
}

// ---------------------------------------------------------------------------
// Shell selection
// ---------------------------------------------------------------------------

/// How command lines are handed to a shell.
#[derive(Clone, Debug)]
pub struct ShellConfig {
    login: bool,
    env: EnvPolicy,
    sandbox: Option<Arc<Confinement>>,
}

impl Default for ShellConfig {
    fn default() -> Self {
        Self { login: true, env: EnvPolicy::default(), sandbox: None }
    }
}

/// An operating-system sandbox every command of a [`ShellConfig`] runs in.
struct Confinement {
    backend: Box<dyn SandboxBackend>,
    policy: SandboxPolicy,
}

impl std::fmt::Debug for Confinement {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Confinement")
            .field("backend", &self.backend.name())
            .field("policy", &self.policy)
            .finish()
    }
}

/// A command ready to spawn, together with whatever must outlive the child
/// (a sandbox's private temporary directory, for example).
pub(crate) struct PreparedCommand {
    pub command: Command,
    /// Dropping this removes the sandbox's temporary files, so keep it until
    /// the child has exited.
    pub guard: Option<WrappedCommand>,
}

impl ShellConfig {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether `bash` runs as a login shell (`-lc`) and so reads the user's profile.
    ///
    /// Login shells pick up `PATH` additions from version managers, but a profile can also
    /// print output or export credentials again. Disable for hermetic runs.
    #[must_use]
    pub fn login(mut self, login: bool) -> Self {
        self.login = login;
        self
    }

    /// Replace the environment policy applied to every command.
    #[must_use]
    pub fn env_policy(mut self, env: EnvPolicy) -> Self {
        self.env = env;
        self
    }

    /// Run every command inside an operating-system sandbox enforcing
    /// `policy`.
    ///
    /// Fails, rather than silently running unconfined, when the platform has
    /// no usable sandbox for the policy.
    pub fn sandbox(mut self, policy: SandboxPolicy) -> Result<Self, SandboxError> {
        let backend = harness_sandbox::select(&policy)?;
        // The environment is decided here (credentials scrubbed, prompts
        // disabled) and handed to the sandbox verbatim.
        let policy = SandboxPolicy { env: harness_sandbox::EnvPolicy::empty(), ..policy };
        self.sandbox = Some(Arc::new(Confinement { backend, policy }));
        Ok(self)
    }

    /// The name of the sandbox backend in use, if any.
    #[must_use]
    pub fn sandbox_backend(&self) -> Option<&'static str> {
        self.sandbox.as_ref().map(|confinement| confinement.backend.name())
    }

    /// Build the command that runs `line` in `cwd`, with the scrubbed
    /// environment applied and, when configured, wrapped in the sandbox.
    pub(crate) fn command(
        &self,
        line: &str,
        cwd: &Path,
        workspace_root: &Path,
    ) -> Result<PreparedCommand, ToolError> {
        let Some(confinement) = &self.sandbox else {
            let mut command = self.shell_invocation(line);
            command.current_dir(cwd);
            self.env.apply(&mut command, workspace_root);
            return Ok(PreparedCommand { command, guard: None });
        };
        let (program, flag) = self.shell_program();
        let mut sandboxed = SandboxCommand::new(program, cwd).arg(flag).arg(line);
        for (name, value) in self.env.scrub(std::env::vars_os()) {
            // Variables that are not valid Unicode cannot be represented in
            // the sandbox's environment map and are dropped.
            if let (Ok(name), Ok(value)) = (name.into_string(), value.into_string()) {
                sandboxed.env.insert(name, value);
            }
        }
        for (name, value) in NON_INTERACTIVE_ENV {
            sandboxed.env.insert(name.to_owned(), value.to_owned());
        }
        sandboxed.env.insert("HARNESS".into(), "1".into());
        sandboxed.env.insert("HARNESS_SANDBOX".into(), confinement.backend.name().into());
        sandboxed
            .env
            .insert("HARNESS_WORKSPACE".into(), workspace_root.to_string_lossy().into_owned());
        let wrapped =
            confinement.backend.wrap(&sandboxed, &confinement.policy).map_err(|error| {
                ToolError::Failed(format!("the sandbox could not be set up: {error}"))
            })?;
        Ok(PreparedCommand { command: wrapped.to_command(), guard: Some(wrapped) })
    }

    /// The shell and the flag that makes it run a command line.
    fn shell_program(&self) -> (&'static str, &'static str) {
        #[cfg(unix)]
        {
            if bash_available() {
                ("bash", if self.login { "-lc" } else { "-c" })
            } else {
                ("sh", "-c")
            }
        }
        #[cfg(not(unix))]
        {
            ("cmd", "/C")
        }
    }

    #[cfg(unix)]
    fn shell_invocation(&self, line: &str) -> Command {
        if bash_available() {
            let mut command = Command::new("bash");
            command.arg(if self.login { "-lc" } else { "-c" }).arg(line);
            command
        } else {
            // POSIX `sh` has no portable login flag.
            let mut command = Command::new("sh");
            command.arg("-c").arg(line);
            command
        }
    }

    #[cfg(windows)]
    fn shell_invocation(&self, line: &str) -> Command {
        let mut command = Command::new("cmd");
        // `cmd` parses the remainder of its command line itself, so it must not be quoted
        // the way ordinary arguments are.
        command.args(["/D", "/S", "/C"]).raw_arg(cmd_command_argument(line));
        command
    }
}

/// The text that follows `cmd /S /C` to run `line` exactly as written.
///
/// With `/S`, `cmd` removes the first and the last quote of what follows `/C` whenever it
/// starts with a quote, which would mangle a line such as `"C:\Program Files\x.exe" "a b"`.
/// Wrapping the whole line in one more pair of quotes gives it that pair to remove.
#[cfg_attr(not(windows), allow(dead_code, reason = "only `cmd` needs this quoting"))]
fn cmd_command_argument(line: &str) -> String {
    format!("\"{line}\"")
}

/// Whether a `bash` executable is on `PATH`. Looked up once per process.
#[cfg(unix)]
fn bash_available() -> bool {
    static AVAILABLE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *AVAILABLE.get_or_init(|| {
        std::env::var_os("PATH").is_some_and(|path| {
            std::env::split_paths(&path).any(|directory| directory.join("bash").is_file())
        })
    })
}

pub(crate) fn validate_command_line(tool: &str, line: &str) -> Result<(), ToolError> {
    if line.trim().is_empty() {
        return Err(ToolError::invalid(tool, "command must not be empty"));
    }
    if line.contains('\0') {
        return Err(ToolError::invalid(tool, "command must not contain NUL bytes"));
    }
    if line.len() > MAX_COMMAND_LINE_BYTES {
        return Err(ToolError::invalid(
            tool,
            format!("command is longer than {MAX_COMMAND_LINE_BYTES} bytes; put it in a script"),
        ));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// The `bash` tool
// ---------------------------------------------------------------------------

/// Runs a command line through the shell and returns its interleaved output.
#[derive(Clone, Debug, Default)]
pub struct Bash {
    shell: ShellConfig,
}

impl Bash {
    #[must_use]
    pub fn new(shell: ShellConfig) -> Self {
        Self { shell }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct BashArgs {
    command: String,
    cwd: Option<String>,
    timeout_ms: Option<u64>,
}

#[async_trait]
impl Tool for Bash {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "bash".into(),
            description: "Run a shell command line (pipes, redirects, && allowed) in the workspace and return its exit code and interleaved stdout+stderr. Runs non-interactively: stdin is closed, credentials are removed from the environment, and long output keeps only its first and last part. The command and everything it started are killed on timeout. Use bash_background for servers and watchers.".into(),
            input_schema: json!({
                "type": "object",
                "additionalProperties": false,
                "required": ["command"],
                "properties": {
                    "command": { "type": "string", "minLength": 1, "description": "Shell command line to run" },
                    "cwd": { "type": "string", "description": "Workspace-relative working directory; defaults to the workspace root" },
                    "timeout_ms": { "type": "integer", "minimum": 1, "description": "Kill the command after this many milliseconds; capped by the session's tool timeout" }
                }
            }),
        }
    }

    async fn execute(&self, value: Value, context: &ToolContext) -> Result<ToolOutput, ToolError> {
        let args: BashArgs = arguments(value, "bash")?;
        validate_command_line("bash", &args.command)?;
        if args.timeout_ms == Some(0) {
            return Err(ToolError::invalid("bash", "timeout_ms must be at least 1"));
        }
        let cwd =
            validate_working_directory(&context.workspace, args.cwd.as_deref().unwrap_or(""))?;
        let (timeout, kill_grace) =
            plan_timeout(args.timeout_ms, context.timeout, DEFAULT_KILL_GRACE);
        let prepared = self.shell.command(&args.command, &cwd, context.workspace.root())?;
        // Held until the process has finished: it owns the sandbox's files.
        let (command, _sandbox_guard) = (prepared.command, prepared.guard);
        let head = context.max_output_bytes / 2;
        let limits = ProcessLimits {
            timeout,
            kill_grace,
            stdout: (head, context.max_output_bytes - head),
            stderr: (0, 0),
        };
        let outcome =
            run_process(command, "bash", Capture::Merged, limits, &context.cancellation).await?;

        let mut text = outcome.stdout.text.trim_end().to_owned();
        let mut notes = Vec::new();
        if outcome.timed_out {
            notes.push(format!("timed out after {} ms and was killed", timeout.as_millis()));
        } else if let Some(signal) = outcome.signal() {
            notes.push(format!("killed by signal {signal}"));
        } else if let Some(code) = outcome.status.code().filter(|code| *code != 0) {
            notes.push(format!("exit code {code}"));
        }
        if outcome.lingering_killed {
            notes.push(
                "background children were killed; use bash_background to keep a process running"
                    .to_owned(),
            );
        }
        if text.is_empty() && notes.is_empty() {
            text.push_str("(no output)");
        }
        for note in notes {
            if !text.is_empty() {
                text.push('\n');
            }
            text.push_str(&format!("[{note}]"));
        }

        let truncated = outcome.stdout.truncated();
        Ok(ToolOutput::text(text)
            .with_structured(json!({
                "command": args.command,
                "cwd": context.workspace.display_path(&cwd),
                "exit_code": outcome.status.code(),
                "signal": outcome.signal(),
                "success": outcome.status.success() && !outcome.timed_out,
                "timed_out": outcome.timed_out,
                "timeout_ms": u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX),
                "duration_ms": u64::try_from(outcome.duration.as_millis()).unwrap_or(u64::MAX),
                "output_bytes": outcome.stdout.total_bytes,
                "elided_bytes": outcome.stdout.elided_bytes,
                "lingering_children_killed": outcome.lingering_killed,
            }))
            .truncated(truncated))
    }
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use tempfile::tempdir;

    use super::*;
    #[cfg(unix)]
    use crate::Workspace;

    #[test]
    fn cmd_lines_are_wrapped_in_the_quotes_cmd_strips() {
        assert_eq!(cmd_command_argument("echo hi"), r#""echo hi""#);
        assert_eq!(
            cmd_command_argument(r#""C:\Program Files\x.exe" "a b""#),
            r#"""C:\Program Files\x.exe" "a b"""#
        );
        assert_eq!(cmd_command_argument(""), r#""""#);
    }

    #[cfg(unix)]
    fn hermetic() -> Bash {
        Bash::new(ShellConfig::new().login(false))
    }

    #[cfg(unix)]
    fn context(root: &Path) -> ToolContext {
        ToolContext::new(Workspace::new(root).unwrap())
    }

    #[test]
    fn head_tail_keeps_small_streams_intact() {
        let mut buffer = HeadTail::new(8, 8);
        buffer.push(b"hello ");
        buffer.push(b"world");
        let rendered = buffer.render();
        assert_eq!(rendered.text, "hello world");
        assert_eq!(rendered.head(), "hello world");
        assert_eq!(rendered.elided_bytes, 0);
        assert_eq!(rendered.total_bytes, 11);
        assert!(!rendered.truncated());
    }

    #[test]
    fn head_tail_elides_the_middle_and_counts_it() {
        let mut buffer = HeadTail::new(4, 4);
        for chunk in [&b"abcdef"[..], b"ghij", b"klmnopqrstuvwxyz"] {
            buffer.push(chunk);
        }
        let rendered = buffer.render();
        assert_eq!(rendered.text, "abcd\n… [18 bytes elided] …\nwxyz");
        assert_eq!(rendered.head(), "abcd");
        assert_eq!(rendered.elided_bytes, 18);
        assert_eq!(rendered.total_bytes, 26);
    }

    #[test]
    fn head_tail_memory_stays_bounded_for_huge_streams() {
        let mut buffer = HeadTail::new(16, 16);
        let chunk = [b'x'; 4096];
        for _ in 0..1024 {
            buffer.push(&chunk);
        }
        assert_eq!(buffer.head.len(), 16);
        assert_eq!(buffer.tail.len(), 16);
        assert_eq!(buffer.elided_bytes(), 4096 * 1024 - 32);
    }

    #[test]
    fn head_tail_without_a_tail_keeps_only_the_head() {
        let mut buffer = HeadTail::new(3, 0);
        buffer.push(b"abcdef");
        let rendered = buffer.render();
        assert!(rendered.text.starts_with("abc\n"));
        assert_eq!(rendered.elided_bytes, 3);
    }

    #[test]
    fn head_tail_never_renders_half_a_character_at_the_cut() {
        // "é" is two bytes; a head of 2 cuts the second one, a tail of 2 starts mid-way.
        let mut buffer = HeadTail::new(2, 2);
        buffer.push("aéxxxxéb".as_bytes());
        let rendered = buffer.render();
        assert!(!rendered.text.contains('\u{FFFD}'), "{:?}", rendered.text);
        assert!(rendered.text.starts_with("a\n"));
        assert!(rendered.text.ends_with("\nb"));
    }

    #[test]
    fn sensitive_names_cover_provider_credentials() {
        for name in [
            "ANTHROPIC_API_KEY",
            "OPENAI_API_KEY",
            "GH_TOKEN",
            "github_token",
            "AWS_SECRET_ACCESS_KEY",
            "AWS_SESSION_TOKEN",
            "CLIENT_SECRET",
            "DB_PASSWORD",
            "SSH_PRIVATE_KEY",
            "GOOGLE_APPLICATION_CREDENTIALS",
            "API_KEY",
            "TOKEN",
        ] {
            assert!(is_sensitive_env_name(name), "{name} should be scrubbed");
        }
        for name in ["PATH", "HOME", "TOKENIZERS_PARALLELISM", "KEYBOARD", "SECRETARY", "LANG"] {
            assert!(!is_sensitive_env_name(name), "{name} should be inherited");
        }
    }

    #[test]
    fn scrub_removes_credentials_unless_allow_listed() {
        let inherited =
            [("PATH", "/bin"), ("OPENAI_API_KEY", "value"), ("GH_TOKEN", "value"), ("HOME", "/h")];
        let names = |policy: &EnvPolicy| {
            policy
                .scrub(inherited)
                .into_iter()
                .map(|(name, _)| name.to_string_lossy().into_owned())
                .collect::<Vec<_>>()
        };
        assert_eq!(names(&EnvPolicy::new()), ["PATH", "HOME"]);
        let policy = EnvPolicy::new().allow("gh_token");
        assert_eq!(names(&policy), ["PATH", "GH_TOKEN", "HOME"]);
        assert!(policy.is_scrubbed("OPENAI_API_KEY"));
        assert!(!policy.is_scrubbed("GH_TOKEN"));
    }

    #[test]
    fn timeout_plan_leaves_room_to_report_partial_output() {
        let ceiling = Duration::from_secs(120);
        let (timeout, grace) = plan_timeout(None, ceiling, DEFAULT_KILL_GRACE);
        assert!(timeout + grace < ceiling);
        assert_eq!(grace, DEFAULT_KILL_GRACE);
        let (timeout, _) = plan_timeout(Some(50), ceiling, DEFAULT_KILL_GRACE);
        assert_eq!(timeout, Duration::from_millis(50));
        let (timeout, _) = plan_timeout(Some(u64::MAX), ceiling, DEFAULT_KILL_GRACE);
        assert!(timeout < ceiling);
        // A tiny ceiling still yields a usable, non-zero plan.
        let (timeout, grace) = plan_timeout(None, Duration::from_millis(10), DEFAULT_KILL_GRACE);
        assert!(timeout >= Duration::from_millis(1));
        assert!(timeout + grace <= Duration::from_millis(10));
    }

    #[cfg(unix)]
    mod unix {
        use std::time::Duration;

        use serde_json::json;

        use super::*;

        fn process_alive(pid: &str) -> bool {
            std::process::Command::new("kill")
                .args(["-0", pid])
                .stderr(Stdio::null())
                .status()
                .is_ok_and(|status| status.success())
        }

        async fn wait_until_dead(pid: &str) -> bool {
            for _ in 0..100 {
                if !process_alive(pid) {
                    return true;
                }
                time::sleep(Duration::from_millis(20)).await;
            }
            false
        }

        #[tokio::test]
        async fn reports_exit_code_and_preserves_stream_order() {
            let temp = tempdir().unwrap();
            let output = hermetic()
                .execute(
                    json!({"command": "echo one; echo two >&2; echo three; exit 3"}),
                    &context(temp.path()),
                )
                .await
                .unwrap();
            assert_eq!(output.output, "one\ntwo\nthree\n[exit code 3]");
            assert_eq!(output.structured["exit_code"], 3);
            assert_eq!(output.structured["success"], false);
            assert_eq!(output.structured["timed_out"], false);
            assert_eq!(output.structured["signal"], Value::Null);
            assert!(output.structured["duration_ms"].is_u64());
            assert!(!output.truncated);
        }

        #[tokio::test]
        async fn successful_silent_command_says_so() {
            let temp = tempdir().unwrap();
            let output = hermetic()
                .execute(json!({"command": "true"}), &context(temp.path()))
                .await
                .unwrap();
            assert_eq!(output.output, "(no output)");
            assert_eq!(output.structured["success"], true);
        }

        #[tokio::test]
        async fn shell_features_work() {
            let temp = tempdir().unwrap();
            let output = hermetic()
                .execute(
                    json!({"command": "printf 'b\\na\\n' | sort > sorted.txt && cat sorted.txt"}),
                    &context(temp.path()),
                )
                .await
                .unwrap();
            assert_eq!(output.output, "a\nb");
            assert!(temp.path().join("sorted.txt").exists());
        }

        #[tokio::test]
        async fn default_login_shell_runs_commands() {
            let temp = tempdir().unwrap();
            let output = Bash::default()
                .execute(json!({"command": "echo harness-marker"}), &context(temp.path()))
                .await
                .unwrap();
            assert!(output.output.contains("harness-marker"));
        }

        #[tokio::test]
        async fn runs_in_a_validated_subdirectory() {
            let temp = tempdir().unwrap();
            std::fs::create_dir(temp.path().join("sub")).unwrap();
            let context = context(temp.path());
            let output = hermetic()
                .execute(json!({"command": "pwd", "cwd": "sub"}), &context)
                .await
                .unwrap();
            assert!(output.output.ends_with("/sub"));
            assert_eq!(output.structured["cwd"], "sub");

            for cwd in ["..", "/tmp", "missing"] {
                let error = hermetic()
                    .execute(json!({"command": "pwd", "cwd": cwd}), &context)
                    .await
                    .unwrap_err();
                assert!(
                    matches!(error, ToolError::OutsideWorkspace(_) | ToolError::Io { .. }),
                    "{cwd}: {error}"
                );
            }
        }

        #[tokio::test]
        async fn rejects_malformed_arguments() {
            let temp = tempdir().unwrap();
            let context = context(temp.path());
            for arguments in [
                json!({}),
                json!({"command": "   "}),
                json!({"command": "echo a\u{0}b"}),
                json!({"command": "true", "timeout_ms": 0}),
                json!({"command": "true", "unknown": 1}),
            ] {
                let error = hermetic().execute(arguments.clone(), &context).await.unwrap_err();
                assert!(matches!(error, ToolError::InvalidArguments { .. }), "{arguments}");
            }
        }

        #[tokio::test]
        async fn stdin_is_closed_and_environment_is_non_interactive() {
            let temp = tempdir().unwrap();
            let output = hermetic()
                .execute(
                    json!({"command": "cat; echo \"$CI|$TERM|$NO_COLOR|$GIT_TERMINAL_PROMPT|$PAGER|$HARNESS\""}),
                    &context(temp.path()),
                )
                .await
                .unwrap();
            assert_eq!(output.output, "1|dumb|1|0|cat|1");
        }

        #[tokio::test]
        async fn credentials_are_not_inherited_by_children() {
            let temp = tempdir().unwrap();
            let fake = ["fake", "value"].concat();
            let mut command = Command::new("sh");
            command
                .args(["-c", "echo ${PROVIDER_API_KEY:-unset}/${KEPT:-unset}/${GH_TOKEN:-unset}"]);
            EnvPolicy::new().allow("GH_TOKEN").apply_from(
                &mut command,
                temp.path(),
                [
                    ("PATH", std::env::var("PATH").unwrap().as_str()),
                    ("PROVIDER_API_KEY", fake.as_str()),
                    ("KEPT", "kept"),
                    ("GH_TOKEN", "allowed"),
                ],
            );
            let limits = ProcessLimits {
                timeout: Duration::from_secs(10),
                kill_grace: Duration::ZERO,
                stdout: (64, 64),
                stderr: (0, 0),
            };
            let outcome =
                run_process(command, "sh", Capture::Merged, limits, &CancellationToken::new())
                    .await
                    .unwrap();
            assert_eq!(outcome.stdout.text, "unset/kept/allowed\n");
        }

        #[tokio::test]
        async fn large_output_keeps_head_and_tail_only() {
            let temp = tempdir().unwrap();
            let mut context = context(temp.path());
            context.max_output_bytes = 1024;
            let output = hermetic()
                .execute(json!({"command": "seq 1 200000; echo last-line >&2"}), &context)
                .await
                .unwrap();
            assert!(output.truncated);
            assert!(output.output.starts_with("1\n2\n3\n"));
            assert!(output.output.ends_with("200000\nlast-line"));
            assert!(output.output.contains("bytes elided"));
            assert!(output.output.len() < 1024 + 64);
            assert!(output.structured["elided_bytes"].as_u64().unwrap() > 1_000_000);
        }

        #[tokio::test]
        async fn reports_the_signal_that_killed_the_command() {
            let temp = tempdir().unwrap();
            let output = hermetic()
                .execute(json!({"command": "kill -KILL $$"}), &context(temp.path()))
                .await
                .unwrap();
            assert_eq!(output.structured["signal"], 9);
            assert_eq!(output.structured["exit_code"], Value::Null);
            assert!(output.output.contains("[killed by signal 9]"));
        }

        #[tokio::test]
        async fn timeout_kills_the_whole_process_group_and_keeps_partial_output() {
            let temp = tempdir().unwrap();
            let started = Instant::now();
            let output = hermetic()
                .execute(
                    json!({"command": "sleep 300 & echo $!; sleep 300", "timeout_ms": 300}),
                    &context(temp.path()),
                )
                .await
                .unwrap();
            assert!(started.elapsed() < Duration::from_secs(10));
            assert_eq!(output.structured["timed_out"], true);
            assert_eq!(output.structured["success"], false);
            assert_eq!(output.structured["timeout_ms"], 300);
            let pid = output.output.lines().next().unwrap().to_owned();
            assert!(pid.parse::<u32>().is_ok(), "expected a pid, got {:?}", output.output);
            assert!(output.output.contains("timed out after 300 ms"));
            assert!(wait_until_dead(&pid).await, "grandchild {pid} survived the timeout");
        }

        #[tokio::test]
        async fn timeout_escalates_when_sigterm_is_ignored() {
            let temp = tempdir().unwrap();
            let mut context = context(temp.path());
            context.timeout = Duration::from_secs(4);
            let started = Instant::now();
            let output = hermetic()
                .execute(
                    json!({"command": "trap '' TERM; echo armed; while :; do sleep 1; done", "timeout_ms": 200}),
                    &context,
                )
                .await
                .unwrap();
            assert_eq!(output.structured["timed_out"], true);
            assert!(output.output.starts_with("armed"));
            assert!(started.elapsed() < Duration::from_secs(4));
        }

        #[tokio::test]
        async fn cancellation_kills_the_process_group() {
            let temp = tempdir().unwrap();
            let context = context(temp.path());
            let marker = temp.path().join("pid");
            let cancel = context.cancellation.clone();
            let watcher = marker.clone();
            tokio::spawn(async move {
                while !watcher.exists() {
                    time::sleep(Duration::from_millis(10)).await;
                }
                time::sleep(Duration::from_millis(50)).await;
                cancel.cancel();
            });
            let error = hermetic()
                .execute(json!({"command": "sleep 300 & echo $! > pid; wait"}), &context)
                .await
                .unwrap_err();
            assert!(matches!(error, ToolError::Cancelled));
            let pid = std::fs::read_to_string(marker).unwrap().trim().to_owned();
            assert!(wait_until_dead(&pid).await, "grandchild {pid} survived cancellation");
        }

        #[tokio::test]
        async fn dropping_the_call_kills_the_process_group() {
            let temp = tempdir().unwrap();
            let context = context(temp.path());
            let marker = temp.path().join("pid");
            let tool = hermetic();
            let call =
                tool.execute(json!({"command": "sleep 300 & echo $! > pid; wait"}), &context);
            let abandoned = time::timeout(Duration::from_secs(10), async {
                tokio::select! {
                    _ = call => panic!("command should still be running"),
                    () = async {
                        while !marker.exists() {
                            time::sleep(Duration::from_millis(10)).await;
                        }
                        time::sleep(Duration::from_millis(50)).await;
                    } => {}
                }
            });
            abandoned.await.unwrap();
            let pid = std::fs::read_to_string(marker).unwrap().trim().to_owned();
            assert!(wait_until_dead(&pid).await, "grandchild {pid} survived the dropped call");
        }

        #[tokio::test]
        async fn background_children_cannot_hold_the_call_open() {
            let temp = tempdir().unwrap();
            let started = Instant::now();
            let output = hermetic()
                .execute(json!({"command": "sleep 300 & echo started"}), &context(temp.path()))
                .await
                .unwrap();
            assert!(started.elapsed() < Duration::from_secs(10));
            assert!(output.output.starts_with("started"));
            assert_eq!(output.structured["lingering_children_killed"], true);
            assert_eq!(output.structured["exit_code"], 0);
        }

        #[tokio::test]
        async fn missing_program_is_an_actionable_error() {
            let temp = tempdir().unwrap();
            let output = hermetic()
                .execute(
                    json!({"command": "definitely-not-a-real-program-xyz"}),
                    &context(temp.path()),
                )
                .await
                .unwrap();
            assert_eq!(output.structured["exit_code"], 127);
            assert!(output.output.contains("not found"));
        }
    }
}
