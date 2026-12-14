//! Runs hooks as subprocesses.

use std::{
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, Mutex, PoisonError},
    time::{Duration, Instant},
};

use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWriteExt},
    process::Command,
    sync::Semaphore,
    task::{JoinHandle, JoinSet},
};
use tokio_util::sync::CancellationToken;

use super::{
    HookConfig, HookEvent, HookEventName, HookInput, HookOutcome, HookRun, HookStatus,
    MAX_HOOK_PAYLOAD_BYTES,
};
use crate::{ExtEnv, Scope};

/// Environment variable holding the project directory, set for every hook.
pub const PROJECT_DIR_VAR: &str = "HARNESS_PROJECT_DIR";
/// Same value under the name Claude Code uses, so its hooks run unchanged.
pub const COMPAT_PROJECT_DIR_VAR: &str = "CLAUDE_PROJECT_DIR";
/// Environment variable holding the name of the event being handled.
pub const HOOK_EVENT_VAR: &str = "HARNESS_HOOK_EVENT";

/// How long a killed hook is given to be reaped, and how long output pipes
/// may stay open after a hook exits before its process group is killed.
const SETTLE_GRACE: Duration = Duration::from_millis(500);

/// Resource limits applied to hook execution.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct HookLimits {
    /// Most bytes captured from each of a hook's output streams. Output past
    /// the limit is read and discarded so the hook never blocks on a full pipe.
    pub max_output_bytes: usize,
    /// Most hooks running at the same time.
    pub max_parallel: usize,
    /// Most hooks run for one event; later matches are skipped with a warning.
    pub max_hooks_per_event: usize,
    /// Largest JSON payload written to a hook's standard input.
    pub max_payload_bytes: usize,
}

impl Default for HookLimits {
    fn default() -> Self {
        Self {
            max_output_bytes: 64 * 1024,
            max_parallel: 8,
            max_hooks_per_event: 32,
            max_payload_bytes: MAX_HOOK_PAYLOAD_BYTES,
        }
    }
}

/// A hook selected to run for an event.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PlannedHook {
    pub command: String,
    pub timeout: Duration,
    pub scope: Scope,
}

/// Executes the hooks configured for an event and merges their results.
///
/// Cloning is cheap; clones share configuration.
#[derive(Clone, Debug)]
pub struct HookRunner {
    inner: Arc<Inner>,
}

#[derive(Debug)]
struct Inner {
    config: HookConfig,
    project_dir: PathBuf,
    env: ExtEnv,
    trusted_fingerprint: Option<String>,
    limits: HookLimits,
}

impl HookRunner {
    /// Create a runner. Hooks run with `project_dir` as their working
    /// directory and with exactly the variables in `env` plus the hook
    /// variables; the process environment is not inherited.
    ///
    /// Project hooks are disabled until [`trust_project`](Self::trust_project)
    /// is called with the fingerprint the user approved.
    #[must_use]
    pub fn new(config: HookConfig, project_dir: impl Into<PathBuf>, env: ExtEnv) -> Self {
        Self {
            inner: Arc::new(Inner {
                config,
                project_dir: project_dir.into(),
                env,
                trusted_fingerprint: None,
                limits: HookLimits::default(),
            }),
        }
    }

    /// Record the project hook fingerprint the user has approved. Project
    /// hooks run only while the loaded configuration has exactly this
    /// fingerprint, so approving one version never approves a later edit.
    #[must_use]
    pub fn trust_project(self, fingerprint: impl Into<String>) -> Self {
        self.rebuild(|inner| inner.trusted_fingerprint = Some(fingerprint.into()))
    }

    #[must_use]
    pub fn with_limits(self, limits: HookLimits) -> Self {
        self.rebuild(|inner| inner.limits = limits)
    }

    fn rebuild(self, change: impl FnOnce(&mut Inner)) -> Self {
        let mut inner = Arc::try_unwrap(self.inner).unwrap_or_else(|shared| Inner {
            config: shared.config.clone(),
            project_dir: shared.project_dir.clone(),
            env: shared.env.clone(),
            trusted_fingerprint: shared.trusted_fingerprint.clone(),
            limits: shared.limits,
        });
        change(&mut inner);
        Self { inner: Arc::new(inner) }
    }

    #[must_use]
    pub fn config(&self) -> &HookConfig {
        &self.inner.config
    }

    #[must_use]
    pub fn project_dir(&self) -> &Path {
        &self.inner.project_dir
    }

    /// Whether project hooks exist that the user has not trusted. While this
    /// is true those hooks are skipped; show the user
    /// [`HookConfig::project_fingerprint`] and the file, and call
    /// [`trust_project`](Self::trust_project) once they agree.
    #[must_use]
    pub fn requires_trust(&self) -> bool {
        self.inner.config.requires_trust(self.inner.trusted_fingerprint.as_deref())
    }

    /// The hooks that would run for `event`, in execution order: user hooks
    /// before project hooks, each in file order. A command matched by several
    /// groups runs once.
    #[must_use]
    pub fn plan(&self, event: &HookEvent) -> Vec<PlannedHook> {
        let inner = &self.inner;
        let mut planned: Vec<PlannedHook> = Vec::new();
        for file in inner.config.files() {
            if file.scope == Scope::Project
                && inner.trusted_fingerprint.as_deref() != Some(file.fingerprint.as_str())
            {
                continue;
            }
            let groups = file.groups.iter().filter(|group| {
                group.event == event.name() && group.matcher.matches(event.subject())
            });
            for hook in groups.flat_map(|group| &group.hooks) {
                if !planned.iter().any(|known| known.command == hook.command) {
                    planned.push(PlannedHook {
                        command: hook.command.clone(),
                        timeout: hook.timeout,
                        scope: file.scope,
                    });
                }
            }
        }
        planned
    }

    /// Run every hook matching `input` and merge the results.
    ///
    /// Hooks run in parallel, each under its own timeout. Cancelling
    /// `cancellation` kills every running hook together with its process
    /// group and yields an outcome with `cancelled` set and no decision.
    /// Dropping the returned future has the same effect on the processes.
    pub async fn run(&self, input: &HookInput, cancellation: &CancellationToken) -> HookOutcome {
        let event = input.event.name();
        let mut planned = self.plan(&input.event);
        if planned.is_empty() {
            return HookOutcome::default();
        }
        let limits = self.inner.limits;
        let skipped = planned.len().saturating_sub(limits.max_hooks_per_event);
        planned.truncate(limits.max_hooks_per_event);

        let (payload, payload_truncated) =
            input.payload(&self.inner.project_dir, limits.max_payload_bytes);
        let payload: Arc<[u8]> = payload.into();
        let permits = Arc::new(Semaphore::new(limits.max_parallel.max(1)));
        let mut tasks = JoinSet::new();
        for (index, hook) in planned.iter().cloned().enumerate() {
            let inner = Arc::clone(&self.inner);
            let payload = Arc::clone(&payload);
            let permits = Arc::clone(&permits);
            let cancellation = cancellation.clone();
            tasks.spawn(async move {
                let _permit = permits.acquire_owned().await;
                (index, execute(&inner, &hook, event, payload, &cancellation).await)
            });
        }

        let mut runs: Vec<Option<HookRun>> = vec![None; planned.len()];
        while let Some(joined) = tasks.join_next().await {
            match joined {
                Ok((index, run)) => runs[index] = Some(run),
                Err(error) => tracing::error!(%error, "hook task failed"),
            }
        }
        let runs = runs
            .into_iter()
            .zip(&planned)
            .map(|(run, hook)| {
                let mut run = run.unwrap_or_else(|| {
                    let failure = HookStatus::SpawnFailed("hook task failed".to_owned());
                    HookRun::new(&hook.command, hook.scope, failure)
                });
                run.interpret(event);
                run
            })
            .collect();

        let mut outcome = HookOutcome::merge(runs);
        if skipped > 0 {
            outcome.warnings.push(format!(
                "{skipped} {event} hooks were skipped: at most {} run per event",
                limits.max_hooks_per_event
            ));
        }
        if payload_truncated {
            outcome.warnings.push(format!(
                "{event} hook input exceeded {} bytes and was truncated",
                limits.max_payload_bytes
            ));
        }
        outcome
    }
}

async fn execute(
    inner: &Inner,
    hook: &PlannedHook,
    event: HookEventName,
    payload: Arc<[u8]>,
    cancellation: &CancellationToken,
) -> HookRun {
    let started = Instant::now();
    if cancellation.is_cancelled() {
        return HookRun::new(&hook.command, hook.scope, HookStatus::Cancelled);
    }
    let mut command = shell(&hook.command);
    command
        .current_dir(&inner.project_dir)
        .env_clear()
        .envs(inner.env.iter())
        .env(PROJECT_DIR_VAR, &inner.project_dir)
        .env(COMPAT_PROJECT_DIR_VAR, &inner.project_dir)
        .env(HOOK_EVENT_VAR, event.as_str())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    // Each hook leads its own process group so that everything it starts can
    // be killed with it.
    #[cfg(unix)]
    command.process_group(0);

    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            return HookRun::new(
                &hook.command,
                hook.scope,
                HookStatus::SpawnFailed(error.to_string()),
            );
        }
    };
    let mut group = ProcessGroup::new(child.id());

    let stdin = child.stdin.take();
    let writer = tokio::spawn(async move {
        if let Some(mut stdin) = stdin {
            // A hook is free to ignore its input; a closed pipe is not an error.
            let _ = stdin.write_all(&payload).await;
            let _ = stdin.shutdown().await;
        }
    });
    let limit = inner.limits.max_output_bytes;
    let mut stdout = Capture::start(child.stdout.take(), limit);
    let mut stderr = Capture::start(child.stderr.take(), limit);

    let status = tokio::select! {
        biased;
        () = cancellation.cancelled() => HookStatus::Cancelled,
        waited = child.wait() => match waited {
            Ok(status) => status.code().map_or(HookStatus::Signaled, HookStatus::Exited),
            Err(error) => HookStatus::SpawnFailed(format!("waiting for the hook failed: {error}")),
        },
        () = tokio::time::sleep(hook.timeout) => HookStatus::TimedOut,
    };
    if matches!(status, HookStatus::Cancelled | HookStatus::TimedOut) {
        group.kill();
        let _ = child.start_kill();
        let _ = tokio::time::timeout(SETTLE_GRACE, child.wait()).await;
    }

    // A hook may exit while something it started still holds its pipes open.
    // Give the readers a moment, then kill the group rather than wait forever.
    let drained = async { tokio::join!(stdout.finished(), stderr.finished()) };
    if tokio::time::timeout(SETTLE_GRACE, drained).await.is_err() {
        group.kill();
        let drained = async { tokio::join!(stdout.finished(), stderr.finished()) };
        let _ = tokio::time::timeout(SETTLE_GRACE, drained).await;
    }
    group.disarm();
    writer.abort();

    let mut run = HookRun::new(&hook.command, hook.scope, status);
    let (out, out_truncated) = stdout.take();
    let (err, err_truncated) = stderr.take();
    run.stdout = out;
    run.stderr = err;
    run.output_truncated = out_truncated || err_truncated;
    run.duration = started.elapsed();
    tracing::debug!(command = %hook.command, status = ?run.status, elapsed = ?run.duration, "hook finished");
    run
}

#[cfg(unix)]
fn shell(command: &str) -> Command {
    let mut shell = Command::new("/bin/sh");
    shell.arg("-c").arg(command);
    shell
}

#[cfg(windows)]
fn shell(command: &str) -> Command {
    let mut shell = Command::new("cmd");
    // `cmd` parses the rest of its command line itself: `/S` makes it strip exactly the
    // outer pair of quotes added here and run what is between them as written. Ordinary
    // argument quoting would backslash-escape the hook's own quotes, which `cmd` does not
    // understand.
    shell.args(["/D", "/S", "/C"]).raw_arg(format!("\"{command}\""));
    shell
}

/// Kills a hook's process group, including on drop, until disarmed.
///
/// The drop path is what makes dropping [`HookRunner::run`]'s future safe:
/// `kill_on_drop` alone would kill only the shell and orphan its children.
struct ProcessGroup {
    id: Option<u32>,
}

impl ProcessGroup {
    fn new(id: Option<u32>) -> Self {
        Self { id }
    }

    fn disarm(&mut self) {
        self.id = None;
    }

    #[cfg(unix)]
    fn kill(&self) {
        use rustix::process::{Pid, Signal, kill_process_group};

        let pid = self.id.and_then(|id| i32::try_from(id).ok()).and_then(Pid::from_raw);
        if let Some(pid) = pid {
            // Failure means the group is already gone.
            let _ = kill_process_group(pid, Signal::KILL);
        }
    }

    /// Windows has no process groups; `taskkill /T` walks the tree below the hook's shell
    /// instead. That only finds descendants while the shell itself is still running.
    #[cfg(windows)]
    fn kill(&self) {
        if let Some(id) = self.id {
            let _ = std::process::Command::new("taskkill")
                .args(["/PID", &id.to_string(), "/T", "/F"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
    }
}

impl Drop for ProcessGroup {
    fn drop(&mut self) {
        self.kill();
    }
}

/// Bounded capture of one output stream.
struct Capture {
    buffer: Arc<Mutex<(Vec<u8>, bool)>>,
    reader: Option<JoinHandle<()>>,
}

impl Capture {
    fn start<R: AsyncRead + Unpin + Send + 'static>(stream: Option<R>, limit: usize) -> Self {
        let buffer = Arc::new(Mutex::new((Vec::new(), false)));
        let reader = stream.map(|mut stream| {
            let buffer = Arc::clone(&buffer);
            tokio::spawn(async move {
                let mut chunk = [0_u8; 8192];
                loop {
                    let read = match stream.read(&mut chunk).await {
                        Ok(0) | Err(_) => return,
                        Ok(read) => read,
                    };
                    let mut guard = buffer.lock().unwrap_or_else(PoisonError::into_inner);
                    let room = limit - guard.0.len();
                    guard.0.extend_from_slice(&chunk[..read.min(room)]);
                    guard.1 |= read > room;
                }
            })
        });
        Self { buffer, reader }
    }

    /// Resolves when the stream has reached end of file.
    async fn finished(&mut self) {
        if let Some(reader) = &mut self.reader {
            let _ = reader.await;
            self.reader = None;
        }
    }

    /// Stop reading and return what was captured and whether it was cut.
    fn take(mut self) -> (String, bool) {
        if let Some(reader) = self.reader.take() {
            reader.abort();
        }
        let guard = self.buffer.lock().unwrap_or_else(PoisonError::into_inner);
        (String::from_utf8_lossy(&guard.0).into_owned(), guard.1)
    }
}
