use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};

use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Map, Value, json};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    process::Command,
    sync::{broadcast, mpsc, oneshot},
    task::JoinHandle,
    time,
};
use tokio_util::sync::CancellationToken;

use crate::{
    CallToolResult, EnvLookup, GetPromptResult, InitializeResult, LoggingLevel, McpConfig,
    McpError, McpServerConfig, McpTool, McpTransportConfig, NamespacedTool, ProcessEnv,
    ProgressUpdate, Prompt, ReadResourceResult, Resource, ResourceTemplate, ServerNotification,
    config::SUPPORTED_PROTOCOL_VERSIONS,
    namespaced_tool_specs,
    protocol::RpcErrorObject,
    transport::{
        Frame, FrameKind, Incoming, StderrBuffer, Transport, TransportGuard,
        http::{self, HttpOptions},
        lock, sse,
        stdio::{self, StdioLimits},
    },
};

/// The variables a configured stdio server inherits from Harness's own environment.
///
/// Harness's environment usually holds model-provider API keys and other credentials, and an MCP
/// server is third-party code, so servers started from configuration get only what a program
/// needs to run at all: identity, paths, locale, temporary directories, proxy and certificate
/// settings. Anything else a server needs must be passed explicitly through its `env` block,
/// where `${VAR}` copies a value from Harness's environment.
pub const INHERITED_ENV_VARS: &[&str] = &[
    // POSIX basics
    "HOME",
    "LOGNAME",
    "PATH",
    "SHELL",
    "TERM",
    "USER",
    "LANG",
    "LC_ALL",
    "LC_CTYPE",
    "TZ",
    "TMPDIR",
    "XDG_CACHE_HOME",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "XDG_RUNTIME_DIR",
    "XDG_STATE_HOME",
    // Windows basics
    "APPDATA",
    "COMSPEC",
    "HOMEDRIVE",
    "HOMEPATH",
    "LOCALAPPDATA",
    "PATHEXT",
    "PROCESSOR_ARCHITECTURE",
    "PROGRAMDATA",
    "PROGRAMFILES",
    "SYSTEMDRIVE",
    "SYSTEMROOT",
    "TEMP",
    "TMP",
    "USERNAME",
    "USERPROFILE",
    "WINDIR",
    // Network reachability, without which package runners such as npx cannot work
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "NO_PROXY",
    "ALL_PROXY",
    "http_proxy",
    "https_proxy",
    "no_proxy",
    "all_proxy",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    "NODE_EXTRA_CA_CERTS",
];

/// The subset of `env` a configured stdio server inherits; see [`INHERITED_ENV_VARS`].
#[must_use]
pub fn inherited_environment(env: &dyn EnvLookup) -> Vec<(String, String)> {
    INHERITED_ENV_VARS
        .iter()
        .filter_map(|name| env.var(name).map(|value| ((*name).to_owned(), value)))
        .collect()
}

/// How much captured stderr is attached to a startup failure.
const STARTUP_STDERR_BYTES: usize = 2 * 1024;
/// Longest rendering of a server log entry forwarded to `tracing`.
const MAX_LOGGED_BYTES: usize = 2 * 1024;

type PendingRequest = oneshot::Sender<Result<Value, McpError>>;

/// Per-request settings. The default uses the connection's timeout, cannot be cancelled, and
/// does not ask for progress.
#[derive(Clone, Debug, Default)]
pub struct RequestOptions {
    /// Overrides [`McpConfig::request_timeout`] for this request.
    pub timeout: Option<Duration>,
    /// When this fires the request fails with [`McpError::Cancelled`] and the server is told to
    /// stop through `notifications/cancelled`.
    pub cancellation: CancellationToken,
    /// Where `notifications/progress` updates for this request are delivered. Setting it attaches
    /// a progress token to the request. Updates are dropped while the channel is full, so a slow
    /// consumer never delays the response.
    pub progress: Option<mpsc::Sender<ProgressUpdate>>,
}

impl RequestOptions {
    #[must_use]
    pub fn cancellable(cancellation: CancellationToken) -> Self {
        Self { cancellation, ..Self::default() }
    }

    #[must_use]
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }

    #[must_use]
    pub fn with_progress(mut self, progress: mpsc::Sender<ProgressUpdate>) -> Self {
        self.progress = Some(progress);
        self
    }
}

impl From<CancellationToken> for RequestOptions {
    fn from(cancellation: CancellationToken) -> Self {
        Self::cancellable(cancellation)
    }
}

struct Shared {
    next_request_id: AtomicU64,
    pending: Mutex<BTreeMap<u64, PendingRequest>>,
    progress: Mutex<BTreeMap<u64, mpsc::Sender<ProgressUpdate>>>,
    outbound: mpsc::Sender<Frame>,
    notifications: broadcast::Sender<ServerNotification>,
    closed: Mutex<Option<McpError>>,
    closed_signal: CancellationToken,
    malformed_messages: AtomicU64,
    max_message_bytes: usize,
}

impl Shared {
    fn check_open(&self) -> Result<(), McpError> {
        match lock(&self.closed).clone() {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    fn closed_error(&self) -> McpError {
        lock(&self.closed)
            .clone()
            .unwrap_or_else(|| McpError::Closed("transport is unavailable".into()))
    }

    fn close(&self, error: McpError) {
        {
            let mut closed = lock(&self.closed);
            if closed.is_some() {
                return;
            }
            *closed = Some(error.clone());
        }
        let pending = std::mem::take(&mut *lock(&self.pending));
        for (_, request) in pending {
            let _ = request.send(Err(error.clone()));
        }
        lock(&self.progress).clear();
        self.closed_signal.cancel();
    }

    fn complete(&self, id: u64, result: Result<Value, McpError>) {
        let Some(request) = lock(&self.pending).remove(&id) else {
            tracing::debug!(request_id = id, "ignoring late, duplicate or unknown MCP response");
            return;
        };
        let _ = request.send(result);
    }

    fn malformed(&self, detail: &str) {
        self.malformed_messages.fetch_add(1, Ordering::Relaxed);
        tracing::debug!(detail, "ignoring malformed MCP message");
    }

    fn encode<T: Serialize>(&self, message: &T) -> Result<Vec<u8>, McpError> {
        let bytes = serde_json::to_vec(message)
            .map_err(|error| McpError::Protocol(format!("could not encode JSON-RPC: {error}")))?;
        if bytes.len() > self.max_message_bytes {
            return Err(McpError::MessageTooLarge {
                size: bytes.len(),
                max: self.max_message_bytes,
            });
        }
        Ok(bytes)
    }
}

/// Field order is fixed (`jsonrpc`, `id`, `method`, `params`) regardless of how `serde_json`
/// orders maps, which keeps traffic easy to read and to match in line-oriented test servers.
#[derive(Serialize)]
struct OutgoingMessage<'a> {
    jsonrpc: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<u64>,
    method: &'a str,
    #[serde(skip_serializing_if = "Value::is_null")]
    params: &'a Value,
}

/// The request/notification machinery, usable before initialization has produced a client.
struct Core {
    config: McpConfig,
    shared: Arc<Shared>,
}

/// Removes a request's bookkeeping when its future completes or is dropped, and tells the server
/// to stop working on a request nobody is waiting for any more.
struct PendingGuard<'a> {
    shared: &'a Shared,
    id: u64,
    cancellable: bool,
    sent: AtomicBool,
    /// Why the request is being abandoned; `None` once it has completed.
    abandoned: Option<&'static str>,
}

impl Drop for PendingGuard<'_> {
    fn drop(&mut self) {
        lock(&self.shared.progress).remove(&self.id);
        let Some(reason) = self.abandoned else { return };
        lock(&self.shared.pending).remove(&self.id);
        if !self.cancellable || !self.sent.load(Ordering::Relaxed) {
            return;
        }
        let params = json!({ "requestId": self.id, "reason": reason });
        let message = OutgoingMessage {
            jsonrpc: "2.0",
            id: None,
            method: "notifications/cancelled",
            params: &params,
        };
        let Ok(bytes) = self.shared.encode(&message) else { return };
        let frame =
            Frame { bytes, kind: FrameKind::Notification, id: None, cancels: Some(self.id) };
        if let Err(error) = self.shared.outbound.try_send(frame) {
            tracing::debug!(%error, request_id = self.id, "could not queue MCP cancellation");
        }
    }
}

impl Core {
    async fn request(
        &self,
        method: &str,
        mut params: Value,
        options: RequestOptions,
    ) -> Result<Value, McpError> {
        if options.cancellation.is_cancelled() {
            return Err(McpError::Cancelled);
        }
        self.shared.check_open()?;
        let timeout = options.timeout.unwrap_or(self.config.request_timeout);
        let id = self.shared.next_request_id.fetch_add(1, Ordering::Relaxed);
        if let (Some(_), Value::Object(object)) = (&options.progress, &mut params) {
            let meta = object.entry("_meta").or_insert_with(|| Value::Object(Map::new()));
            if let Value::Object(meta) = meta {
                meta.insert("progressToken".to_owned(), json!(id));
            }
        }
        let is_initialize = method == "initialize";
        let bytes = self.shared.encode(&OutgoingMessage {
            jsonrpc: "2.0",
            id: Some(id),
            method,
            params: &params,
        })?;
        let frame = Frame {
            bytes,
            kind: if is_initialize { FrameKind::Initialize } else { FrameKind::Request },
            id: Some(id),
            cancels: None,
        };

        let (response, receiver) = oneshot::channel();
        lock(&self.shared.pending).insert(id, response);
        let mut guard = PendingGuard {
            shared: &self.shared,
            id,
            // The specification forbids cancelling `initialize`.
            cancellable: !is_initialize,
            sent: AtomicBool::new(false),
            abandoned: Some("request abandoned by the client"),
        };
        if let Some(progress) = options.progress {
            lock(&self.shared.progress).insert(id, progress);
        }
        // The connection may have closed between the first check and registering the request.
        self.shared.check_open()?;

        let sent = &guard.sent;
        let exchange = async {
            self.shared.outbound.send(frame).await.map_err(|_| self.shared.closed_error())?;
            sent.store(true, Ordering::Relaxed);
            receiver.await.map_err(|_| self.shared.closed_error())?
        };
        let (outcome, abandoned) = tokio::select! {
            biased;
            () = options.cancellation.cancelled() => {
                (Err(McpError::Cancelled), Some("client cancelled the request"))
            }
            () = time::sleep(timeout) => {
                (Err(McpError::Timeout(timeout)), Some("request timed out"))
            }
            result = exchange => (result, None),
        };
        guard.abandoned = abandoned;
        outcome
    }

    async fn notify(&self, method: &str, params: Value) -> Result<(), McpError> {
        self.shared.check_open()?;
        let bytes = self.shared.encode(&OutgoingMessage {
            jsonrpc: "2.0",
            id: None,
            method,
            params: &params,
        })?;
        let kind = if method == "notifications/initialized" {
            FrameKind::Initialized
        } else {
            FrameKind::Notification
        };
        let frame = Frame { bytes, kind, id: None, cancels: None };
        time::timeout(self.config.request_timeout, self.shared.outbound.send(frame))
            .await
            .map_err(|_| McpError::Timeout(self.config.request_timeout))?
            .map_err(|_| self.shared.closed_error())
    }

    async fn initialize(&self) -> Result<InitializeResult, McpError> {
        let params = json!({
            "protocolVersion": self.config.protocol_version,
            "capabilities": self.config.capabilities,
            "clientInfo": {
                "name": self.config.client_name,
                "version": self.config.client_version,
            }
        });
        let result = self.request("initialize", params, RequestOptions::default()).await?;
        let initialization: InitializeResult = serde_json::from_value(result)
            .map_err(|error| McpError::Protocol(format!("invalid initialize result: {error}")))?;
        let selected = initialization.protocol_version.as_str();
        if selected != self.config.protocol_version
            && !SUPPORTED_PROTOCOL_VERSIONS.contains(&selected)
        {
            return Err(McpError::Protocol(format!(
                "server selected unsupported MCP protocol {selected:?}; this client supports {}",
                SUPPORTED_PROTOCOL_VERSIONS.join(", ")
            )));
        }
        self.notify("notifications/initialized", Value::Null).await?;
        Ok(initialization)
    }
}

/// An initialized MCP client connected to one server.
///
/// Dropping the client stops its transport tasks and kills a server process it spawned. Use
/// [`McpClient::shutdown`] to end the session cleanly and wait for the process to exit.
pub struct McpClient {
    core: Core,
    router: JoinHandle<()>,
    guard: tokio::sync::Mutex<Option<TransportGuard>>,
    stderr: Option<StderrBuffer>,
    initialization: InitializeResult,
}

impl McpClient {
    /// Spawn an MCP server and connect to its stdin/stdout.
    ///
    /// stdin, stdout and stderr are always piped. stderr is captured into a bounded buffer
    /// available through [`stderr`](Self::stderr), and its tail is attached to the error when
    /// startup fails. The child is killed if initialization fails or the client is dropped.
    pub async fn spawn(command: &mut Command, config: McpConfig) -> Result<Self, McpError> {
        config.validate()?;
        let transport = stdio::spawn(command, stdio_limits(&config))?;
        Self::start(transport, config).await
    }

    /// Connect over an existing byte stream pair and perform MCP initialization.
    ///
    /// This is useful for custom stdio-like transports and deterministic local fake servers.
    pub async fn connect<R, W>(reader: R, writer: W, config: McpConfig) -> Result<Self, McpError>
    where
        R: AsyncRead + Unpin + Send + 'static,
        W: AsyncWrite + Unpin + Send + 'static,
    {
        config.validate()?;
        let transport = stdio::from_streams(reader, writer, stdio_limits(&config));
        Self::start(transport, config).await
    }

    /// Connect to a Streamable HTTP server at `url`, sending `headers` with every request.
    pub async fn connect_http(
        url: &str,
        headers: &BTreeMap<String, String>,
        config: McpConfig,
    ) -> Result<Self, McpError> {
        config.validate()?;
        let transport = http::connect(http_options(url, headers, &config))?;
        Self::start(transport, config).await
    }

    /// Connect to a legacy HTTP+SSE server whose event stream is at `url`.
    pub async fn connect_sse(
        url: &str,
        headers: &BTreeMap<String, String>,
        config: McpConfig,
    ) -> Result<Self, McpError> {
        config.validate()?;
        let transport = sse::connect(http_options(url, headers, &config)).await?;
        Self::start(transport, config).await
    }

    /// Connect to a configured server using whichever transport it declares. The server's
    /// `timeout_ms` becomes the connection's request timeout.
    ///
    /// A stdio server does not inherit Harness's whole environment: it receives the variables
    /// in [`INHERITED_ENV_VARS`] plus its configured `env`. Use [`spawn`](Self::spawn) with your
    /// own [`Command`] for full control.
    ///
    /// This does not check [`McpServerConfig::requires_trust`]; callers decide that first.
    pub async fn connect_server(
        server: &McpServerConfig,
        mut config: McpConfig,
    ) -> Result<Self, McpError> {
        config.request_timeout = server.request_timeout;
        match &server.transport {
            McpTransportConfig::Stdio { command, args, env, cwd } => {
                // Servers are commonly launched through `npx`, a `.cmd` shim on Windows.
                let mut process = Command::new(harness_tools::resolve_program(command.as_ref()));
                process.args(args).env_clear().envs(inherited_environment(&ProcessEnv)).envs(env);
                if let Some(cwd) = cwd {
                    process.current_dir(cwd);
                }
                Self::spawn(&mut process, config).await
            }
            McpTransportConfig::Http { url, headers } => {
                Self::connect_http(url, headers, config).await
            }
            McpTransportConfig::Sse { url, headers } => {
                Self::connect_sse(url, headers, config).await
            }
        }
    }

    async fn start(transport: Transport, config: McpConfig) -> Result<Self, McpError> {
        let Transport { outbound, inbound, mut guard } = transport;
        let (notifications, _) = broadcast::channel(config.notification_capacity);
        let shared = Arc::new(Shared {
            next_request_id: AtomicU64::new(1),
            pending: Mutex::new(BTreeMap::new()),
            progress: Mutex::new(BTreeMap::new()),
            outbound,
            notifications,
            closed: Mutex::new(None),
            closed_signal: CancellationToken::new(),
            malformed_messages: AtomicU64::new(0),
            max_message_bytes: config.max_message_bytes,
        });
        let router = tokio::spawn(route(inbound, shared.clone()));
        let stderr = guard.stderr();
        let core = Core { config, shared };
        match core.initialize().await {
            Ok(initialization) => Ok(Self {
                core,
                router,
                guard: tokio::sync::Mutex::new(Some(guard)),
                stderr,
                initialization,
            }),
            Err(error) => {
                core.shared.close(McpError::Closed("initialization failed".into()));
                guard.shutdown(Duration::ZERO).await;
                router.abort();
                Err(match stderr {
                    // A process that dies during startup usually explains itself on stderr.
                    Some(stderr) => McpError::Startup {
                        reason: error.to_string(),
                        stderr: stderr.tail(STARTUP_STDERR_BYTES),
                    },
                    None => error,
                })
            }
        }
    }

    /// The server's initialization response, including capabilities and instructions.
    #[must_use]
    pub fn initialization(&self) -> &InitializeResult {
        &self.initialization
    }

    /// The protocol revision the server selected.
    #[must_use]
    pub fn protocol_version(&self) -> &str {
        &self.initialization.protocol_version
    }

    #[must_use]
    pub fn supports_tools(&self) -> bool {
        self.initialization.capabilities.tools.is_some()
    }

    #[must_use]
    pub fn supports_resources(&self) -> bool {
        self.initialization.capabilities.resources.is_some()
    }

    #[must_use]
    pub fn supports_prompts(&self) -> bool {
        self.initialization.capabilities.prompts.is_some()
    }

    #[must_use]
    pub fn supports_logging(&self) -> bool {
        self.initialization.capabilities.logging.is_some()
    }

    /// Subscribe to server notifications. Slow subscribers receive a lagged error rather than
    /// blocking JSON-RPC response processing. Progress updates for requests that registered a
    /// [`RequestOptions::progress`] channel go to that channel instead.
    #[must_use]
    pub fn subscribe_notifications(&self) -> broadcast::Receiver<ServerNotification> {
        self.core.shared.notifications.subscribe()
    }

    /// The most recent stderr output of a spawned server, or `None` for other transports.
    #[must_use]
    pub fn stderr(&self) -> Option<String> {
        self.stderr.as_ref().map(|stderr| stderr.tail(usize::MAX))
    }

    /// How many messages from the server were discarded because they were not valid JSON-RPC.
    #[must_use]
    pub fn malformed_message_count(&self) -> u64 {
        self.core.shared.malformed_messages.load(Ordering::Relaxed)
    }

    #[must_use]
    pub fn is_closed(&self) -> bool {
        self.core.shared.closed_signal.is_cancelled()
    }

    /// Why the connection ended, once it has.
    #[must_use]
    pub fn close_reason(&self) -> Option<McpError> {
        lock(&self.core.shared.closed).clone()
    }

    /// Resolves when the connection ends for any reason, such as the server process exiting.
    pub async fn closed(&self) {
        self.core.shared.closed_signal.cancelled().await;
    }

    /// Send an arbitrary request. Prefer the typed methods; this exists for protocol features
    /// they do not cover.
    pub async fn request(
        &self,
        method: &str,
        params: Value,
        options: RequestOptions,
    ) -> Result<Value, McpError> {
        self.core.request(method, params, options).await
    }

    /// Check that the server is responsive.
    pub async fn ping(&self, cancellation: CancellationToken) -> Result<(), McpError> {
        self.core.request("ping", Value::Null, cancellation.into()).await.map(|_| ())
    }

    /// Ask the server to send log notifications at `level` and above.
    pub async fn set_log_level(
        &self,
        level: LoggingLevel,
        cancellation: CancellationToken,
    ) -> Result<(), McpError> {
        self.core
            .request("logging/setLevel", json!({ "level": level }), cancellation.into())
            .await
            .map(|_| ())
    }

    /// List all tool pages, rejecting excessive, duplicate, or cyclic pagination.
    pub async fn list_tools(
        &self,
        cancellation: CancellationToken,
    ) -> Result<Vec<McpTool>, McpError> {
        let tools: Vec<McpTool> =
            self.paginate("tools/list", "tools", self.core.config.max_tools, &cancellation).await?;
        let mut names = BTreeSet::new();
        for tool in &tools {
            if !names.insert(tool.name.as_str()) {
                return Err(McpError::Protocol(format!(
                    "tools/list returned duplicate tool {:?}",
                    tool.name
                )));
            }
        }
        Ok(tools)
    }

    /// List tools and expose their schemas with `mcp__<namespace>__<tool>` names.
    pub async fn list_tool_specs(
        &self,
        namespace: &str,
        cancellation: CancellationToken,
    ) -> Result<Vec<NamespacedTool>, McpError> {
        namespaced_tool_specs(namespace, &self.list_tools(cancellation).await?)
    }

    pub async fn call_tool(
        &self,
        name: &str,
        arguments: Value,
        cancellation: CancellationToken,
    ) -> Result<CallToolResult, McpError> {
        self.call_tool_with(name, arguments, cancellation.into()).await
    }

    /// Call a tool by its server-side name with a per-call timeout, cancellation and progress.
    pub async fn call_tool_with(
        &self,
        name: &str,
        arguments: Value,
        options: RequestOptions,
    ) -> Result<CallToolResult, McpError> {
        if name.is_empty() {
            return Err(McpError::InvalidToolName("remote tool name cannot be empty".into()));
        }
        let params = json!({ "name": name, "arguments": arguments });
        let result = self.core.request("tools/call", params, options).await?;
        serde_json::from_value(result)
            .map_err(|error| McpError::Protocol(format!("invalid tools/call result: {error}")))
    }

    pub async fn list_resources(
        &self,
        cancellation: CancellationToken,
    ) -> Result<Vec<Resource>, McpError> {
        let limit = self.core.config.max_list_items;
        self.paginate("resources/list", "resources", limit, &cancellation).await
    }

    pub async fn list_resource_templates(
        &self,
        cancellation: CancellationToken,
    ) -> Result<Vec<ResourceTemplate>, McpError> {
        let limit = self.core.config.max_list_items;
        self.paginate("resources/templates/list", "resourceTemplates", limit, &cancellation).await
    }

    pub async fn read_resource(
        &self,
        uri: &str,
        cancellation: CancellationToken,
    ) -> Result<ReadResourceResult, McpError> {
        let result =
            self.core.request("resources/read", json!({ "uri": uri }), cancellation.into()).await?;
        serde_json::from_value(result)
            .map_err(|error| McpError::Protocol(format!("invalid resources/read result: {error}")))
    }

    pub async fn list_prompts(
        &self,
        cancellation: CancellationToken,
    ) -> Result<Vec<Prompt>, McpError> {
        let limit = self.core.config.max_list_items;
        self.paginate("prompts/list", "prompts", limit, &cancellation).await
    }

    /// Render a prompt template. `arguments` maps argument names to string values.
    pub async fn get_prompt(
        &self,
        name: &str,
        arguments: &BTreeMap<String, String>,
        cancellation: CancellationToken,
    ) -> Result<GetPromptResult, McpError> {
        let params = json!({ "name": name, "arguments": arguments });
        let result = self.core.request("prompts/get", params, cancellation.into()).await?;
        serde_json::from_value(result)
            .map_err(|error| McpError::Protocol(format!("invalid prompts/get result: {error}")))
    }

    /// Follow `nextCursor` until the listing ends, bounding both items and pages.
    async fn paginate<T: DeserializeOwned>(
        &self,
        method: &str,
        field: &str,
        max_items: usize,
        cancellation: &CancellationToken,
    ) -> Result<Vec<T>, McpError> {
        let mut items = Vec::new();
        let mut cursors = BTreeSet::new();
        let mut cursor: Option<String> = None;
        loop {
            let params = match &cursor {
                Some(cursor) => json!({ "cursor": cursor }),
                None => json!({}),
            };
            let mut result = self.core.request(method, params, cancellation.clone().into()).await?;
            let Some(Value::Array(page)) = result.get_mut(field).map(Value::take) else {
                return Err(McpError::Protocol(format!(
                    "invalid {method} result: `{field}` must be an array"
                )));
            };
            if items.len().saturating_add(page.len()) > max_items {
                return Err(McpError::Protocol(format!(
                    "{method} exceeded the {max_items}-item limit"
                )));
            }
            for item in page {
                items.push(serde_json::from_value(item).map_err(|error| {
                    McpError::Protocol(format!("invalid {method} result: {error}"))
                })?);
            }
            let next_cursor = result
                .get("nextCursor")
                .and_then(Value::as_str)
                .filter(|cursor| !cursor.is_empty())
                .map(str::to_owned);
            let Some(next_cursor) = next_cursor else { break };
            if !cursors.insert(next_cursor.clone()) {
                return Err(McpError::Protocol(format!(
                    "{method} repeated pagination cursor {next_cursor:?}"
                )));
            }
            if cursors.len() >= self.core.config.max_list_pages {
                return Err(McpError::Protocol(format!(
                    "{method} exceeded the {}-page limit",
                    self.core.config.max_list_pages
                )));
            }
            cursor = Some(next_cursor);
        }
        Ok(items)
    }

    /// End the session: fail outstanding requests, close a spawned server's stdin, wait up to
    /// [`McpConfig::shutdown_grace`] for it to exit, then kill and reap it. Idempotent.
    pub async fn shutdown(&self) {
        self.core.shared.close(McpError::Closed("client shut down".into()));
        if let Some(mut guard) = self.guard.lock().await.take() {
            guard.shutdown(self.core.config.shutdown_grace).await;
        }
        self.router.abort();
    }
}

impl Drop for McpClient {
    fn drop(&mut self) {
        self.router.abort();
    }
}

fn stdio_limits(config: &McpConfig) -> StdioLimits {
    StdioLimits {
        max_message_bytes: config.max_message_bytes,
        outbound_capacity: config.outbound_queue_capacity,
        inbound_capacity: config.inbound_queue_capacity,
        max_stderr_bytes: config.max_stderr_bytes,
    }
}

fn http_options(url: &str, headers: &BTreeMap<String, String>, config: &McpConfig) -> HttpOptions {
    HttpOptions {
        url: url.to_owned(),
        headers: headers.clone(),
        max_message_bytes: config.max_message_bytes,
        outbound_capacity: config.outbound_queue_capacity,
        inbound_capacity: config.inbound_queue_capacity,
        request_timeout: config.request_timeout,
        open_event_stream: config.http_event_stream,
    }
}

async fn route(mut inbound: mpsc::Receiver<Incoming>, shared: Arc<Shared>) {
    while let Some(incoming) = inbound.recv().await {
        match incoming {
            Incoming::Message(Value::Array(batch)) => {
                for message in batch {
                    handle_message(&shared, message);
                }
            }
            Incoming::Message(message) => handle_message(&shared, message),
            Incoming::Malformed(detail) => shared.malformed(&detail),
            Incoming::RequestFailed { id, error } => shared.complete(id, Err(error)),
            Incoming::Closed(error) => {
                shared.close(error);
                return;
            }
        }
    }
    shared.close(McpError::Closed("transport stopped".into()));
}

fn handle_message(shared: &Shared, message: Value) {
    let Value::Object(mut object) = message else {
        return shared.malformed("JSON-RPC message must be an object");
    };
    if object.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return shared.malformed("JSON-RPC version must be \"2.0\"");
    }
    match object.remove("method") {
        Some(Value::String(method)) => match object.remove("id").filter(|id| !id.is_null()) {
            Some(id) => handle_server_request(shared, &id, &method),
            None => {
                handle_notification(shared, method, object.remove("params").unwrap_or(Value::Null));
            }
        },
        Some(_) => shared.malformed("JSON-RPC method must be a string"),
        None => handle_response(shared, object),
    }
}

fn handle_response(shared: &Shared, mut object: Map<String, Value>) {
    let Some(id) = object.get("id").and_then(Value::as_u64) else {
        return shared.malformed("response ID does not match any request this client sent");
    };
    // Some servers send `"error": null` next to a result; treat a null error as absent.
    let error = object.remove("error").filter(|error| !error.is_null());
    let result = match (object.remove("result"), error) {
        (Some(_), Some(_)) | (None, None) => Err(McpError::Protocol(
            "JSON-RPC response must contain exactly one of result or error".into(),
        )),
        (Some(result), None) => Ok(result),
        (None, Some(error)) => match serde_json::from_value::<RpcErrorObject>(error) {
            Ok(error) => {
                Err(McpError::Rpc { code: error.code, message: error.message, data: error.data })
            }
            Err(error) => Err(McpError::Protocol(format!("invalid JSON-RPC error: {error}"))),
        },
    };
    shared.complete(id, result);
}

fn handle_notification(shared: &Shared, method: String, params: Value) {
    if method == ServerNotification::PROGRESS {
        let sink = params
            .get("progressToken")
            .and_then(Value::as_u64)
            .and_then(|token| lock(&shared.progress).get(&token).cloned());
        if let Some(sink) = sink {
            if let Ok(update) = serde_json::from_value::<ProgressUpdate>(params) {
                // A full channel drops the update: progress is advisory and must not block.
                let _ = sink.try_send(update);
            }
            return;
        }
    }
    let notification = ServerNotification { method, params };
    if let Some(message) = notification.as_log_message() {
        let logger = message.logger.as_deref().unwrap_or_default();
        let mut data = match &message.data {
            Value::String(text) => text.clone(),
            other => other.to_string(),
        };
        if data.len() > MAX_LOGGED_BYTES {
            let mut end = MAX_LOGGED_BYTES;
            while !data.is_char_boundary(end) {
                end -= 1;
            }
            data.truncate(end);
            data.push('…');
        }
        match message.level {
            LoggingLevel::Debug => tracing::debug!(logger, "MCP server: {data}"),
            LoggingLevel::Info | LoggingLevel::Notice => {
                tracing::info!(logger, "MCP server: {data}");
            }
            LoggingLevel::Warning => tracing::warn!(logger, "MCP server: {data}"),
            LoggingLevel::Error
            | LoggingLevel::Critical
            | LoggingLevel::Alert
            | LoggingLevel::Emergency => tracing::error!(logger, "MCP server: {data}"),
        }
    }
    // No subscribers is fine; a lagging subscriber loses the oldest notifications.
    let _ = shared.notifications.send(notification);
}

fn handle_server_request(shared: &Shared, id: &Value, method: &str) {
    if !(id.is_u64() || id.is_i64() || id.is_string()) {
        return shared.malformed("JSON-RPC request ID must be a string or an integer");
    }
    let response = if method == "ping" {
        json!({ "jsonrpc": "2.0", "id": id, "result": {} })
    } else {
        json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": -32601, "message": format!("method {method:?} is not supported") }
        })
    };
    let Ok(bytes) = shared.encode(&response) else { return };
    let frame = Frame { bytes, kind: FrameKind::Response, id: None, cancels: None };
    // Never wait here: a server that floods requests faster than it reads answers loses answers
    // instead of stalling the routing of responses to our own requests.
    if let Err(error) = shared.outbound.try_send(frame) {
        tracing::debug!(%error, method, "dropping response to MCP server request");
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;

    #[test]
    fn only_allow_listed_variables_are_inherited() {
        let secret = ["provider", "api", "key"].join("-");
        let env = BTreeMap::from([
            ("PATH".to_owned(), "/usr/bin".to_owned()),
            ("HOME".to_owned(), "/home/dev".to_owned()),
            ("HTTPS_PROXY".to_owned(), "http://proxy:3128".to_owned()),
            ("ANTHROPIC_API_KEY".to_owned(), secret.clone()),
            ("GITHUB_TOKEN".to_owned(), secret.clone()),
            ("AWS_SECRET_ACCESS_KEY".to_owned(), secret.clone()),
        ]);
        let inherited: BTreeMap<String, String> = inherited_environment(&env).into_iter().collect();
        assert_eq!(
            inherited.keys().map(String::as_str).collect::<Vec<_>>(),
            ["HOME", "HTTPS_PROXY", "PATH"]
        );
        assert!(!inherited.values().any(|value| value == &secret));
        assert!(inherited_environment(&BTreeMap::<String, String>::new()).is_empty());
    }
}
