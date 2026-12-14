//! Managed background processes with bounded output retention.

use std::{
    collections::{HashMap, VecDeque},
    ffi::OsStr,
    fmt,
    path::PathBuf,
    process::{ExitStatus, Stdio},
    str::FromStr,
    sync::{Arc, Mutex, MutexGuard},
};

use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    process::{Child, Command},
    sync::Notify,
    task::JoinHandle,
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

const DEFAULT_OUTPUT_CAPACITY: usize = 64 * 1024;
const READ_BUFFER_SIZE: usize = 8 * 1024;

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
}

/// Owns directly spawned processes and their bounded output buffers.
///
/// Clones share the same registry. Finished processes remain available for
/// polling until [`remove`](Self::remove) is called. Dropping the last registry
/// clone cancels every process that is still running.
#[derive(Clone)]
pub struct BackgroundProcessRegistry {
    inner: Arc<RegistryInner>,
}

struct RegistryInner {
    processes: Mutex<HashMap<BackgroundProcessId, Arc<ManagedProcess>>>,
    output_capacity: usize,
}

struct ManagedProcess {
    state: Mutex<ProcessState>,
    cancellation: CancellationToken,
    completed: Notify,
}

struct ProcessState {
    status: BackgroundProcessStatus,
    stdout: OutputBuffer,
    stderr: OutputBuffer,
    cancelled: bool,
    error: Option<String>,
}

impl BackgroundProcessRegistry {
    /// Create a registry retaining at most `output_capacity` bytes per stream.
    #[must_use]
    pub fn new(output_capacity: usize) -> Self {
        Self {
            inner: Arc::new(RegistryInner {
                processes: Mutex::new(HashMap::new()),
                output_capacity,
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
        tokio::runtime::Handle::try_current().map_err(|_| BackgroundProcessError::NoRuntime)?;
        let program = program.as_ref();
        let program_path = PathBuf::from(program);
        let mut child = Command::new(program)
            .args(args)
            .current_dir(cwd.into())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|source| BackgroundProcessError::Spawn {
                program: program_path.clone(),
                source,
            })?;
        let stdout = child.stdout.take().ok_or(BackgroundProcessError::Capture {
            program: program_path.clone(),
            stream: "stdout",
        })?;
        let stderr = child
            .stderr
            .take()
            .ok_or(BackgroundProcessError::Capture { program: program_path, stream: "stderr" })?;

        let id = BackgroundProcessId::new();
        let process = Arc::new(ManagedProcess {
            state: Mutex::new(ProcessState {
                status: BackgroundProcessStatus::Running,
                stdout: OutputBuffer::new(self.inner.output_capacity),
                stderr: OutputBuffer::new(self.inner.output_capacity),
                cancelled: false,
                error: None,
            }),
            cancellation,
            completed: Notify::new(),
        });
        self.inner.lock_processes().insert(id, Arc::clone(&process));
        tokio::spawn(supervise(child, stdout, stderr, process));
        Ok(id)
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

impl ManagedProcess {
    fn lock_state(&self) -> MutexGuard<'_, ProcessState> {
        self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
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

async fn supervise<R, W>(mut child: Child, stdout: R, stderr: W, process: Arc<ManagedProcess>)
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncRead + Unpin + Send + 'static,
{
    let stdout_task = tokio::spawn(read_output(stdout, Arc::clone(&process), OutputStream::Stdout));
    let stderr_task = tokio::spawn(read_output(stderr, Arc::clone(&process), OutputStream::Stderr));

    let (wait_result, kill_error) = tokio::select! {
        biased;
        () = process.cancellation.cancelled() => {
            process.lock_state().cancelled = true;
            let kill_result = child.kill().await;
            let wait_result = child.wait().await;
            (wait_result, kill_result.err())
        }
        result = child.wait() => (result, None),
    };

    let stdout_error = collect_reader(stdout_task).await;
    let stderr_error = collect_reader(stderr_task).await;
    let mut state = process.lock_state();
    match wait_result {
        Ok(status) => state.status = BackgroundProcessStatus::Exited(status),
        Err(error) => {
            state.status = BackgroundProcessStatus::Failed;
            state.error = Some(format!("failed to wait for process: {error}"));
        }
    }
    if let Some(error) = kill_error {
        append_error(&mut state.error, format!("failed to kill process: {error}"));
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

async fn collect_reader(task: JoinHandle<Result<(), String>>) -> Option<String> {
    match task.await {
        Ok(Ok(())) => None,
        Ok(Err(error)) => Some(error),
        Err(error) => Some(format!("output reader failed: {error}")),
    }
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
}

impl OutputBuffer {
    fn new(capacity: usize) -> Self {
        Self {
            bytes: VecDeque::with_capacity(capacity.min(READ_BUFFER_SIZE)),
            capacity,
            truncated: false,
        }
    }

    fn push(&mut self, mut incoming: &[u8]) {
        if incoming.is_empty() {
            return;
        }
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
    use std::time::Duration;

    use super::*;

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

    #[cfg(unix)]
    fn spawn_shell(registry: &BackgroundProcessRegistry, script: &str) -> BackgroundProcessId {
        registry.spawn("sh", ["-c", script], ".").unwrap()
    }
}
