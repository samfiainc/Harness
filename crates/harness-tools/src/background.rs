//! Managed background processes with bounded output retention.

use std::{
    collections::{HashMap, VecDeque},
    ffi::OsStr,
    fmt,
    path::PathBuf,
    process::{ExitStatus, Stdio},
    str::FromStr,
    sync::{Arc, Mutex, MutexGuard},
    time::{Duration, Instant},
};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    process::{Child, Command},
    sync::Notify,
    task::JoinHandle,
    time,
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::shell::{
    DEFAULT_KILL_GRACE, EnvPolicy, GroupSignal, NON_INTERACTIVE_ENV, ProcessGroup,
    complete_utf8_prefix, skip_utf8_continuation, terminate,
};

const DEFAULT_OUTPUT_CAPACITY: usize = 64 * 1024;
const READ_BUFFER_SIZE: usize = 8 * 1024;
/// Processes that may run at once in one registry.
pub const DEFAULT_MAX_RUNNING_PROCESSES: usize = 16;
/// Finished processes kept for inspection before the oldest are forgotten.
const MAX_FINISHED_PROCESSES: usize = 64;
/// How long output readers may lag behind process exit before leftovers are killed.
const READER_GRACE: Duration = Duration::from_millis(250);

/// A stable identifier for a process owned by a [`BackgroundProcessRegistry`].
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(transparent)]
pub struct BackgroundProcessId(Uuid);

impl BackgroundProcessId {
    #[must_use]
    pub fn new() -> Self {
        Self(Uuid::new_v4())
    }
}

impl Default for BackgroundProcessId {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Display for BackgroundProcessId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "bg_{}", self.0.simple())
    }
}

impl FromStr for BackgroundProcessId {
    type Err = uuid::Error;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let value = value.strip_prefix("bg_").unwrap_or(value);
        Uuid::parse_str(value).map(Self)
    }
}

/// The lifecycle state captured by a process poll.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BackgroundProcessStatus {
    Running,
    Exited(ExitStatus),
    /// The process could not be monitored successfully. The snapshot's `error`
    /// field contains additional context.
    Failed,
}

impl BackgroundProcessStatus {
    #[must_use]
    pub fn is_running(self) -> bool {
        matches!(self, Self::Running)
    }
}

/// A point-in-time copy of process state and its retained output.
///
/// Output buffers retain the most recent bytes from each stream independently.
/// If a stream exceeded its capacity, its text begins at an arbitrary byte and
/// invalid UTF-8 is replaced with U+FFFD.
#[derive(Clone, Debug)]
pub struct BackgroundProcessSnapshot {
    pub id: BackgroundProcessId,
    pub status: BackgroundProcessStatus,
    pub stdout: String,
    pub stderr: String,
    pub stdout_truncated: bool,
    pub stderr_truncated: bool,
    pub cancelled: bool,
    pub error: Option<String>,
}

/// Failures from background process registry operations.
#[derive(Debug, Error)]
pub enum BackgroundProcessError {
    #[error("unknown or stale background process ID: {0}")]
    UnknownProcess(BackgroundProcessId),
    #[error("cannot remove running background process: {0}")]
    ProcessRunning(BackgroundProcessId),
    #[error("failed to spawn background process {program}: {source}")]
    Spawn {
        program: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("failed to capture {stream} for background process {program}")]
    Capture { program: PathBuf, stream: &'static str },
    #[error("background processes require a Tokio runtime")]
    NoRuntime,
    #[error("{limit} background processes are already running; kill one before starting another")]
    TooManyProcesses { limit: usize },
}

/// Lifecycle metadata for one process, without its output.
#[derive(Clone, Debug)]
pub struct BackgroundProcessInfo {
    pub id: BackgroundProcessId,
    /// Human-readable description, normally the command line.
    pub label: String,
    /// Operating-system process ID of the directly spawned child.
    pub pid: Option<u32>,
    pub status: BackgroundProcessStatus,
    pub started_at: DateTime<Utc>,
    /// Time from spawn until exit, or until now while running.
    pub runtime: Duration,
    pub cancelled: bool,
    /// Bytes of combined output not yet returned by
    /// [`read_new_output`](BackgroundProcessRegistry::read_new_output).
    pub unread_bytes: u64,
    pub error: Option<String>,
}

/// Output produced since the previous incremental read.
#[derive(Clone, Debug)]
pub struct BackgroundOutputChunk {
    pub id: BackgroundProcessId,
    pub status: BackgroundProcessStatus,
    /// Standard output and standard error interleaved in arrival order.
    pub text: String,
    /// Bytes that were overwritten in the ring buffer before they could be read.
    pub dropped_bytes: u64,
    /// Bytes still buffered because this read hit its size limit.
    pub remaining_bytes: u64,
    pub cancelled: bool,
    pub error: Option<String>,
}

/// Owns spawned processes and their bounded output buffers.
///
/// Clones share the same registry. Every process leads its own process group, starts with
/// a closed standard input and an environment scrubbed of credentials, and is terminated
/// together with its descendants when killed. Finished processes remain available for
/// polling until [`remove`](Self::remove) is called or enough newer ones have finished.
/// Dropping the last registry clone terminates every process that is still running.
#[derive(Clone)]
pub struct BackgroundProcessRegistry {
    inner: Arc<RegistryInner>,
}

struct RegistryInner {
    processes: Mutex<HashMap<BackgroundProcessId, Arc<ManagedProcess>>>,
    output_capacity: usize,
    max_running: usize,
    env: EnvPolicy,
}

struct ManagedProcess {
    label: String,
    pid: Option<u32>,
    started_at: DateTime<Utc>,
    started: Instant,
    state: Mutex<ProcessState>,
    cancellation: CancellationToken,
    completed: Notify,
}

struct ProcessState {
    status: BackgroundProcessStatus,
    stdout: OutputBuffer,
    stderr: OutputBuffer,
    /// Both streams in arrival order, consumed by incremental reads.
    combined: OutputBuffer,
    /// Absolute offset into the combined stream of the next unread byte.
    read_cursor: u64,
    finished: Option<Instant>,
    cancelled: bool,
    error: Option<String>,
}

impl BackgroundProcessRegistry {
    /// Create a registry retaining at most `output_capacity` bytes per stream.
    #[must_use]
    pub fn new(output_capacity: usize) -> Self {
        Self::with_limits(output_capacity, DEFAULT_MAX_RUNNING_PROCESSES, EnvPolicy::default())
    }

    /// Create a registry with an explicit running-process limit and environment policy.
    #[must_use]
    pub fn with_limits(output_capacity: usize, max_running: usize, env: EnvPolicy) -> Self {
        Self {
            inner: Arc::new(RegistryInner {
                processes: Mutex::new(HashMap::new()),
                output_capacity,
                max_running,
                env,
            }),
        }
    }

    /// Spawn an executable directly, without implicitly invoking a shell.
    ///
    /// Standard input is closed. Standard output and standard error are drained
    /// continuously so a child cannot block on a full pipe.
    pub fn spawn<I, S>(
        &self,
        program: impl AsRef<OsStr>,
        args: I,
        cwd: impl Into<PathBuf>,
    ) -> Result<BackgroundProcessId, BackgroundProcessError>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        self.spawn_with_cancellation(program, args, cwd, CancellationToken::new())
    }

    /// Spawn a process that is killed when `cancellation` is cancelled.
    pub fn spawn_with_cancellation<I, S>(
        &self,
        program: impl AsRef<OsStr>,
        args: I,
        cwd: impl Into<PathBuf>,
        cancellation: CancellationToken,
    ) -> Result<BackgroundProcessId, BackgroundProcessError>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let program = program.as_ref();
        let args = args.into_iter().map(|arg| arg.as_ref().to_os_string()).collect::<Vec<_>>();
        let label = std::iter::once(program)
            .chain(args.iter().map(std::ffi::OsString::as_os_str))
            .map(|part| part.to_string_lossy())
            .collect::<Vec<_>>()
            .join(" ");
        let mut command = Command::new(program);
        command.args(&args).current_dir(cwd.into()).env_clear();
        command.envs(self.inner.env.scrub(std::env::vars_os()));
        for (name, value) in NON_INTERACTIVE_ENV {
            command.env(name, value);
        }
        self.spawn_command(command, label, cancellation)
    }

    /// Spawn a fully configured command under this registry's supervision.
    ///
    /// The caller owns the program, arguments, working directory and environment. The
    /// registry closes standard input, captures both output streams, and puts the process
    /// in its own group. `label` describes the process in listings.
    pub fn spawn_command(
        &self,
        mut command: Command,
        label: impl Into<String>,
        cancellation: CancellationToken,
    ) -> Result<BackgroundProcessId, BackgroundProcessError> {
        tokio::runtime::Handle::try_current().map_err(|_| BackgroundProcessError::NoRuntime)?;
        let program_path = PathBuf::from(command.as_std().get_program());
        command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        ProcessGroup::configure(&mut command);

        // Hold the lock across the limit check and the insertion so concurrent spawns
        // cannot overshoot the limit.
        let mut processes = self.inner.lock_processes();
        let running = processes.values().filter(|process| process.is_running()).count();
        if running >= self.inner.max_running {
            return Err(BackgroundProcessError::TooManyProcesses { limit: self.inner.max_running });
        }
        let mut child = command.spawn().map_err(|source| BackgroundProcessError::Spawn {
            program: program_path.clone(),
            source,
        })?;
        drop(command);
        let stdout = child.stdout.take().ok_or(BackgroundProcessError::Capture {
            program: program_path.clone(),
            stream: "stdout",
        })?;
        let stderr = child
            .stderr
            .take()
            .ok_or(BackgroundProcessError::Capture { program: program_path, stream: "stderr" })?;

        let id = BackgroundProcessId::new();
        let capacity = self.inner.output_capacity;
        let process = Arc::new(ManagedProcess {
            label: label.into(),
            pid: child.id(),
            started_at: Utc::now(),
            started: Instant::now(),
            state: Mutex::new(ProcessState {
                status: BackgroundProcessStatus::Running,
                stdout: OutputBuffer::new(capacity),
                stderr: OutputBuffer::new(capacity),
                combined: OutputBuffer::new(capacity),
                read_cursor: 0,
                finished: None,
                cancelled: false,
                error: None,
            }),
            cancellation,
            completed: Notify::new(),
        });
        evict_finished(&mut processes);
        processes.insert(id, Arc::clone(&process));
        drop(processes);
        let group = ProcessGroup::of(&child);
        tokio::spawn(supervise(child, group, stdout, stderr, process));
        Ok(id)
    }

    /// Metadata for every process the registry still remembers, oldest first.
    #[must_use]
    pub fn list(&self) -> Vec<BackgroundProcessInfo> {
        let mut processes = self
            .inner
            .lock_processes()
            .iter()
            .map(|(id, process)| process.info(*id))
            .collect::<Vec<_>>();
        processes.sort_by(|left, right| {
            left.started_at.cmp(&right.started_at).then_with(|| left.id.cmp(&right.id))
        });
        processes
    }

    /// Metadata for one process.
    pub fn info(
        &self,
        id: BackgroundProcessId,
    ) -> Result<BackgroundProcessInfo, BackgroundProcessError> {
        Ok(self.get(id)?.info(id))
    }

    /// Return combined output produced since the previous call, at most `max_bytes` of it.
    ///
    /// Each byte is returned once. Output that was overwritten before being read is
    /// reported through `dropped_bytes`; output beyond `max_bytes` stays buffered and is
    /// reported through `remaining_bytes`. A multi-byte character is never split between
    /// two reads.
    pub fn read_new_output(
        &self,
        id: BackgroundProcessId,
        max_bytes: usize,
    ) -> Result<BackgroundOutputChunk, BackgroundProcessError> {
        let process = self.get(id)?;
        let mut state = process.lock_state();
        // Fewer than four bytes could never get past one incomplete character.
        let max_bytes = max_bytes.max(4);
        let (mut bytes, dropped_bytes) = state.combined.read_from(state.read_cursor, max_bytes);
        let start = state.read_cursor + dropped_bytes;
        let buffered_end = state.combined.total;
        let running = state.status.is_running();
        let more_buffered = start + bytes.len() as u64 != buffered_end;
        if running || more_buffered {
            // More bytes will follow; hold back a character that is still incomplete.
            let complete = complete_utf8_prefix(&bytes).len();
            bytes.truncate(complete);
        }
        state.read_cursor = start + bytes.len() as u64;
        let visible =
            if dropped_bytes > 0 { skip_utf8_continuation(&bytes) } else { bytes.as_slice() };
        Ok(BackgroundOutputChunk {
            id,
            status: state.status,
            text: String::from_utf8_lossy(visible).into_owned(),
            dropped_bytes,
            remaining_bytes: buffered_end - state.read_cursor,
            cancelled: state.cancelled,
            error: state.error.clone(),
        })
    }

    /// Read process state without waiting for it to change.
    pub fn poll(
        &self,
        id: BackgroundProcessId,
    ) -> Result<BackgroundProcessSnapshot, BackgroundProcessError> {
        let process = self.get(id)?;
        Ok(process.snapshot(id))
    }

    /// Request process termination without waiting for it to exit.
    pub fn cancel(&self, id: BackgroundProcessId) -> Result<(), BackgroundProcessError> {
        self.get(id)?.cancellation.cancel();
        Ok(())
    }

    /// Kill a process and wait for its final output and status to be collected.
    pub async fn kill(
        &self,
        id: BackgroundProcessId,
    ) -> Result<BackgroundProcessSnapshot, BackgroundProcessError> {
        let process = self.get(id)?;
        process.cancellation.cancel();
        wait_for_completion(&process).await;
        Ok(process.snapshot(id))
    }

    /// Wait for a process to finish and return its final snapshot.
    pub async fn wait(
        &self,
        id: BackgroundProcessId,
    ) -> Result<BackgroundProcessSnapshot, BackgroundProcessError> {
        let process = self.get(id)?;
        wait_for_completion(&process).await;
        Ok(process.snapshot(id))
    }

    /// Forget a finished process. Subsequent operations on its ID return
    /// [`BackgroundProcessError::UnknownProcess`].
    pub fn remove(
        &self,
        id: BackgroundProcessId,
    ) -> Result<BackgroundProcessSnapshot, BackgroundProcessError> {
        let process = self.get(id)?;
        let snapshot = process.snapshot(id);
        if snapshot.status.is_running() {
            return Err(BackgroundProcessError::ProcessRunning(id));
        }
        self.inner.lock_processes().remove(&id);
        Ok(snapshot)
    }

    fn get(&self, id: BackgroundProcessId) -> Result<Arc<ManagedProcess>, BackgroundProcessError> {
        self.inner
            .lock_processes()
            .get(&id)
            .cloned()
            .ok_or(BackgroundProcessError::UnknownProcess(id))
    }
}

impl Default for BackgroundProcessRegistry {
    fn default() -> Self {
        Self::new(DEFAULT_OUTPUT_CAPACITY)
    }
}

impl RegistryInner {
    fn lock_processes(&self) -> MutexGuard<'_, HashMap<BackgroundProcessId, Arc<ManagedProcess>>> {
        self.processes.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

impl Drop for RegistryInner {
    fn drop(&mut self) {
        for process in self.lock_processes().values() {
            process.cancellation.cancel();
        }
    }
}

/// Forget the oldest finished processes once too many have accumulated.
fn evict_finished(processes: &mut HashMap<BackgroundProcessId, Arc<ManagedProcess>>) {
    let mut finished = processes
        .iter()
        .filter(|(_, process)| !process.is_running())
        .map(|(id, process)| (process.started, *id))
        .collect::<Vec<_>>();
    if finished.len() < MAX_FINISHED_PROCESSES {
        return;
    }
    finished.sort();
    let excess = finished.len() + 1 - MAX_FINISHED_PROCESSES;
    for (_, id) in finished.into_iter().take(excess) {
        processes.remove(&id);
    }
}

impl ManagedProcess {
    fn lock_state(&self) -> MutexGuard<'_, ProcessState> {
        self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn is_running(&self) -> bool {
        self.lock_state().status.is_running()
    }

    fn info(&self, id: BackgroundProcessId) -> BackgroundProcessInfo {
        let state = self.lock_state();
        BackgroundProcessInfo {
            id,
            label: self.label.clone(),
            pid: self.pid,
            status: state.status,
            started_at: self.started_at,
            runtime: state.finished.map_or_else(
                || self.started.elapsed(),
                |finished| finished.saturating_duration_since(self.started),
            ),
            cancelled: state.cancelled,
            unread_bytes: state.combined.total - state.read_cursor.min(state.combined.total),
            error: state.error.clone(),
        }
    }

    fn snapshot(&self, id: BackgroundProcessId) -> BackgroundProcessSnapshot {
        let state = self.lock_state();
        BackgroundProcessSnapshot {
            id,
            status: state.status,
            stdout: state.stdout.text(),
            stderr: state.stderr.text(),
            stdout_truncated: state.stdout.truncated,
            stderr_truncated: state.stderr.truncated,
            cancelled: state.cancelled,
            error: state.error.clone(),
        }
    }
}

async fn wait_for_completion(process: &ManagedProcess) {
    loop {
        let completed = process.completed.notified();
        if !process.lock_state().status.is_running() {
            return;
        }
        completed.await;
    }
}

async fn supervise<R, W>(
    mut child: Child,
    mut group: ProcessGroup,
    stdout: R,
    stderr: W,
    process: Arc<ManagedProcess>,
) where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncRead + Unpin + Send + 'static,
{
    let mut stdout_task =
        tokio::spawn(read_output(stdout, Arc::clone(&process), OutputStream::Stdout));
    let mut stderr_task =
        tokio::spawn(read_output(stderr, Arc::clone(&process), OutputStream::Stderr));

    let wait_result = tokio::select! {
        biased;
        () = process.cancellation.cancelled() => {
            process.lock_state().cancelled = true;
            terminate(&mut child, &group, DEFAULT_KILL_GRACE).await
        }
        result = child.wait() => result,
    };

    // The leader is gone. A descendant that inherited the pipes would keep the readers
    // (and so this process's "running" state) alive forever, so it is killed instead.
    let mut stdout_error = None;
    let mut stderr_error = None;
    let mut readers =
        [(&mut stdout_task, &mut stdout_error), (&mut stderr_task, &mut stderr_error)];
    if !drain_readers(&mut readers).await {
        group.signal(GroupSignal::Kill).await;
        if !drain_readers(&mut readers).await {
            for (task, _) in &readers {
                task.abort();
            }
        }
    }
    let [(_, stdout_error), (_, stderr_error)] = readers;
    let (stdout_error, stderr_error) =
        (stdout_error.take().flatten(), stderr_error.take().flatten());
    group.disarm();

    let mut state = process.lock_state();
    state.finished = Some(Instant::now());
    match wait_result {
        Ok(status) => state.status = BackgroundProcessStatus::Exited(status),
        Err(error) => {
            state.status = BackgroundProcessStatus::Failed;
            state.error = Some(format!("failed to wait for process: {error}"));
        }
    }
    for error in [stdout_error, stderr_error].into_iter().flatten() {
        append_error(&mut state.error, error);
    }
    drop(state);
    process.completed.notify_waiters();
}

async fn read_output<R>(
    mut reader: R,
    process: Arc<ManagedProcess>,
    stream: OutputStream,
) -> Result<(), String>
where
    R: AsyncRead + Unpin,
{
    let mut buffer = [0_u8; READ_BUFFER_SIZE];
    loop {
        match reader.read(&mut buffer).await {
            Ok(0) => return Ok(()),
            Ok(read) => {
                let mut state = process.lock_state();
                state.combined.push(&buffer[..read]);
                let output = match stream {
                    OutputStream::Stdout => &mut state.stdout,
                    OutputStream::Stderr => &mut state.stderr,
                };
                output.push(&buffer[..read]);
            }
            Err(error) => {
                return Err(format!("failed to read {stream}: {error}"));
            }
        }
    }
}

type ReaderTask = JoinHandle<Result<(), String>>;
/// A reader and the slot its outcome lands in: `None` until the reader has been joined.
type ReaderSlot<'a> = (&'a mut ReaderTask, &'a mut Option<Option<String>>);

/// Join every reader that has not been joined yet, giving up after [`READER_GRACE`].
///
/// Returns whether all readers finished. A join handle must not be awaited again once it
/// has produced its result, which is why each outcome is recorded in its slot.
async fn drain_readers(readers: &mut [ReaderSlot<'_>; 2]) -> bool {
    time::timeout(READER_GRACE, async {
        for (task, outcome) in readers.iter_mut() {
            if outcome.is_none() {
                **outcome = Some(match (&mut **task).await {
                    Ok(Ok(())) => None,
                    Ok(Err(error)) => Some(error),
                    Err(error) => Some(format!("output reader failed: {error}")),
                });
            }
        }
    })
    .await
    .is_ok()
}

fn append_error(target: &mut Option<String>, error: String) {
    match target {
        Some(existing) => {
            existing.push_str("; ");
            existing.push_str(&error);
        }
        None => *target = Some(error),
    }
}

#[derive(Clone, Copy)]
enum OutputStream {
    Stdout,
    Stderr,
}

impl fmt::Display for OutputStream {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Stdout => formatter.write_str("stdout"),
            Self::Stderr => formatter.write_str("stderr"),
        }
    }
}

struct OutputBuffer {
    bytes: VecDeque<u8>,
    capacity: usize,
    truncated: bool,
    /// Bytes ever pushed, so retained bytes can be addressed by absolute offset.
    total: u64,
}

impl OutputBuffer {
    fn new(capacity: usize) -> Self {
        Self {
            bytes: VecDeque::with_capacity(capacity.min(READ_BUFFER_SIZE)),
            capacity,
            truncated: false,
            total: 0,
        }
    }

    /// Copy up to `max_bytes` starting at absolute offset `cursor`.
    ///
    /// Also returns how many bytes between `cursor` and the oldest retained byte were lost.
    fn read_from(&self, cursor: u64, max_bytes: usize) -> (Vec<u8>, u64) {
        let oldest = self.total - self.bytes.len() as u64;
        let dropped = oldest.saturating_sub(cursor);
        let skip = usize::try_from(cursor.max(oldest) - oldest).unwrap_or(usize::MAX);
        (self.bytes.iter().skip(skip).take(max_bytes).copied().collect(), dropped)
    }

    fn push(&mut self, mut incoming: &[u8]) {
        if incoming.is_empty() {
            return;
        }
        self.total = self.total.saturating_add(incoming.len() as u64);
        if incoming.len() >= self.capacity {
            self.truncated |= incoming.len() > self.capacity || !self.bytes.is_empty();
            if self.capacity > 0 {
                incoming = &incoming[incoming.len() - self.capacity..];
                self.bytes.clear();
                self.bytes.extend(incoming);
            }
            return;
        }

        let overflow = (self.bytes.len() + incoming.len()).saturating_sub(self.capacity);
        self.bytes.drain(..overflow);
        self.bytes.extend(incoming);
        self.truncated |= overflow > 0;
    }

    fn text(&self) -> String {
        String::from_utf8_lossy(&self.bytes.iter().copied().collect::<Vec<_>>()).into_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    const TEST_TIMEOUT: Duration = Duration::from_secs(5);

    #[test]
    fn output_buffer_retains_the_newest_bytes() {
        let mut output = OutputBuffer::new(8);
        output.push(b"0123");
        output.push(b"456789ab");
        assert_eq!(output.text(), "456789ab");
        assert!(output.truncated);

        output.push(b"cdefghijklmnop");
        assert_eq!(output.text(), "ijklmnop");

        let mut exact = OutputBuffer::new(4);
        exact.push(b"0123");
        assert_eq!(exact.text(), "0123");
        assert!(!exact.truncated);

        let mut disabled = OutputBuffer::new(0);
        disabled.push(b"discarded");
        assert_eq!(disabled.text(), "");
        assert!(disabled.truncated);
    }

    #[test]
    fn ids_have_prefixed_display_and_round_trip() {
        let id = BackgroundProcessId::new();
        assert!(id.to_string().starts_with("bg_"));
        assert_eq!(id.to_string().parse::<BackgroundProcessId>().unwrap(), id);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn captures_both_streams_and_exit_status() {
        let registry = BackgroundProcessRegistry::new(8);
        let id = spawn_shell(&registry, "printf 0123456789abcdef; printf abcdefghij >&2; exit 7");
        let snapshot =
            tokio::time::timeout(TEST_TIMEOUT, registry.wait(id)).await.unwrap().unwrap();

        assert!(matches!(
            snapshot.status,
            BackgroundProcessStatus::Exited(status) if status.code() == Some(7)
        ));
        assert_eq!(snapshot.stdout, "89abcdef");
        assert_eq!(snapshot.stderr, "cdefghij");
        assert!(snapshot.stdout_truncated);
        assert!(snapshot.stderr_truncated);
        assert!(!snapshot.cancelled);
        assert_eq!(snapshot.error, None);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn drains_output_larger_than_the_pipe_and_retention_limit() {
        let registry = BackgroundProcessRegistry::new(64);
        let id = spawn_shell(&registry, "yes 123456789 | head -n 20000");
        let snapshot =
            tokio::time::timeout(TEST_TIMEOUT, registry.wait(id)).await.unwrap().unwrap();

        assert!(
            matches!(snapshot.status, BackgroundProcessStatus::Exited(status) if status.success())
        );
        assert_eq!(snapshot.stdout.len(), 64);
        assert!(snapshot.stdout_truncated);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn polls_and_kills_a_running_process() {
        let registry = BackgroundProcessRegistry::default();
        let id = spawn_shell(&registry, "printf started; sleep 30; printf finished");
        assert!(registry.poll(id).unwrap().status.is_running());

        let snapshot =
            tokio::time::timeout(TEST_TIMEOUT, registry.kill(id)).await.unwrap().unwrap();
        assert!(!snapshot.status.is_running());
        assert!(snapshot.cancelled);
        assert!(!snapshot.stdout.contains("finished"));

        // Killing is idempotent and returns the collected final state.
        let killed = registry.kill(id).await.unwrap();
        assert_eq!(killed.status, snapshot.status);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn external_cancellation_kills_the_process() {
        let registry = BackgroundProcessRegistry::default();
        let cancellation = CancellationToken::new();
        let id = registry
            .spawn_with_cancellation("sh", ["-c", "sleep 30"], ".", cancellation.clone())
            .unwrap();
        cancellation.cancel();

        let snapshot =
            tokio::time::timeout(TEST_TIMEOUT, registry.wait(id)).await.unwrap().unwrap();
        assert!(!snapshot.status.is_running());
        assert!(snapshot.cancelled);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn rejects_running_removal_and_reports_stale_ids() {
        let registry = BackgroundProcessRegistry::default();
        let unknown = BackgroundProcessId::new();
        assert!(matches!(
            registry.poll(unknown),
            Err(BackgroundProcessError::UnknownProcess(id)) if id == unknown
        ));

        let running = spawn_shell(&registry, "sleep 30");
        assert!(matches!(
            registry.remove(running),
            Err(BackgroundProcessError::ProcessRunning(id)) if id == running
        ));
        registry.kill(running).await.unwrap();

        let finished = spawn_shell(&registry, ":");
        registry.wait(finished).await.unwrap();
        registry.remove(finished).unwrap();
        assert!(matches!(
            registry.poll(finished),
            Err(BackgroundProcessError::UnknownProcess(id)) if id == finished
        ));
    }

    #[tokio::test]
    async fn reports_spawn_errors() {
        let registry = BackgroundProcessRegistry::default();
        let result =
            registry.spawn("harness-program-that-does-not-exist", std::iter::empty::<&str>(), ".");
        assert!(matches!(result, Err(BackgroundProcessError::Spawn { .. })));
    }

    #[test]
    fn output_buffer_reads_by_absolute_offset() {
        let mut output = OutputBuffer::new(8);
        output.push(b"0123456789ab");
        assert_eq!(output.read_from(0, 64), (b"456789ab".to_vec(), 4));
        assert_eq!(output.read_from(6, 64), (b"6789ab".to_vec(), 0));
        assert_eq!(output.read_from(6, 2), (b"67".to_vec(), 0));
        assert_eq!(output.read_from(12, 64), (Vec::new(), 0));
        assert_eq!(output.read_from(99, 64), (Vec::new(), 0));
    }

    #[cfg(unix)]
    async fn wait_for_unread(registry: &BackgroundProcessRegistry, id: BackgroundProcessId) {
        tokio::time::timeout(TEST_TIMEOUT, async {
            while registry.info(id).unwrap().unread_bytes == 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
    }

    #[cfg(unix)]
    fn process_alive(pid: &str) -> bool {
        std::process::Command::new("kill")
            .args(["-0", pid])
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    }

    #[cfg(unix)]
    async fn wait_until_dead(pid: &str) -> bool {
        for _ in 0..150 {
            if !process_alive(pid) {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        false
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn incremental_reads_return_each_byte_once_in_arrival_order() {
        let temp = tempfile::tempdir().unwrap();
        let registry = BackgroundProcessRegistry::default();
        let id = registry
            .spawn(
                "sh",
                ["-c", "echo first; echo warn >&2; while [ ! -e go ]; do sleep 0.02; done; echo second"],
                temp.path(),
            )
            .unwrap();
        tokio::time::timeout(TEST_TIMEOUT, async {
            while registry.info(id).unwrap().unread_bytes < 11 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        let first = registry.read_new_output(id, 1024).unwrap();
        assert_eq!(first.text, "first\nwarn\n");
        assert!(first.status.is_running());
        assert_eq!((first.dropped_bytes, first.remaining_bytes), (0, 0));
        assert_eq!(registry.read_new_output(id, 1024).unwrap().text, "");

        std::fs::write(temp.path().join("go"), "").unwrap();
        tokio::time::timeout(TEST_TIMEOUT, registry.wait(id)).await.unwrap().unwrap();
        let second = registry.read_new_output(id, 1024).unwrap();
        assert_eq!(second.text, "second\n");
        assert!(!second.status.is_running());
        assert_eq!(registry.read_new_output(id, 1024).unwrap().text, "");
        // The full-snapshot API is unaffected by incremental reads.
        assert_eq!(registry.poll(id).unwrap().stdout, "first\nsecond\n");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn incremental_reads_report_overwritten_and_remaining_bytes() {
        let registry = BackgroundProcessRegistry::new(8);
        let id = spawn_shell(&registry, "printf 0123456789abcdef");
        tokio::time::timeout(TEST_TIMEOUT, registry.wait(id)).await.unwrap().unwrap();

        let chunk = registry.read_new_output(id, 5).unwrap();
        assert_eq!(chunk.text, "89abc");
        assert_eq!(chunk.dropped_bytes, 8);
        assert_eq!(chunk.remaining_bytes, 3);
        let rest = registry.read_new_output(id, 5).unwrap();
        assert_eq!((rest.text.as_str(), rest.dropped_bytes, rest.remaining_bytes), ("def", 0, 0));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn incremental_reads_never_split_a_character() {
        let registry = BackgroundProcessRegistry::default();
        let id = spawn_shell(&registry, "printf 'abc\\303\\251d'");
        tokio::time::timeout(TEST_TIMEOUT, registry.wait(id)).await.unwrap().unwrap();
        // Four bytes would end between the two bytes of "é".
        let first = registry.read_new_output(id, 4).unwrap();
        assert_eq!(first.text, "abc");
        assert_eq!(first.remaining_bytes, 3);
        assert_eq!(registry.read_new_output(id, 1024).unwrap().text, "éd");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn lists_processes_with_metadata_oldest_first() {
        let registry = BackgroundProcessRegistry::default();
        let finished = spawn_shell(&registry, "echo done");
        tokio::time::timeout(TEST_TIMEOUT, registry.wait(finished)).await.unwrap().unwrap();
        let running = spawn_shell(&registry, "sleep 30");

        let listed = registry.list();
        assert_eq!(listed.iter().map(|info| info.id).collect::<Vec<_>>(), [finished, running]);
        assert_eq!(listed[0].label, "sh -c echo done");
        assert!(!listed[0].status.is_running());
        assert_eq!(listed[0].unread_bytes, 5);
        assert!(listed[1].status.is_running());
        assert!(listed[1].pid.is_some());
        assert!(listed[0].runtime < TEST_TIMEOUT);

        registry.kill(running).await.unwrap();
        assert!(registry.info(running).unwrap().cancelled);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn enforces_the_running_process_limit() {
        let registry = BackgroundProcessRegistry::with_limits(64, 2, EnvPolicy::default());
        let first = spawn_shell(&registry, "sleep 30");
        let _second = spawn_shell(&registry, "sleep 30");
        assert!(matches!(
            registry.spawn("sh", ["-c", "sleep 30"], "."),
            Err(BackgroundProcessError::TooManyProcesses { limit: 2 })
        ));
        registry.kill(first).await.unwrap();
        spawn_shell(&registry, "sleep 30");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn forgets_the_oldest_finished_processes() {
        let registry = BackgroundProcessRegistry::default();
        let mut ids = Vec::new();
        for _ in 0..MAX_FINISHED_PROCESSES + 3 {
            let id = spawn_shell(&registry, ":");
            tokio::time::timeout(TEST_TIMEOUT, registry.wait(id)).await.unwrap().unwrap();
            ids.push(id);
        }
        assert_eq!(registry.list().len(), MAX_FINISHED_PROCESSES);
        assert!(registry.poll(ids[0]).is_err());
        assert!(registry.poll(*ids.last().unwrap()).is_ok());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn kill_terminates_descendants_too() {
        let registry = BackgroundProcessRegistry::default();
        let id = spawn_shell(&registry, "sleep 300 & echo $!; wait");
        wait_for_unread(&registry, id).await;
        let pid = registry.read_new_output(id, 64).unwrap().text.trim().to_owned();
        assert!(process_alive(&pid));

        tokio::time::timeout(TEST_TIMEOUT, registry.kill(id)).await.unwrap().unwrap();
        assert!(wait_until_dead(&pid).await, "descendant {pid} survived the kill");
    }

    /// On Linux `sh` is dash, which forks `sleep` where bash would exec it, so the shell's
    /// death used to leave a grandchild holding the output pipes and the kill never
    /// returned. An explicit background job reproduces that process tree with any shell.
    #[cfg(unix)]
    #[tokio::test]
    async fn kill_and_cancellation_return_promptly_despite_a_forked_grandchild() {
        for external_cancellation in [false, true] {
            let registry = BackgroundProcessRegistry::default();
            let cancellation = CancellationToken::new();
            let id = registry
                .spawn_with_cancellation(
                    "sh",
                    ["-c", "sleep 30 & echo $!; wait"],
                    ".",
                    cancellation.clone(),
                )
                .unwrap();
            wait_for_unread(&registry, id).await;
            let sleep_pid = registry.read_new_output(id, 64).unwrap().text.trim().to_owned();
            assert!(process_alive(&sleep_pid));

            let started = Instant::now();
            let stopped = async {
                if external_cancellation {
                    cancellation.cancel();
                    registry.wait(id).await
                } else {
                    registry.kill(id).await
                }
            };
            let snapshot = tokio::time::timeout(TEST_TIMEOUT, stopped)
                .await
                .expect("stopping the process blocked on the grandchild's pipes")
                .unwrap();
            let elapsed = started.elapsed();
            assert!(elapsed < Duration::from_secs(3), "stopping took {elapsed:?}");
            assert!(!snapshot.status.is_running());
            assert!(snapshot.cancelled);
            assert!(wait_until_dead(&sleep_pid).await, "sleep {sleep_pid} survived");
        }
    }

    /// The leader ignores `SIGTERM`, so only the escalation to `SIGKILL` can end the group.
    #[cfg(unix)]
    #[tokio::test]
    async fn kill_escalates_when_the_group_ignores_the_first_signal() {
        let registry = BackgroundProcessRegistry::default();
        let id = spawn_shell(&registry, "trap '' TERM; sleep 30 & echo $!; wait");
        wait_for_unread(&registry, id).await;
        let sleep_pid = registry.read_new_output(id, 64).unwrap().text.trim().to_owned();

        let limit = DEFAULT_KILL_GRACE + TEST_TIMEOUT;
        let snapshot = tokio::time::timeout(limit, registry.kill(id)).await.unwrap().unwrap();
        assert!(!snapshot.status.is_running());
        assert!(wait_until_dead(&sleep_pid).await, "sleep {sleep_pid} survived");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_descendant_holding_the_pipes_cannot_keep_the_process_running() {
        let registry = BackgroundProcessRegistry::default();
        let id = spawn_shell(&registry, "sleep 300 & echo $!");
        let snapshot =
            tokio::time::timeout(TEST_TIMEOUT, registry.wait(id)).await.unwrap().unwrap();
        assert!(matches!(
            snapshot.status,
            BackgroundProcessStatus::Exited(status) if status.success()
        ));
        assert!(wait_until_dead(snapshot.stdout.trim()).await);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn dropping_the_registry_terminates_running_processes() {
        let registry = BackgroundProcessRegistry::default();
        let id = spawn_shell(&registry, "sleep 300 & echo $!; wait");
        wait_for_unread(&registry, id).await;
        let pid = registry.read_new_output(id, 64).unwrap().text.trim().to_owned();
        let leader = registry.info(id).unwrap().pid.unwrap().to_string();

        drop(registry);
        assert!(wait_until_dead(&leader).await, "leader {leader} survived the registry");
        assert!(wait_until_dead(&pid).await, "descendant {pid} survived the registry");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn spawned_processes_get_a_non_interactive_environment() {
        let registry = BackgroundProcessRegistry::default();
        let id = spawn_shell(&registry, "cat; echo \"$CI|$TERM|$PAGER|$GIT_TERMINAL_PROMPT\"");
        let snapshot =
            tokio::time::timeout(TEST_TIMEOUT, registry.wait(id)).await.unwrap().unwrap();
        assert_eq!(snapshot.stdout, "1|dumb|cat|0\n");
    }

    #[cfg(unix)]
    fn spawn_shell(registry: &BackgroundProcessRegistry, script: &str) -> BackgroundProcessId {
        registry.spawn("sh", ["-c", script], ".").unwrap()
    }
}
