//! Running every configured MCP server and presenting their tools as one set.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex},
    time::Duration,
};

use harness_tools::{SharedTool, Tool};
use tokio::{
    sync::{broadcast::error::RecvError, watch},
    task::JoinHandle,
    time::{self, Instant},
};
use tokio_util::sync::CancellationToken;

use crate::{
    ConfigScope, Implementation, McpClient, McpConfig, McpError, McpServerConfig, McpServers,
    McpTool, ServerNotification,
    adapter::{ClientSource, McpToolAdapter},
    namespaced_tool_specs,
    resources::{McpListResources, McpReadResource},
    transport::lock,
};

/// How much of a dead server's stderr is quoted in its status.
const STATUS_STDERR_BYTES: usize = 1024;

/// How a server that was running is brought back after its connection is lost.
///
/// Only servers that reached [`McpServerState::Ready`] are reconnected. A server that never
/// starts stays failed until [`McpManager::restart`], so a broken command is not run in a loop.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReconnectPolicy {
    /// Delay before the first attempt; each further attempt doubles it.
    pub initial_delay: Duration,
    pub max_delay: Duration,
    /// Consecutive failed or short-lived attempts tolerated before giving up. Zero disables
    /// reconnection.
    pub max_attempts: u32,
    /// A connection that survives this long resets the attempt counter. Anything shorter counts
    /// as another failure, which stops a server that starts and immediately crashes from being
    /// restarted forever.
    pub stable_after: Duration,
}

impl Default for ReconnectPolicy {
    fn default() -> Self {
        Self {
            initial_delay: Duration::from_millis(500),
            max_delay: Duration::from_secs(30),
            max_attempts: 5,
            stable_after: Duration::from_secs(60),
        }
    }
}

impl ReconnectPolicy {
    fn delay(&self, attempt: u32) -> Duration {
        let doublings = attempt.saturating_sub(1).min(20);
        self.initial_delay.saturating_mul(1 << doublings).min(self.max_delay)
    }
}

/// Settings shared by every server a manager runs.
#[derive(Clone, Debug, Default)]
pub struct McpManagerOptions {
    /// Connection limits. Each server's own `timeout_ms` replaces `request_timeout`.
    pub client: McpConfig,
    /// Fingerprints of project-scoped definitions the user has approved, usually
    /// [`TrustStore::trusted_fingerprints`](crate::TrustStore::trusted_fingerprints). A
    /// project-scoped server whose fingerprint is absent is not started and reports
    /// [`McpServerState::NeedsTrust`].
    pub trusted_fingerprints: BTreeSet<String>,
    pub reconnect: ReconnectPolicy,
}

/// The lifecycle state of one configured server.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum McpServerState {
    /// Being spawned or connected, initialized, and asked for its tools.
    Starting,
    Ready,
    /// Not running. `error` says why and, when a reconnect is scheduled, when.
    Failed {
        error: String,
    },
    /// Turned off in configuration (`"enabled": false`).
    Disabled,
    /// A project-scoped definition the user has not approved yet; see [`McpManager::approve`].
    NeedsTrust,
}

/// A snapshot of one server for status displays.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct McpServerStatus {
    pub name: String,
    pub scope: ConfigScope,
    /// `"stdio"`, `"http"`, `"sse"`, or `"invalid"` for a definition that failed validation.
    pub transport: &'static str,
    pub state: McpServerState,
    /// Tools currently exposed, after the server's allow/deny filter.
    pub tool_count: usize,
    pub server_info: Option<Implementation>,
    /// Usage guidance the server supplied at initialization, for the system prompt.
    pub instructions: Option<String>,
    /// The definition's fingerprint, to record in the trust store once approved.
    pub fingerprint: Option<String>,
    /// A credential-free one-line description of what would be run or contacted.
    pub summary: Option<String>,
    /// How many times a reconnect has been scheduled since the server was last started.
    pub restarts: u32,
}

struct Supervisor {
    stop: CancellationToken,
    task: JoinHandle<()>,
}

struct SlotState {
    state: McpServerState,
    client: Option<Arc<McpClient>>,
    tools: Vec<Arc<McpToolAdapter>>,
    restarts: u32,
    supervisor: Option<Supervisor>,
    /// stderr of the most recent connection that ended, kept for diagnosis.
    last_stderr: Option<String>,
}

/// One configured server and whatever is currently known about it.
pub(crate) struct ServerSlot {
    name: String,
    scope: ConfigScope,
    /// `None` for a definition that failed validation and can never be started.
    config: Option<McpServerConfig>,
    state: Mutex<SlotState>,
    /// Held while a supervisor is being stopped or started, so concurrent restarts, approvals
    /// and shutdowns of one server cannot leave two supervisors running.
    lifecycle: tokio::sync::Mutex<()>,
}

impl ServerSlot {
    fn new(
        name: String,
        scope: ConfigScope,
        config: Option<McpServerConfig>,
        state: McpServerState,
    ) -> Self {
        Self {
            name,
            scope,
            config,
            state: Mutex::new(SlotState {
                state,
                client: None,
                tools: Vec::new(),
                restarts: 0,
                supervisor: None,
                last_stderr: None,
            }),
            lifecycle: tokio::sync::Mutex::new(()),
        }
    }

    pub(crate) fn name(&self) -> &str {
        &self.name
    }

    /// The connected client, if the server is ready.
    pub(crate) fn ready_client(&self) -> Option<Arc<McpClient>> {
        let state = lock(&self.state);
        (state.state == McpServerState::Ready).then(|| state.client.clone()).flatten()
    }

    fn status(&self) -> McpServerStatus {
        let state = lock(&self.state);
        let initialization = state.client.as_ref().map(|client| client.initialization());
        McpServerStatus {
            name: self.name.clone(),
            scope: self.scope,
            transport: self.config.as_ref().map_or("invalid", |config| config.transport.kind()),
            state: state.state.clone(),
            tool_count: state.tools.len(),
            server_info: initialization.map(|result| result.server_info.clone()),
            instructions: initialization.and_then(|result| result.instructions.clone()),
            fingerprint: self.config.as_ref().map(|config| config.fingerprint().to_owned()),
            summary: self.config.as_ref().map(McpServerConfig::summary),
            restarts: state.restarts,
        }
    }
}

impl ClientSource for ServerSlot {
    fn client(&self) -> Result<Arc<McpClient>, McpError> {
        let state = lock(&self.state);
        let reason = match (&state.state, &state.client) {
            (McpServerState::Ready, Some(client)) => return Ok(client.clone()),
            (McpServerState::Ready | McpServerState::Starting, _) => "it is still starting".into(),
            (McpServerState::Failed { error }, _) => error.clone(),
            (McpServerState::Disabled, _) => "it is disabled".into(),
            (McpServerState::NeedsTrust, _) => "it has not been approved".into(),
        };
        Err(McpError::ServerUnavailable { server: self.name.clone(), reason })
    }
}

struct Common {
    options: McpManagerOptions,
    /// Bumped whenever any server's state or tool list changes.
    changes: watch::Sender<u64>,
}

impl Common {
    /// Apply `change` to a slot and wake everyone waiting on the manager.
    fn update(&self, slot: &ServerSlot, change: impl FnOnce(&mut SlotState)) {
        change(&mut lock(&slot.state));
        self.changes.send_modify(|generation| *generation = generation.wrapping_add(1));
    }
}

pub(crate) struct Inner {
    slots: BTreeMap<String, Arc<ServerSlot>>,
    common: Arc<Common>,
}

impl Inner {
    pub(crate) fn slots(&self) -> impl Iterator<Item = &Arc<ServerSlot>> {
        self.slots.values()
    }

    pub(crate) fn slot(&self, name: &str) -> Option<&Arc<ServerSlot>> {
        self.slots.get(name)
    }
}

impl Drop for Inner {
    fn drop(&mut self) {
        for slot in self.slots.values() {
            let mut state = lock(&slot.state);
            if let Some(supervisor) = state.supervisor.take() {
                supervisor.stop.cancel();
                // Aborting drops the client the supervisor owns, which kills a spawned server.
                supervisor.task.abort();
            }
            state.client = None;
            // Adapters point back at their slot; clearing them breaks the reference cycle.
            state.tools.clear();
        }
    }
}

/// Starts, supervises and stops every configured MCP server.
///
/// Servers start concurrently and independently: one that is slow, broken or untrusted never
/// delays or disables the others. Dropping the manager stops everything immediately; prefer
/// [`shutdown`](Self::shutdown), which lets stdio servers exit cleanly.
///
/// Tools handed out by [`tools`](Self::tools) stay valid across reconnects and restarts: each
/// call goes to whichever connection is current, and fails with an explanatory error while the
/// server is down.
pub struct McpManager {
    inner: Arc<Inner>,
}

impl McpManager {
    /// Begin starting every enabled, trusted server and return immediately.
    ///
    /// Must be called from within a Tokio runtime. Use
    /// [`wait_until_settled`](Self::wait_until_settled) to wait for startup to finish.
    #[must_use]
    pub fn start(servers: McpServers, options: McpManagerOptions) -> Self {
        let common = Arc::new(Common { options, changes: watch::Sender::new(0) });
        let mut slots = BTreeMap::new();
        let mut to_launch = Vec::new();
        // Invalid definitions are listed too, so a typo shows up as a failed server rather than
        // a missing one.
        for issue in servers.issues {
            let Some(name) = issue.server else { continue };
            let state = McpServerState::Failed { error: issue.message };
            slots.insert(name.clone(), Arc::new(ServerSlot::new(name, issue.scope, None, state)));
        }
        for server in servers.servers {
            let trusted = !server.requires_trust()
                || common.options.trusted_fingerprints.contains(server.fingerprint());
            let state = if !server.enabled {
                McpServerState::Disabled
            } else if !trusted {
                McpServerState::NeedsTrust
            } else {
                McpServerState::Starting
            };
            let launch = state == McpServerState::Starting;
            let slot = Arc::new(ServerSlot::new(
                server.name.clone(),
                server.scope,
                Some(server.clone()),
                state,
            ));
            if launch {
                to_launch.push((slot.clone(), server.clone()));
            }
            slots.insert(server.name, slot);
        }
        for (slot, config) in to_launch {
            launch(&slot, config, &common);
        }
        Self { inner: Arc::new(Inner { slots, common }) }
    }

    /// Wait until no server is [`Starting`](McpServerState::Starting). Each server's own
    /// `startup_timeout_ms` bounds how long this can take.
    pub async fn wait_until_settled(&self) {
        let mut changes = self.inner.common.changes.subscribe();
        loop {
            changes.borrow_and_update();
            let starting = self
                .inner
                .slots
                .values()
                .any(|slot| lock(&slot.state).state == McpServerState::Starting);
            if !starting || changes.changed().await.is_err() {
                return;
            }
        }
    }

    /// Every configured server, sorted by name, including disabled, untrusted and invalid ones.
    #[must_use]
    pub fn statuses(&self) -> Vec<McpServerStatus> {
        self.inner.slots.values().map(|slot| slot.status()).collect()
    }

    #[must_use]
    pub fn status(&self, name: &str) -> Option<McpServerStatus> {
        self.inner.slots.get(name).map(|slot| slot.status())
    }

    /// The tools of every ready server, plus `mcp_list_resources` and `mcp_read_resource` when
    /// at least one ready server offers resources. Names are unique.
    ///
    /// The set changes as servers come and go or announce tool changes; watch
    /// [`subscribe`](Self::subscribe) to know when to call this again.
    #[must_use]
    pub fn tools(&self) -> Vec<SharedTool> {
        let mut names = BTreeSet::new();
        let mut tools: Vec<SharedTool> = Vec::new();
        let mut any_resources = false;
        for slot in self.inner.slots.values() {
            let state = lock(&slot.state);
            if state.state != McpServerState::Ready {
                continue;
            }
            any_resources |=
                state.client.as_ref().is_some_and(|client| client.supports_resources());
            for tool in &state.tools {
                if names.insert(tool.spec().name) {
                    tools.push(tool.clone());
                }
            }
        }
        if any_resources {
            tools.push(Arc::new(McpListResources::new(Arc::downgrade(&self.inner))));
            tools.push(Arc::new(McpReadResource::new(Arc::downgrade(&self.inner))));
        }
        tools
    }

    /// A counter that changes whenever any server's state or tool list changes.
    #[must_use]
    pub fn subscribe(&self) -> watch::Receiver<u64> {
        self.inner.common.changes.subscribe()
    }

    /// The live connection to a ready server, for protocol features beyond tools (prompts,
    /// resources, logging). Do not hold it across a restart.
    #[must_use]
    pub fn client(&self, name: &str) -> Option<Arc<McpClient>> {
        self.inner.slots.get(name).and_then(|slot| slot.ready_client())
    }

    /// Recent stderr output of a stdio server: the live process if there is one, otherwise the
    /// last one that exited.
    #[must_use]
    pub fn stderr(&self, name: &str) -> Option<String> {
        let state = lock(&self.inner.slots.get(name)?.state);
        state
            .client
            .as_ref()
            .and_then(|client| client.stderr())
            .or_else(|| state.last_stderr.clone())
    }

    /// Stop a server if it is running and start it again, waiting until it is ready or has
    /// failed. Also the way to retry a server that failed to start or gave up reconnecting.
    pub async fn restart(&self, name: &str) -> Result<(), McpError> {
        let slot = self.slot(name)?;
        let config = self.startable(slot)?;
        if lock(&slot.state).state == McpServerState::NeedsTrust {
            return Err(McpError::ServerUnavailable {
                server: name.to_owned(),
                reason: "it has not been approved; call approve() once the user agrees".into(),
            });
        }
        self.relaunch(slot, config).await
    }

    /// Start a server that is waiting in [`McpServerState::NeedsTrust`], once the user has
    /// agreed to run it. Persisting that decision (see [`TrustStore`](crate::TrustStore)) is up
    /// to the caller. Approving a server that is already trusted restarts it.
    pub async fn approve(&self, name: &str) -> Result<(), McpError> {
        let slot = self.slot(name)?;
        let config = self.startable(slot)?;
        self.relaunch(slot, config).await
    }

    fn slot(&self, name: &str) -> Result<&Arc<ServerSlot>, McpError> {
        self.inner.slots.get(name).ok_or_else(|| McpError::ServerUnavailable {
            server: name.to_owned(),
            reason: "no MCP server with this name is configured".into(),
        })
    }

    fn startable(&self, slot: &ServerSlot) -> Result<McpServerConfig, McpError> {
        let unavailable =
            |reason: String| McpError::ServerUnavailable { server: slot.name.clone(), reason };
        let Some(config) = &slot.config else {
            let state = lock(&slot.state).state.clone();
            return Err(unavailable(match state {
                McpServerState::Failed { error } => format!("its definition is invalid: {error}"),
                _ => "its definition is invalid".into(),
            }));
        };
        if !config.enabled {
            return Err(unavailable(
                "it is disabled; set `\"enabled\": true` in its definition".into(),
            ));
        }
        Ok(config.clone())
    }

    async fn relaunch(
        &self,
        slot: &Arc<ServerSlot>,
        config: McpServerConfig,
    ) -> Result<(), McpError> {
        let common = &self.inner.common;
        let mut changes = common.changes.subscribe();
        {
            let _lifecycle = slot.lifecycle.lock().await;
            halt(slot).await;
            common.update(slot, |state| {
                state.state = McpServerState::Starting;
                state.restarts = 0;
            });
            launch(slot, config, common);
        }
        loop {
            changes.borrow_and_update();
            match lock(&slot.state).state.clone() {
                McpServerState::Starting => {}
                McpServerState::Ready => return Ok(()),
                McpServerState::Failed { error } => {
                    return Err(McpError::ServerUnavailable {
                        server: slot.name.clone(),
                        reason: error,
                    });
                }
                McpServerState::Disabled | McpServerState::NeedsTrust => return Ok(()),
            }
            if changes.changed().await.is_err() {
                return Ok(());
            }
        }
    }

    /// Stop every server: end HTTP sessions, close stdio servers' stdin and give them
    /// [`McpConfig::shutdown_grace`] to exit before killing them. Servers stop concurrently.
    /// Afterwards every previously running server reports `Failed` with a "shut down" error and
    /// can be started again with [`restart`](Self::restart).
    pub async fn shutdown(&self) {
        let stopping: Vec<_> = self
            .inner
            .slots
            .values()
            .map(|slot| {
                let slot = slot.clone();
                let common = self.inner.common.clone();
                tokio::spawn(async move {
                    let _lifecycle = slot.lifecycle.lock().await;
                    if halt(&slot).await {
                        common.update(&slot, |state| {
                            state.state = McpServerState::Failed {
                                error: "the MCP manager was shut down".into(),
                            };
                        });
                    }
                })
            })
            .collect();
        for task in stopping {
            let _ = task.await;
        }
    }
}

/// Start supervising `slot`. The slot must not have a supervisor already.
fn launch(slot: &Arc<ServerSlot>, config: McpServerConfig, common: &Arc<Common>) {
    let stop = CancellationToken::new();
    let task = tokio::spawn(supervise(slot.clone(), config, common.clone(), stop.clone()));
    lock(&slot.state).supervisor = Some(Supervisor { stop, task });
}

/// Stop a slot's supervisor and wait for it to shut its connection down. Returns whether there
/// was one.
async fn halt(slot: &ServerSlot) -> bool {
    let Some(supervisor) = lock(&slot.state).supervisor.take() else { return false };
    supervisor.stop.cancel();
    let _ = supervisor.task.await;
    let mut state = lock(&slot.state);
    state.client = None;
    state.tools.clear();
    true
}

/// Connect and list tools, as one unit bounded by the server's startup timeout.
async fn connect(
    config: &McpServerConfig,
    options: &McpManagerOptions,
) -> Result<(Arc<McpClient>, Vec<McpTool>), McpError> {
    let client = Arc::new(McpClient::connect_server(config, options.client.clone()).await?);
    if !client.supports_tools() {
        return Ok((client, Vec::new()));
    }
    match client.list_tools(CancellationToken::new()).await {
        Ok(tools) => Ok((client, tools)),
        Err(error) => {
            client.shutdown().await;
            Err(error)
        }
    }
}

fn adapters(
    slot: &Arc<ServerSlot>,
    config: &McpServerConfig,
    tools: &[McpTool],
) -> Result<Vec<Arc<McpToolAdapter>>, McpError> {
    let permitted: Vec<McpTool> =
        tools.iter().filter(|tool| config.tools.permits(&tool.name)).cloned().collect();
    let source: Arc<dyn ClientSource> = slot.clone();
    Ok(namespaced_tool_specs(&slot.name, &permitted)?
        .into_iter()
        .map(|tool| {
            Arc::new(McpToolAdapter::from_source(
                &slot.name,
                tool,
                source.clone(),
                Some(config.request_timeout),
            ))
        })
        .collect())
}

async fn supervise(
    slot: Arc<ServerSlot>,
    config: McpServerConfig,
    common: Arc<Common>,
    stop: CancellationToken,
) {
    let policy = common.options.reconnect.clone();
    let mut attempt = 0_u32;
    let mut was_ready = false;
    loop {
        common.update(&slot, |state| state.state = McpServerState::Starting);
        let started = tokio::select! {
            biased;
            // Dropping the connection attempt kills a server that was being spawned.
            () = stop.cancelled() => return,
            started = time::timeout(config.startup_timeout, connect(&config, &common.options)) => {
                started.unwrap_or_else(|_| Err(McpError::Startup {
                    reason: format!(
                        "it did not finish starting within {:?}; raise `startup_timeout_ms` if \
                         the server is slow to start",
                        config.startup_timeout
                    ),
                    stderr: String::new(),
                }))
            }
        };
        let started = started.and_then(|(client, tools)| {
            adapters(&slot, &config, &tools).map(|tools| (client, tools))
        });
        let failure = match started {
            Ok((client, tools)) => {
                was_ready = true;
                let connected_at = Instant::now();
                common.update(&slot, |state| {
                    state.state = McpServerState::Ready;
                    state.client = Some(client.clone());
                    state.tools = tools;
                });
                let stopped = serve(&slot, &config, &client, &common, &stop).await;
                let reason = client
                    .close_reason()
                    .map_or_else(|| "the connection ended".to_owned(), |error| error.to_string());
                client.shutdown().await;
                let stderr = client.stderr();
                common.update(&slot, |state| {
                    state.client = None;
                    state.tools.clear();
                    state.last_stderr = stderr.clone();
                });
                if stopped {
                    return;
                }
                if connected_at.elapsed() >= policy.stable_after {
                    attempt = 0;
                }
                let stderr = tail(stderr.as_deref().unwrap_or_default(), STATUS_STDERR_BYTES);
                match stderr.trim() {
                    "" => reason,
                    stderr => format!("{reason}\nserver stderr:\n{stderr}"),
                }
            }
            Err(error) => error.to_string(),
        };
        if !was_ready {
            common.update(&slot, |state| state.state = McpServerState::Failed { error: failure });
            return;
        }
        attempt += 1;
        if attempt > policy.max_attempts {
            let error = if policy.max_attempts == 0 {
                format!("{failure}\nReconnection is disabled; restart the server to use it again.")
            } else {
                format!(
                    "{failure}\nGave up after {} reconnect attempts; restart the server once the \
                     problem is fixed.",
                    policy.max_attempts
                )
            };
            common.update(&slot, |state| state.state = McpServerState::Failed { error });
            return;
        }
        let delay = policy.delay(attempt);
        let error = format!(
            "{failure}\nReconnecting in {delay:?} (attempt {attempt} of {}).",
            policy.max_attempts
        );
        common.update(&slot, |state| {
            state.state = McpServerState::Failed { error };
            state.restarts += 1;
        });
        tokio::select! {
            biased;
            () = stop.cancelled() => return,
            () = time::sleep(delay) => {}
        }
    }
}

/// Keep a ready server's tool list current until it disconnects or is asked to stop. Returns
/// whether it was asked to stop.
async fn serve(
    slot: &Arc<ServerSlot>,
    config: &McpServerConfig,
    client: &McpClient,
    common: &Common,
    stop: &CancellationToken,
) -> bool {
    let mut notifications = client.subscribe_notifications();
    loop {
        let refresh = tokio::select! {
            biased;
            () = stop.cancelled() => return true,
            () = client.closed() => return false,
            notification = notifications.recv() => match notification {
                Ok(notification) => notification.method == ServerNotification::TOOLS_LIST_CHANGED,
                // Skipped notifications may have included a tool list change.
                Err(RecvError::Lagged(_)) => true,
                Err(RecvError::Closed) => return false,
            },
        };
        if !refresh || !client.supports_tools() {
            continue;
        }
        // Collapse a burst of change notifications into the one refresh about to happen.
        notifications = notifications.resubscribe();
        let listed = tokio::select! {
            biased;
            () = stop.cancelled() => return true,
            listed = client.list_tools(CancellationToken::new()) => listed,
        };
        match listed.and_then(|tools| adapters(slot, config, &tools)) {
            Ok(tools) => common.update(slot, |state| state.tools = tools),
            // Keep serving the tools we know about rather than dropping a working server.
            Err(error) => {
                tracing::warn!(server = slot.name, %error, "could not refresh MCP tool list");
            }
        }
    }
}

fn tail(text: &str, max_bytes: usize) -> String {
    let mut start = text.len().saturating_sub(max_bytes);
    while !text.is_char_boundary(start) {
        start += 1;
    }
    text[start..].to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reconnect_delay_doubles_up_to_the_maximum() {
        let policy = ReconnectPolicy {
            initial_delay: Duration::from_millis(100),
            max_delay: Duration::from_secs(1),
            ..ReconnectPolicy::default()
        };
        let delays: Vec<u128> = (1..=6).map(|attempt| policy.delay(attempt).as_millis()).collect();
        assert_eq!(delays, [100, 200, 400, 800, 1000, 1000]);
        assert_eq!(policy.delay(u32::MAX), Duration::from_secs(1));
        assert_eq!(policy.delay(0), Duration::from_millis(100));
    }

    #[test]
    fn tail_keeps_the_end_on_a_character_boundary() {
        assert_eq!(tail("hello", 10), "hello");
        assert_eq!(tail("hello", 3), "llo");
        assert_eq!(tail("aé", 1), "");
        assert_eq!(tail("aéb", 2), "b");
    }
}
