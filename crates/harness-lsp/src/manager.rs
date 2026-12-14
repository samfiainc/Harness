//! Lifecycle of the language servers behind a workspace.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex as StdMutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};

use async_trait::async_trait;
use tokio::{process::Command, sync::Mutex, task::JoinSet, time::Instant};
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

use crate::{
    ClientOptions, CommandResolver, InitializeConfig, LspClient, LspError, PathResolver,
    ResolvedServer, ServerDefinition, ServerRegistry,
};

mod edit_hook;
mod files;
mod navigate;

pub use files::FileReport;
pub use navigate::{Listing, locate_symbol};

const STDERR_REPORT_CHARS: usize = 600;

/// When and how often a crashed server is started again.
#[derive(Clone, Debug)]
pub struct RestartPolicy {
    /// Consecutive failures tolerated before a server is given up on.
    pub max_attempts: u32,
    /// Delay before the first restart; doubles with every further failure.
    pub initial_backoff: Duration,
    pub max_backoff: Duration,
    /// A server that stayed up this long has its failure count forgotten.
    pub stable_after: Duration,
}

impl Default for RestartPolicy {
    fn default() -> Self {
        Self {
            max_attempts: 3,
            initial_backoff: Duration::from_millis(500),
            max_backoff: Duration::from_secs(30),
            stable_after: Duration::from_secs(60),
        }
    }
}

impl RestartPolicy {
    fn backoff(&self, failures: u32) -> Duration {
        let doublings = failures.saturating_sub(1).min(16);
        self.initial_backoff.saturating_mul(1 << doublings).min(self.max_backoff)
    }
}

/// Limits and timing for an [`LspManager`].
#[derive(Clone, Debug)]
pub struct ManagerOptions {
    pub client: ClientOptions,
    /// Servers kept running at once; the least recently used is stopped first.
    pub max_servers: usize,
    pub restart: RestartPolicy,
    /// Quiet period after which a document's diagnostics count as settled.
    pub diagnostics_debounce: Duration,
    /// How long [`LspManager::touch_file`] waits for diagnostics.
    pub diagnostics_timeout: Duration,
    /// Larger files are not sent to language servers.
    pub max_file_bytes: u64,
    /// Upper bound on locations, symbols, or edits returned by one query.
    pub max_results: usize,
    /// Line and byte budget of [`LspManager::diagnostics_after_edit`].
    pub max_summary_lines: usize,
    pub max_summary_bytes: usize,
}

impl Default for ManagerOptions {
    fn default() -> Self {
        Self {
            client: ClientOptions::default(),
            max_servers: 6,
            restart: RestartPolicy::default(),
            diagnostics_debounce: Duration::from_millis(150),
            diagnostics_timeout: Duration::from_secs(5),
            max_file_bytes: 2 * 1024 * 1024,
            max_results: 500,
            max_summary_lines: 20,
            max_summary_bytes: 4 * 1024,
        }
    }
}

/// Starts a server and returns a connected, not yet initialized client.
#[async_trait]
pub trait ServerLauncher: Send + Sync + 'static {
    async fn launch(
        &self,
        server: &ResolvedServer,
        root: &Path,
        options: &ClientOptions,
    ) -> Result<LspClient, LspError>;
}

/// Launches servers as child processes speaking LSP over stdio.
#[derive(Clone, Copy, Debug, Default)]
pub struct ProcessLauncher;

#[async_trait]
impl ServerLauncher for ProcessLauncher {
    async fn launch(
        &self,
        server: &ResolvedServer,
        root: &Path,
        options: &ClientOptions,
    ) -> Result<LspClient, LspError> {
        let mut command = Command::new(&server.program);
        command.args(&server.args).envs(&server.definition.env).current_dir(root);
        LspClient::spawn(command, options.clone()).await
    }
}

/// Coarse state of one managed server.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ServerState {
    /// Known but not running (never started, evicted, or shut down).
    Idle,
    Running,
    /// Crashed or failed to start; will be retried after a delay.
    Backoff,
    /// Gave up: not installed, or failed too many times in a row.
    Failed,
}

/// A snapshot of one managed server, for status displays and debugging.
#[derive(Clone, Debug)]
pub struct ServerStatus {
    pub id: String,
    pub root: PathBuf,
    pub state: ServerState,
    /// Why the server is not running, when it is not.
    pub detail: Option<String>,
    /// The end of the server's standard error, when it is running.
    pub stderr_tail: String,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct ServerKey {
    id: String,
    root: PathBuf,
}

struct Slot {
    state: StdMutex<SlotState>,
    /// Held while a server is being started, so it is started only once.
    starting: Mutex<()>,
    last_used: AtomicU64,
}

enum SlotState {
    Idle { failures: u32 },
    Running(Arc<Running>),
    Backoff { failures: u32, retry_at: Instant, error: String },
    Failed { error: String },
}

pub(crate) struct Running {
    pub(crate) id: String,
    pub(crate) client: LspClient,
    started_at: Instant,
    /// Consecutive failures before this instance started.
    failures: u32,
}

struct Inner {
    workspace_root: PathBuf,
    registry: ServerRegistry,
    resolver: Arc<dyn CommandResolver>,
    launcher: Arc<dyn ServerLauncher>,
    options: ManagerOptions,
    slots: StdMutex<HashMap<ServerKey, Arc<Slot>>>,
    use_clock: AtomicU64,
    shut_down: AtomicBool,
}

/// Owns the language servers of one workspace.
///
/// Servers start lazily, the first time a file they handle is touched, once
/// per (server, project root). The manager is cheap to clone and every clone
/// shares the same servers; when the last clone is dropped the server
/// processes are killed.
#[derive(Clone)]
pub struct LspManager {
    inner: Arc<Inner>,
}

impl LspManager {
    /// Manage servers for `workspace_root`, finding executables on `PATH`.
    pub fn new(
        workspace_root: impl AsRef<Path>,
        registry: ServerRegistry,
        options: ManagerOptions,
    ) -> Result<Self, LspError> {
        Self::with_parts(
            workspace_root,
            registry,
            Arc::new(PathResolver::from_env()),
            Arc::new(ProcessLauncher),
            options,
        )
    }

    /// [`LspManager::new`] with explicit discovery and launching, for tests
    /// and for hosts that sandbox or proxy their servers.
    pub fn with_parts(
        workspace_root: impl AsRef<Path>,
        registry: ServerRegistry,
        resolver: Arc<dyn CommandResolver>,
        launcher: Arc<dyn ServerLauncher>,
        options: ManagerOptions,
    ) -> Result<Self, LspError> {
        if options.max_servers == 0 {
            return Err(LspError::InvalidOptions("max_servers must be positive"));
        }
        let requested = workspace_root.as_ref();
        let workspace_root = std::fs::canonicalize(requested)
            .ok()
            .filter(|root| root.is_dir())
            .ok_or_else(|| LspError::InvalidWorkspaceRoot(requested.to_path_buf()))?;
        Ok(Self {
            inner: Arc::new(Inner {
                workspace_root,
                registry,
                resolver,
                launcher,
                options,
                slots: StdMutex::new(HashMap::new()),
                use_clock: AtomicU64::new(1),
                shut_down: AtomicBool::new(false),
            }),
        })
    }

    /// The canonical workspace root every path is checked against.
    #[must_use]
    pub fn workspace_root(&self) -> &Path {
        &self.inner.workspace_root
    }

    #[must_use]
    pub fn registry(&self) -> &ServerRegistry {
        &self.inner.registry
    }

    #[must_use]
    pub fn options(&self) -> &ManagerOptions {
        &self.inner.options
    }

    /// Whether any enabled server handles `path` (installed or not).
    #[must_use]
    pub fn handles(&self, path: &Path) -> bool {
        !self.inner.registry.for_path(path).is_empty()
    }

    /// Every server the manager has tried to use, sorted by id and root.
    #[must_use]
    pub fn server_status(&self) -> Vec<ServerStatus> {
        let slots = lock(&self.inner.slots);
        let mut statuses: Vec<ServerStatus> = slots
            .iter()
            .map(|(key, slot)| {
                let (state, detail, stderr_tail) = match &*lock(&slot.state) {
                    SlotState::Idle { .. } => (ServerState::Idle, None, String::new()),
                    SlotState::Running(running) => {
                        (ServerState::Running, None, running.client.stderr_tail())
                    }
                    SlotState::Backoff { error, .. } => {
                        (ServerState::Backoff, Some(error.clone()), String::new())
                    }
                    SlotState::Failed { error } => {
                        (ServerState::Failed, Some(error.clone()), String::new())
                    }
                };
                ServerStatus {
                    id: key.id.clone(),
                    root: key.root.clone(),
                    state,
                    detail,
                    stderr_tail,
                }
            })
            .collect();
        statuses.sort_by(|a, b| (&a.id, &a.root).cmp(&(&b.id, &b.root)));
        statuses
    }

    /// Gracefully stop every server. The manager cannot be used afterwards.
    pub async fn shutdown(&self) {
        self.inner.shut_down.store(true, Ordering::SeqCst);
        let mut stopping = JoinSet::new();
        for running in self.take_running() {
            stopping.spawn(async move {
                if let Err(error) = running.client.shutdown().await {
                    debug!(server = %running.id, %error, "language server did not shut down cleanly");
                }
            });
        }
        while stopping.join_next().await.is_some() {}
    }

    /// The running server for `definition` at `root`, starting or restarting
    /// it when necessary and allowed.
    ///
    /// Starting happens on its own task: a caller that gives up (a tool
    /// timeout, a cancelled turn) does not abort a slow server's start-up, so
    /// the next caller finds it running instead of starting it all over again.
    pub(crate) async fn server(
        &self,
        definition: &ServerDefinition,
        root: &Path,
    ) -> Result<Arc<Running>, LspError> {
        if self.inner.shut_down.load(Ordering::SeqCst) {
            return Err(LspError::Unavailable("the LSP manager has been shut down".to_owned()));
        }
        let key = ServerKey { id: definition.id.clone(), root: root.to_path_buf() };
        let slot = Arc::clone(lock(&self.inner.slots).entry(key.clone()).or_insert_with(|| {
            Arc::new(Slot {
                state: StdMutex::new(SlotState::Idle { failures: 0 }),
                starting: Mutex::new(()),
                last_used: AtomicU64::new(0),
            })
        }));
        slot.last_used.store(self.inner.use_clock.fetch_add(1, Ordering::SeqCst), Ordering::SeqCst);

        if let SlotState::Running(running) = &*lock(&slot.state) {
            if !running.client.is_closed() {
                return Ok(Arc::clone(running));
            }
        }
        let (manager, definition) = (self.clone(), definition.clone());
        let starting = tokio::spawn(async move { manager.acquire(&definition, &key, &slot).await });
        starting.await.unwrap_or_else(|error| {
            Err(LspError::Unavailable(format!("language server start-up task failed: {error}")))
        })
    }

    async fn acquire(
        &self,
        definition: &ServerDefinition,
        key: &ServerKey,
        slot: &Arc<Slot>,
    ) -> Result<Arc<Running>, LspError> {
        let _starting = slot.starting.lock().await;
        let failures = match self.admit(slot)? {
            Admission::Running(running) => return Ok(running),
            Admission::Start { failures } => failures,
        };

        match self.start(definition, &key.root).await {
            Ok(client) if self.inner.shut_down.load(Ordering::SeqCst) => {
                // The manager was shut down while this server was starting.
                let _ = client.shutdown().await;
                Err(LspError::Unavailable("the LSP manager has been shut down".to_owned()))
            }
            Ok(client) => {
                let running = Arc::new(Running {
                    id: definition.id.clone(),
                    client,
                    started_at: Instant::now(),
                    failures,
                });
                *lock(&slot.state) = SlotState::Running(Arc::clone(&running));
                self.watch_for_crash(slot, &running);
                self.evict_over_capacity(key);
                Ok(running)
            }
            Err(StartError::NotInstalled(error)) => {
                *lock(&slot.state) = SlotState::Failed { error: error.clone() };
                Err(LspError::Unavailable(error))
            }
            Err(StartError::Failed(error)) => {
                warn!(server = %definition.id, %error, "language server failed to start");
                Err(self.record_failure(&definition.id, slot, failures, error))
            }
        }
    }

    /// Decide, from the slot's state, whether a server is usable, may be
    /// started, or must be left alone for now.
    fn admit(&self, slot: &Slot) -> Result<Admission, LspError> {
        loop {
            let crashed = {
                let state = lock(&slot.state);
                match &*state {
                    SlotState::Running(running) if !running.client.is_closed() => {
                        return Ok(Admission::Running(Arc::clone(running)));
                    }
                    SlotState::Running(running) => Arc::clone(running),
                    SlotState::Idle { failures } => {
                        return Ok(Admission::Start { failures: *failures });
                    }
                    SlotState::Backoff { failures, retry_at, error } => {
                        let now = Instant::now();
                        if now >= *retry_at {
                            return Ok(Admission::Start { failures: *failures });
                        }
                        return Err(LspError::Unavailable(format!(
                            "{error} (restarting in {:.1}s)",
                            (*retry_at - now).as_secs_f64()
                        )));
                    }
                    SlotState::Failed { error } => {
                        return Err(LspError::Unavailable(error.clone()));
                    }
                }
            };
            // The crash watcher has not recorded this yet; do it now and
            // re-evaluate the resulting state.
            self.mark_crashed(slot, &crashed);
        }
    }

    /// Record that `crashed` died, unless the slot has already moved on.
    fn mark_crashed(&self, slot: &Slot, crashed: &Arc<Running>) {
        {
            let state = lock(&slot.state);
            if !matches!(&*state, SlotState::Running(current) if Arc::ptr_eq(current, crashed)) {
                return;
            }
        }
        // Count it as a failure unless it had been up long enough to be healthy.
        let stable = crashed.started_at.elapsed() >= self.inner.options.restart.stable_after;
        let failures = if stable { 0 } else { crashed.failures };
        let reason = crashed.client.terminal_error().unwrap_or_else(|| "connection closed".into());
        let error =
            describe_failure(&crashed.id, "crashed", &reason, &crashed.client.stderr_tail());
        warn!(server = %crashed.id, %error, "language server crashed");
        self.record_failure(&crashed.id, slot, failures, error);
    }

    /// Notice a crash when it happens, so the restart backoff is measured from
    /// the crash rather than from the next time the server is needed.
    fn watch_for_crash(&self, slot: &Arc<Slot>, running: &Arc<Running>) {
        let closed = running.client.closed_owned();
        let inner = Arc::downgrade(&self.inner);
        let slot = Arc::downgrade(slot);
        let running = Arc::downgrade(running);
        tokio::spawn(async move {
            closed.await;
            if let (Some(inner), Some(slot), Some(running)) =
                (inner.upgrade(), slot.upgrade(), running.upgrade())
            {
                Self { inner }.mark_crashed(&slot, &running);
            }
        });
    }

    /// Move a slot to backoff (or to failed, once attempts are exhausted) and
    /// return the error to report.
    fn record_failure(
        &self,
        id: &str,
        slot: &Slot,
        previous_failures: u32,
        error: String,
    ) -> LspError {
        let policy = &self.inner.options.restart;
        let failures = previous_failures.saturating_add(1);
        let mut state = lock(&slot.state);
        if failures > policy.max_attempts {
            let error =
                format!("{id} is disabled after {failures} consecutive failures; last: {error}");
            *state = SlotState::Failed { error: error.clone() };
            return LspError::Unavailable(error);
        }
        let delay = policy.backoff(failures);
        *state =
            SlotState::Backoff { failures, retry_at: Instant::now() + delay, error: error.clone() };
        LspError::Unavailable(format!("{error} (restarting in {:.1}s)", delay.as_secs_f64()))
    }

    async fn start(
        &self,
        definition: &ServerDefinition,
        root: &Path,
    ) -> Result<LspClient, StartError> {
        let resolved =
            ServerRegistry::resolve(definition, &*self.inner.resolver).ok_or_else(|| {
                let commands: Vec<String> = definition
                    .launch
                    .iter()
                    .map(|launch| format!("`{}`", launch.command))
                    .collect();
                StartError::NotInstalled(format!(
                    "{} is not installed (looked for {} on PATH)",
                    definition.id,
                    commands.join(" or ")
                ))
            })?;
        debug!(server = %definition.id, root = %root.display(), program = %resolved.program.display(), "starting language server");
        let client =
            self.inner.launcher.launch(&resolved, root, &self.inner.options.client).await.map_err(
                |error| {
                    StartError::Failed(describe_failure(
                        &definition.id,
                        "could not be started",
                        &error.to_string(),
                        "",
                    ))
                },
            )?;
        let config = InitializeConfig {
            initialization_options: definition.initialization_options.clone(),
            settings: definition.settings.clone(),
        };
        match client.initialize_with(root, config, CancellationToken::new()).await {
            Ok(_) => Ok(client),
            Err(error) => {
                let stderr = client.stderr_tail_settled(Duration::from_millis(200)).await;
                Err(StartError::Failed(describe_failure(
                    &definition.id,
                    "failed to initialize",
                    &error.to_string(),
                    &stderr,
                )))
            }
        }
    }

    /// Stop least-recently-used servers until at most `max_servers` run.
    fn evict_over_capacity(&self, keep: &ServerKey) {
        let mut evicted = Vec::new();
        {
            let slots = lock(&self.inner.slots);
            let mut running: Vec<(&ServerKey, &Arc<Slot>)> = slots
                .iter()
                .filter(|(_, slot)| matches!(&*lock(&slot.state), SlotState::Running(_)))
                .collect();
            running.sort_by_key(|(_, slot)| slot.last_used.load(Ordering::SeqCst));
            let excess = running.len().saturating_sub(self.inner.options.max_servers);
            for (key, slot) in running.into_iter().filter(|(key, _)| *key != keep).take(excess) {
                let mut state = lock(&slot.state);
                if let SlotState::Running(running) =
                    std::mem::replace(&mut *state, SlotState::Idle { failures: 0 })
                {
                    debug!(server = %key.id, root = %key.root.display(), "stopping least recently used language server");
                    evicted.push(running);
                }
            }
        }
        for running in evicted {
            tokio::spawn(async move {
                let _ = running.client.shutdown().await;
            });
        }
    }

    /// Clients of every server that is currently up.
    pub(crate) fn running(&self) -> Vec<Arc<Running>> {
        let slots = lock(&self.inner.slots);
        let mut running: Vec<Arc<Running>> = slots
            .values()
            .filter_map(|slot| match &*lock(&slot.state) {
                SlotState::Running(running) if !running.client.is_closed() => {
                    Some(Arc::clone(running))
                }
                _ => None,
            })
            .collect();
        running.sort_by(|a, b| a.id.cmp(&b.id));
        running
    }

    fn take_running(&self) -> Vec<Arc<Running>> {
        let slots = lock(&self.inner.slots);
        slots
            .values()
            .filter_map(|slot| {
                let mut state = lock(&slot.state);
                if !matches!(&*state, SlotState::Running(_)) {
                    return None;
                }
                match std::mem::replace(&mut *state, SlotState::Idle { failures: 0 }) {
                    SlotState::Running(running) => Some(running),
                    _ => None,
                }
            })
            .collect()
    }
}

enum Admission {
    Running(Arc<Running>),
    Start { failures: u32 },
}

enum StartError {
    NotInstalled(String),
    Failed(String),
}

fn describe_failure(id: &str, what: &str, reason: &str, stderr: &str) -> String {
    let stderr = stderr.trim();
    if stderr.is_empty() {
        return format!("{id} {what}: {reason}");
    }
    let skip = stderr.chars().count().saturating_sub(STDERR_REPORT_CHARS);
    let tail: String = stderr.chars().skip(skip).collect();
    format!("{id} {what}: {reason}; stderr: {}", tail.trim())
}

fn lock<T>(mutex: &StdMutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[cfg(test)]
mod tests;
