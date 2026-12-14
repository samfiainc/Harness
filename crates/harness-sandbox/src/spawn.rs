//! Running a sandboxed command to completion with bounded output, timeout and cancellation.

use std::process::Stdio;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::Child;
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::backend::{SandboxBackend, select};
use crate::command::{Cleanup, SandboxCommand};
use crate::denial::{SandboxDenial, detect_denial};
use crate::error::SandboxError;
use crate::output::{BoundedBuffer, CapturedOutput};
use crate::policy::SandboxPolicy;

/// Default per-stream capture limit: 1 MiB.
pub const DEFAULT_MAX_OUTPUT_BYTES: usize = 1024 * 1024;

/// Default time to wait for the output pipes to close after the command has ended.
pub const DEFAULT_DRAIN_GRACE: Duration = Duration::from_secs(2);

/// Limits and input for one sandboxed run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SpawnOptions {
    /// Kill the command (and its process group) after this long. `None` means no limit.
    pub timeout: Option<Duration>,
    /// Bytes retained from each of stdout and stderr; the rest is counted and dropped.
    pub max_output_bytes: usize,
    /// Bytes written to the command's stdin, which is then closed. `None` connects `/dev/null`.
    pub stdin: Option<Vec<u8>>,
    /// How long to keep reading output after the command has ended, in case a process that
    /// escaped the process group still holds a pipe open.
    pub drain_grace: Duration,
}

impl Default for SpawnOptions {
    fn default() -> Self {
        Self {
            timeout: None,
            max_output_bytes: DEFAULT_MAX_OUTPUT_BYTES,
            stdin: None,
            drain_grace: DEFAULT_DRAIN_GRACE,
        }
    }
}

impl SpawnOptions {
    /// Default options with a timeout.
    #[must_use]
    pub fn with_timeout(timeout: Duration) -> Self {
        Self { timeout: Some(timeout), ..Self::default() }
    }
}

/// Why a sandboxed run ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Termination {
    /// The command exited by itself (possibly killed by a signal it or a peer raised).
    Exited,
    /// The cancellation token fired and the process group was killed.
    Cancelled,
    /// The timeout elapsed and the process group was killed.
    TimedOut,
}

/// How the command's process ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ExitSummary {
    /// Exit code, when the process exited normally.
    pub code: Option<i32>,
    /// Terminating signal, when the process was killed by one (Unix only).
    ///
    /// Seatbelt runs the command in the launcher's own process, so signals are reported here
    /// exactly. bubblewrap stays in between and reports a signal-killed command as exit code
    /// `128 + signal` instead.
    pub signal: Option<i32>,
}

impl ExitSummary {
    fn from_status(status: std::process::ExitStatus) -> Self {
        #[cfg(unix)]
        let signal = std::os::unix::process::ExitStatusExt::signal(&status);
        #[cfg(not(unix))]
        let signal = None;
        Self { code: status.code(), signal }
    }

    /// Whether the process exited with code zero.
    #[must_use]
    pub fn success(&self) -> bool {
        self.code == Some(0)
    }
}

/// The result of a sandboxed run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SandboxOutput {
    /// How the process ended.
    pub exit: ExitSummary,
    /// Why the run ended.
    pub termination: Termination,
    /// Captured standard output.
    pub stdout: CapturedOutput,
    /// Captured standard error.
    pub stderr: CapturedOutput,
    /// Wall-clock time from spawn to exit.
    pub duration: Duration,
    /// Set when the failure looks like it was caused by the sandbox; see [`detect_denial`].
    pub denial: Option<SandboxDenial>,
    /// Name of the backend that confined the command.
    pub backend: &'static str,
}

impl SandboxOutput {
    /// Whether the command ran to completion and exited with code zero.
    #[must_use]
    pub fn success(&self) -> bool {
        self.termination == Termination::Exited && self.exit.success()
    }
}

/// Runs commands under a [`SandboxBackend`].
#[derive(Debug)]
pub struct Sandbox {
    backend: Box<dyn SandboxBackend>,
}

impl Sandbox {
    /// Use an explicit backend.
    #[must_use]
    pub fn new(backend: Box<dyn SandboxBackend>) -> Self {
        Self { backend }
    }

    /// Use the backend [`select`] picks for `policy`, failing closed when none is usable.
    pub fn for_policy(policy: &SandboxPolicy) -> Result<Self, SandboxError> {
        select(policy).map(Self::new)
    }

    /// The backend in use.
    #[must_use]
    pub fn backend(&self) -> &dyn SandboxBackend {
        self.backend.as_ref()
    }

    /// Start `command` confined by `policy`. Must be called from within a Tokio runtime.
    ///
    /// The command runs in its own process group with piped, bounded output. Cancelling
    /// `cancellation`, exceeding [`SpawnOptions::timeout`], or dropping the returned handle
    /// kills the whole group.
    pub fn spawn(
        &self,
        command: &SandboxCommand,
        policy: &SandboxPolicy,
        options: SpawnOptions,
        cancellation: CancellationToken,
    ) -> Result<SandboxedChild, SandboxError> {
        let wrapped = self.backend.wrap(command, policy)?;
        let mut process = wrapped.to_command();
        process
            .stdin(if options.stdin.is_some() { Stdio::piped() } else { Stdio::null() })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        #[cfg(unix)]
        process.process_group(0);
        let started = Instant::now();
        let mut child = process.spawn().map_err(|error| {
            SandboxError::io(format!("start `{}`", wrapped.program.to_string_lossy()), error)
        })?;
        tracing::debug!(
            backend = wrapped.backend,
            pid = child.id(),
            program = %command.program.to_string_lossy(),
            "spawned sandboxed command"
        );
        if let (Some(mut stdin), Some(input)) = (child.stdin.take(), options.stdin) {
            tokio::spawn(async move {
                // A command that exits without reading its input is not an error.
                let _ = stdin.write_all(&input).await;
                let _ = stdin.shutdown().await;
            });
        }
        let stdout = Capture::start(child.stdout.take(), options.max_output_bytes);
        let stderr = Capture::start(child.stderr.take(), options.max_output_bytes);
        Ok(SandboxedChild {
            process_group: child.id(),
            child,
            stdout,
            stderr,
            cleanup: wrapped.cleanup,
            backend: wrapped.backend,
            policy: policy.clone(),
            started,
            deadline: options.timeout.map(|timeout| started + timeout),
            drain_grace: options.drain_grace,
            cancellation,
            reaped: false,
        })
    }

    /// [`spawn`](Self::spawn) and [`wait`](SandboxedChild::wait) in one call.
    pub async fn run(
        &self,
        command: &SandboxCommand,
        policy: &SandboxPolicy,
        options: SpawnOptions,
        cancellation: CancellationToken,
    ) -> Result<SandboxOutput, SandboxError> {
        self.spawn(command, policy, options, cancellation)?.wait().await
    }
}

/// A running sandboxed command.
///
/// Dropping the handle before [`wait`](Self::wait) completes kills the command's process group
/// and removes the sandbox's temporary files.
#[derive(Debug)]
pub struct SandboxedChild {
    child: Child,
    process_group: Option<u32>,
    stdout: Capture,
    stderr: Capture,
    cleanup: Cleanup,
    backend: &'static str,
    policy: SandboxPolicy,
    started: Instant,
    deadline: Option<Instant>,
    drain_grace: Duration,
    cancellation: CancellationToken,
    reaped: bool,
}

impl SandboxedChild {
    /// Process id of the sandbox launcher, which is also the id of the command's process group.
    #[must_use]
    pub fn id(&self) -> Option<u32> {
        self.process_group
    }

    /// Wait for the command to end, enforcing the timeout and cancellation token.
    pub async fn wait(mut self) -> Result<SandboxOutput, SandboxError> {
        let deadline = self.deadline;
        let timeout = async move {
            match deadline {
                Some(deadline) => tokio::time::sleep_until(deadline).await,
                None => std::future::pending().await,
            }
        };
        let cancellation = self.cancellation.clone();
        let ended = tokio::select! {
            biased;
            status = self.child.wait() => Ok(status),
            () = cancellation.cancelled() => Err(Termination::Cancelled),
            () = timeout => Err(Termination::TimedOut),
        };
        let (status, termination) = match ended {
            Ok(status) => {
                // The command is gone; anything it left running in the background must not
                // outlive the run (and would keep the output pipes open).
                self.reaped = true;
                kill_process_group(self.process_group).await;
                (status, Termination::Exited)
            }
            Err(termination) => {
                kill_process_group(self.process_group).await;
                // Covers platforms without process groups and a failed group kill.
                let _ = self.child.start_kill();
                let status = self.child.wait().await;
                self.reaped = true;
                (status, termination)
            }
        };
        let status =
            status.map_err(|error| SandboxError::io("wait for sandboxed command", error))?;
        let duration = self.started.elapsed();

        let drained = tokio::time::timeout(self.drain_grace, async {
            self.stdout.drained().await;
            self.stderr.drained().await;
        })
        .await;
        if drained.is_err() {
            tracing::debug!(
                backend = self.backend,
                "output pipes still open after the command ended; abandoning them"
            );
        }
        let stdout = self.stdout.finish();
        let stderr = self.stderr.finish();
        self.cleanup.run();

        let exit = ExitSummary::from_status(status);
        let denial = match termination {
            Termination::Exited => {
                detect_denial(&self.policy, exit.success(), &stderr.to_string_lossy())
            }
            Termination::Cancelled | Termination::TimedOut => None,
        };
        Ok(SandboxOutput {
            exit,
            termination,
            stdout,
            stderr,
            duration,
            denial,
            backend: self.backend,
        })
    }
}

impl Drop for SandboxedChild {
    fn drop(&mut self) {
        self.stdout.abort();
        self.stderr.abort();
        if !self.reaped {
            // `kill_on_drop` only signals the launcher; take the rest of the group with it.
            kill_process_group_blocking(self.process_group);
        }
    }
}

/// One output stream being read into a bounded buffer by a background task.
#[derive(Debug)]
struct Capture {
    buffer: Arc<Mutex<BoundedBuffer>>,
    reader: Option<JoinHandle<()>>,
}

impl Capture {
    fn start<R>(stream: Option<R>, limit: usize) -> Self
    where
        R: AsyncRead + Unpin + Send + 'static,
    {
        let buffer = Arc::new(Mutex::new(BoundedBuffer::new(limit)));
        let reader = stream.map(|mut stream| {
            let buffer = Arc::clone(&buffer);
            tokio::spawn(async move {
                let mut chunk = vec![0_u8; 8192];
                loop {
                    match stream.read(&mut chunk).await {
                        Ok(0) | Err(_) => break,
                        Ok(read) => buffer
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .push(&chunk[..read]),
                    }
                }
            })
        });
        Self { buffer, reader }
    }

    /// Resolve once the stream has reached end of file. Cancel-safe.
    async fn drained(&mut self) {
        if let Some(reader) = &mut self.reader {
            let _ = reader.await;
            self.reader = None;
        }
    }

    fn abort(&mut self) {
        if let Some(reader) = self.reader.take() {
            reader.abort();
        }
    }

    /// Stop reading and return whatever was captured.
    fn finish(&mut self) -> CapturedOutput {
        self.abort();
        self.buffer.lock().unwrap_or_else(PoisonError::into_inner).finish()
    }
}

/// Locations of the `kill` utility. This crate forbids `unsafe`, so it cannot call `killpg(2)`
/// itself; the standard utility does it instead.
#[cfg(unix)]
const KILL_PROGRAMS: &[&str] = &["/bin/kill", "/usr/bin/kill"];

#[cfg(unix)]
fn kill_arguments(process_group: u32) -> [String; 3] {
    // A negative pid addresses the whole process group; `--` stops it being read as an option.
    ["-KILL".to_owned(), "--".to_owned(), format!("-{process_group}")]
}

/// Send `SIGKILL` to every process in the group. A group that no longer exists is not an error.
async fn kill_process_group(process_group: Option<u32>) {
    #[cfg(unix)]
    if let Some(process_group) = process_group.filter(|group| *group > 1) {
        for program in KILL_PROGRAMS {
            let status = tokio::process::Command::new(program)
                .args(kill_arguments(process_group))
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .await;
            match status {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    tracing::warn!(%error, process_group, "failed to run kill");
                    return;
                }
                Ok(_) => return,
            }
        }
        tracing::warn!(process_group, "no kill utility found; process group may outlive the run");
    }
    #[cfg(not(unix))]
    let _ = process_group;
}

/// [`kill_process_group`] for `Drop`, where nothing can be awaited. The utility exits within
/// milliseconds, so blocking here is acceptable.
fn kill_process_group_blocking(process_group: Option<u32>) {
    #[cfg(unix)]
    if let Some(process_group) = process_group.filter(|group| *group > 1) {
        for program in KILL_PROGRAMS {
            let status = std::process::Command::new(program)
                .args(kill_arguments(process_group))
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
            if !matches!(&status, Err(error) if error.kind() == std::io::ErrorKind::NotFound) {
                return;
            }
        }
    }
    #[cfg(not(unix))]
    let _ = process_group;
}
