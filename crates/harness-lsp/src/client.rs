use std::{
    collections::{HashMap, VecDeque},
    path::Path,
    process::Stdio,
    sync::{
        Arc, Mutex as StdMutex,
        atomic::{AtomicI64, AtomicU8, Ordering},
    },
    time::Duration,
};

use lsp_types::{
    ClientCapabilities, ClientInfo, DidChangeTextDocumentParams, DidOpenTextDocumentParams,
    GotoDefinitionParams, GotoDefinitionResponse, InitializeParams, InitializeResult, Location,
    PublishDiagnosticsClientCapabilities, PublishDiagnosticsParams, ReferenceParams,
    TextDocumentClientCapabilities, TextDocumentItem, Url, WorkspaceClientCapabilities,
    WorkspaceFolder,
};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    process::{Child, Command},
    sync::{Mutex, Semaphore, broadcast, mpsc, oneshot},
    task::JoinHandle,
    time::{Instant, sleep_until, timeout},
};
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

use crate::{FramingLimits, LspError, read_frame, write_frame};

const NEW: u8 = 0;
const INITIALIZING: u8 = 1;
const INITIALIZED: u8 = 2;
const SHUTTING_DOWN: u8 = 3;
const CLOSED: u8 = 4;

/// Resource limits and timeouts applied to a client and its transport.
#[derive(Clone, Debug)]
pub struct ClientOptions {
    pub framing: FramingLimits,
    pub request_timeout: Duration,
    pub outbound_queue_capacity: usize,
    pub max_in_flight_requests: usize,
    pub diagnostic_broadcast_capacity: usize,
    pub max_diagnostic_documents: usize,
}

impl Default for ClientOptions {
    fn default() -> Self {
        Self {
            framing: FramingLimits {
                max_header_bytes: 8 * 1024,
                max_message_bytes: 16 * 1024 * 1024,
            },
            request_timeout: Duration::from_secs(30),
            outbound_queue_capacity: 64,
            max_in_flight_requests: 64,
            diagnostic_broadcast_capacity: 64,
            max_diagnostic_documents: 1024,
        }
    }
}

impl ClientOptions {
    fn validate(&self) -> Result<(), LspError> {
        if self.framing.max_header_bytes == 0 {
            return Err(LspError::InvalidOptions("max_header_bytes must be positive"));
        }
        if self.framing.max_message_bytes == 0 {
            return Err(LspError::InvalidOptions("max_message_bytes must be positive"));
        }
        if self.outbound_queue_capacity == 0 {
            return Err(LspError::InvalidOptions("outbound_queue_capacity must be positive"));
        }
        if self.max_in_flight_requests == 0 {
            return Err(LspError::InvalidOptions("max_in_flight_requests must be positive"));
        }
        if self.diagnostic_broadcast_capacity == 0 {
            return Err(LspError::InvalidOptions("diagnostic_broadcast_capacity must be positive"));
        }
        if self.max_diagnostic_documents == 0 {
            return Err(LspError::InvalidOptions("max_diagnostic_documents must be positive"));
        }
        Ok(())
    }

    fn limits(&self) -> FramingLimits {
        self.framing
    }
}

/// An asynchronous JSON-RPC client connected to an LSP server's stdio streams.
///
/// The client owns the server process. Dropping it cancels I/O tasks and starts
/// process termination; prefer [`LspClient::shutdown`] for a graceful exit.
pub struct LspClient {
    shared: Arc<Shared>,
    cancellation: CancellationToken,
    child: Option<Arc<Mutex<Child>>>,
    reader_task: JoinHandle<()>,
    writer_task: JoinHandle<()>,
}

struct Shared {
    options: ClientOptions,
    outbound: mpsc::Sender<Outbound>,
    pending: Mutex<HashMap<i64, oneshot::Sender<Result<Value, LspError>>>>,
    request_permits: Arc<Semaphore>,
    next_request_id: AtomicI64,
    state: AtomicU8,
    diagnostics: StdMutex<DiagnosticStore>,
    diagnostics_tx: broadcast::Sender<PublishDiagnosticsParams>,
    terminal_error: StdMutex<Option<String>>,
}

struct Outbound {
    body: Vec<u8>,
    written: Option<oneshot::Sender<Result<(), LspError>>>,
}

struct DiagnosticStore {
    entries: HashMap<Url, PublishDiagnosticsParams>,
    recency: VecDeque<Url>,
    capacity: usize,
}

impl DiagnosticStore {
    fn new(capacity: usize) -> Self {
        Self { entries: HashMap::new(), recency: VecDeque::new(), capacity }
    }

    fn insert(&mut self, params: PublishDiagnosticsParams) {
        let uri = params.uri.clone();
        if self.entries.contains_key(&uri) {
            if let Some(index) = self.recency.iter().position(|cached| cached == &uri) {
                self.recency.remove(index);
            }
        }
        self.entries.insert(uri.clone(), params);
        self.recency.push_back(uri);

        while self.entries.len() > self.capacity {
            if let Some(oldest) = self.recency.pop_front() {
                self.entries.remove(&oldest);
            }
        }
    }

    fn get(&self, uri: &Url) -> Option<PublishDiagnosticsParams> {
        self.entries.get(uri).cloned()
    }
}

impl LspClient {
    /// Spawn an LSP server with piped stdin/stdout and inherited stderr.
    ///
    /// The caller configures the executable, arguments, environment, and working
    /// directory on `command`. Call [`LspClient::initialize`] before language requests.
    pub async fn spawn(mut command: Command, options: ClientOptions) -> Result<Self, LspError> {
        options.validate()?;
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .kill_on_drop(true);
        let mut child = command.spawn()?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| LspError::Transport("server stdin was not piped".to_owned()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| LspError::Transport("server stdout was not piped".to_owned()))?;

        Self::new(stdout, stdin, Some(child), options)
    }

    /// Initialize the server for one workspace folder and send `initialized`.
    pub async fn initialize(
        &self,
        workspace_root: &Path,
        cancellation: CancellationToken,
    ) -> Result<InitializeResult, LspError> {
        let workspace_uri = Url::from_directory_path(workspace_root)
            .map_err(|()| LspError::InvalidWorkspaceRoot(workspace_root.to_owned()))?;
        let workspace_name = workspace_root
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| workspace_root.display().to_string());

        self.shared
            .state
            .compare_exchange(NEW, INITIALIZING, Ordering::SeqCst, Ordering::SeqCst)
            .map_err(|_| LspError::InvalidState("initialize may only be called once"))?;

        let params = InitializeParams {
            process_id: Some(std::process::id()),
            root_uri: Some(workspace_uri.clone()),
            capabilities: ClientCapabilities {
                workspace: Some(WorkspaceClientCapabilities {
                    workspace_folders: Some(true),
                    ..Default::default()
                }),
                text_document: Some(TextDocumentClientCapabilities {
                    publish_diagnostics: Some(PublishDiagnosticsClientCapabilities {
                        version_support: Some(true),
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            },
            workspace_folders: Some(vec![WorkspaceFolder {
                uri: workspace_uri,
                name: workspace_name,
            }]),
            client_info: Some(ClientInfo {
                name: "harness-lsp".to_owned(),
                version: Some(env!("CARGO_PKG_VERSION").to_owned()),
            }),
            ..Default::default()
        };

        let result = async {
            let value = self
                .request_value("initialize", Some(serde_json::to_value(params)?), cancellation)
                .await?;
            let result = serde_json::from_value::<InitializeResult>(value)?;
            self.send_notification_value("initialized", Some(json!({}))).await?;
            Ok(result)
        }
        .await;

        if result.is_err() {
            self.shared.state.store(CLOSED, Ordering::SeqCst);
        } else {
            self.shared.state.store(INITIALIZED, Ordering::SeqCst);
        }
        result
    }

    /// Announce an opened text document.
    pub async fn did_open(&self, document: TextDocumentItem) -> Result<(), LspError> {
        self.ensure_initialized()?;
        let params = DidOpenTextDocumentParams { text_document: document };
        self.send_notification_value("textDocument/didOpen", Some(serde_json::to_value(params)?))
            .await
    }

    /// Send incremental or full-content changes for an opened text document.
    pub async fn did_change(&self, params: DidChangeTextDocumentParams) -> Result<(), LspError> {
        self.ensure_initialized()?;
        self.send_notification_value("textDocument/didChange", Some(serde_json::to_value(params)?))
            .await
    }

    /// Request definitions at a text document position.
    pub async fn definition(
        &self,
        params: GotoDefinitionParams,
        cancellation: CancellationToken,
    ) -> Result<Option<GotoDefinitionResponse>, LspError> {
        self.ensure_initialized()?;
        let value = self
            .request_value(
                "textDocument/definition",
                Some(serde_json::to_value(params)?),
                cancellation,
            )
            .await?;
        Ok(serde_json::from_value(value)?)
    }

    /// Request references at a text document position.
    pub async fn references(
        &self,
        params: ReferenceParams,
        cancellation: CancellationToken,
    ) -> Result<Option<Vec<Location>>, LspError> {
        self.ensure_initialized()?;
        let value = self
            .request_value(
                "textDocument/references",
                Some(serde_json::to_value(params)?),
                cancellation,
            )
            .await?;
        Ok(serde_json::from_value(value)?)
    }

    /// Return the latest cached diagnostics for a document, including its version.
    pub fn diagnostics(&self, uri: &Url) -> Option<PublishDiagnosticsParams> {
        lock_unpoison(&self.shared.diagnostics).get(uri)
    }

    /// Subscribe to bounded diagnostic notifications.
    ///
    /// Slow receivers can observe `RecvError::Lagged`; the cache remains available
    /// through [`LspClient::diagnostics`].
    pub fn subscribe_diagnostics(&self) -> broadcast::Receiver<PublishDiagnosticsParams> {
        self.shared.diagnostics_tx.subscribe()
    }

    /// Gracefully shut down the server, send `exit`, and reap the child process.
    pub async fn shutdown(&self) -> Result<(), LspError> {
        let state = self.shared.state.load(Ordering::SeqCst);
        if state == CLOSED {
            self.teardown().await?;
            return Ok(());
        }
        if state == NEW {
            self.shared.state.store(CLOSED, Ordering::SeqCst);
            self.teardown().await?;
            return Ok(());
        }
        self.shared
            .state
            .compare_exchange(INITIALIZED, SHUTTING_DOWN, Ordering::SeqCst, Ordering::SeqCst)
            .map_err(|_| LspError::InvalidState("shutdown requires an initialized client"))?;

        let result = match self.request_value("shutdown", None, CancellationToken::new()).await {
            Ok(_) => self.send_notification_value("exit", None).await,
            Err(error) => Err(error),
        };
        self.shared.state.store(CLOSED, Ordering::SeqCst);
        let teardown_result = self.teardown().await;
        result?;
        teardown_result
    }

    fn new<R, W>(
        reader: R,
        writer: W,
        child: Option<Child>,
        options: ClientOptions,
    ) -> Result<Self, LspError>
    where
        R: AsyncRead + Unpin + Send + 'static,
        W: AsyncWrite + Unpin + Send + 'static,
    {
        options.validate()?;
        let (outbound_tx, outbound_rx) = mpsc::channel(options.outbound_queue_capacity);
        let (diagnostics_tx, _) = broadcast::channel(options.diagnostic_broadcast_capacity);
        let shared = Arc::new(Shared {
            request_permits: Arc::new(Semaphore::new(options.max_in_flight_requests)),
            diagnostics: StdMutex::new(DiagnosticStore::new(options.max_diagnostic_documents)),
            options,
            outbound: outbound_tx,
            pending: Mutex::new(HashMap::new()),
            next_request_id: AtomicI64::new(1),
            state: AtomicU8::new(NEW),
            diagnostics_tx,
            terminal_error: StdMutex::new(None),
        });
        let cancellation = CancellationToken::new();
        let reader_task =
            tokio::spawn(run_reader(reader, Arc::clone(&shared), cancellation.clone()));
        let writer_task = tokio::spawn(run_writer(
            writer,
            outbound_rx,
            Arc::clone(&shared),
            cancellation.clone(),
        ));

        Ok(Self {
            shared,
            cancellation,
            child: child.map(|child| Arc::new(Mutex::new(child))),
            reader_task,
            writer_task,
        })
    }

    #[cfg(test)]
    fn from_io<R, W>(reader: R, writer: W, options: ClientOptions) -> Result<Self, LspError>
    where
        R: AsyncRead + Unpin + Send + 'static,
        W: AsyncWrite + Unpin + Send + 'static,
    {
        Self::new(reader, writer, None, options)
    }

    fn ensure_initialized(&self) -> Result<(), LspError> {
        match self.shared.state.load(Ordering::SeqCst) {
            INITIALIZED => Ok(()),
            NEW | INITIALIZING => Err(LspError::NotInitialized),
            _ => Err(LspError::InvalidState("client is shut down")),
        }
    }

    async fn request_value(
        &self,
        method: &str,
        params: Option<Value>,
        cancellation: CancellationToken,
    ) -> Result<Value, LspError> {
        let method = method.to_owned();
        if cancellation.is_cancelled() {
            return Err(LspError::Cancelled { method });
        }
        let deadline = Instant::now() + self.shared.options.request_timeout;
        let permits = Arc::clone(&self.shared.request_permits);
        let _permit = tokio::select! {
            biased;
            result = permits.acquire_owned() => {
                result.map_err(|_| LspError::Transport("request semaphore closed".to_owned()))?
            }
            () = cancellation.cancelled() => return Err(LspError::Cancelled { method }),
            () = sleep_until(deadline) => {
                return Err(LspError::Timeout {
                    method,
                    timeout: self.shared.options.request_timeout,
                });
            }
        };

        let id = self.shared.next_request_id.fetch_add(1, Ordering::Relaxed);
        let mut request = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
        });
        if let Some(params) = params {
            request["params"] = params;
        }
        let body = serde_json::to_vec(&request)?;
        let (response_tx, response_rx) = oneshot::channel();
        self.shared.pending.lock().await.insert(id, response_tx);

        let operation = async {
            self.shared
                .outbound
                .send(Outbound { body, written: None })
                .await
                .map_err(|_| self.shared.transport_error())?;
            response_rx.await.map_err(|_| self.shared.transport_error())?
        };

        tokio::pin!(operation);
        let result;
        let cancel_remote;
        tokio::select! {
            biased;
            response = &mut operation => {
                result = response;
                cancel_remote = false;
            }
            () = cancellation.cancelled() => {
                result = Err(LspError::Cancelled { method: method.clone() });
                cancel_remote = true;
            }
            () = sleep_until(deadline) => {
                result = Err(LspError::Timeout {
                    method: method.clone(),
                    timeout: self.shared.options.request_timeout,
                });
                cancel_remote = true;
            }
        }

        self.shared.pending.lock().await.remove(&id);
        if cancel_remote {
            self.shared.cancel_request(id);
        }
        result
    }

    async fn send_notification_value(
        &self,
        method: &str,
        params: Option<Value>,
    ) -> Result<(), LspError> {
        let mut notification = json!({
            "jsonrpc": "2.0",
            "method": method,
        });
        if let Some(params) = params {
            notification["params"] = params;
        }
        let body = serde_json::to_vec(&notification)?;
        let (written_tx, written_rx) = oneshot::channel();
        let operation = async {
            self.shared
                .outbound
                .send(Outbound { body, written: Some(written_tx) })
                .await
                .map_err(|_| self.shared.transport_error())?;
            written_rx.await.map_err(|_| self.shared.transport_error())?
        };

        match timeout(self.shared.options.request_timeout, operation).await {
            Ok(result) => result,
            Err(_) => Err(LspError::Timeout {
                method: method.to_owned(),
                timeout: self.shared.options.request_timeout,
            }),
        }
    }

    async fn teardown(&self) -> Result<(), LspError> {
        self.cancellation.cancel();
        self.reader_task.abort();
        self.writer_task.abort();
        self.shared.fail_pending("LSP client shut down").await;

        let Some(child) = &self.child else {
            return Ok(());
        };
        let mut child = child.lock().await;
        if child.try_wait()?.is_some() {
            return Ok(());
        }
        match timeout(self.shared.options.request_timeout, child.wait()).await {
            Ok(result) => {
                result?;
                Ok(())
            }
            Err(_) => {
                child.kill().await?;
                child.wait().await?;
                Ok(())
            }
        }
    }
}

impl Drop for LspClient {
    fn drop(&mut self) {
        self.cancellation.cancel();
        self.reader_task.abort();
        self.writer_task.abort();
        if let Some(child) = &self.child {
            if let Ok(mut child) = child.try_lock() {
                let _ = child.start_kill();
            }
        }
    }
}

impl Shared {
    fn transport_error(&self) -> LspError {
        let message = lock_unpoison(&self.terminal_error)
            .clone()
            .unwrap_or_else(|| "transport channel closed".to_owned());
        LspError::Transport(message)
    }

    fn set_terminal_error(&self, message: String) {
        let mut terminal = lock_unpoison(&self.terminal_error);
        if terminal.is_none() {
            *terminal = Some(message);
        }
    }

    async fn fail_pending(&self, reason: &str) {
        let pending = std::mem::take(&mut *self.pending.lock().await);
        for (_, response) in pending {
            let _ = response.send(Err(LspError::Transport(reason.to_owned())));
        }
    }

    fn cancel_request(&self, id: i64) {
        let notification = json!({
            "jsonrpc": "2.0",
            "method": "$/cancelRequest",
            "params": { "id": id },
        });
        match serde_json::to_vec(&notification) {
            Ok(body) => {
                let _ = self.outbound.try_send(Outbound { body, written: None });
            }
            Err(error) => warn!(%error, "failed to serialize LSP cancellation"),
        }
    }

    async fn handle_message(&self, message: Value) -> Result<(), LspError> {
        let object = message
            .as_object()
            .ok_or_else(|| LspError::Protocol("JSON-RPC message must be an object".to_owned()))?;

        if let Some(method) = object.get("method").and_then(Value::as_str) {
            if let Some(id) = object.get("id") {
                let response = json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": {
                        "code": -32601,
                        "message": format!("client method not supported: {method}"),
                    }
                });
                let body = serde_json::to_vec(&response)?;
                self.outbound
                    .send(Outbound { body, written: None })
                    .await
                    .map_err(|_| self.transport_error())?;
            } else if method == "textDocument/publishDiagnostics" {
                let params = serde_json::from_value::<PublishDiagnosticsParams>(
                    object.get("params").cloned().unwrap_or(Value::Null),
                )?;
                lock_unpoison(&self.diagnostics).insert(params.clone());
                let _ = self.diagnostics_tx.send(params);
            } else {
                debug!(method, "ignoring unsupported LSP server notification");
            }
            return Ok(());
        }

        let Some(id) = object.get("id").and_then(Value::as_i64) else {
            debug!("ignoring LSP message without a numeric response id");
            return Ok(());
        };
        let Some(response) = self.pending.lock().await.remove(&id) else {
            debug!(id, "ignoring response for an unknown or completed request");
            return Ok(());
        };

        let result = if let Some(error) = object.get("error") {
            let code = error.get("code").and_then(Value::as_i64).unwrap_or(-32603);
            let message = error
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("unknown server error")
                .to_owned();
            let data = error.get("data").cloned();
            Err(LspError::Server { code, message, data })
        } else {
            Ok(object.get("result").cloned().unwrap_or(Value::Null))
        };
        let _ = response.send(result);
        Ok(())
    }
}

async fn run_reader<R>(mut reader: R, shared: Arc<Shared>, cancellation: CancellationToken)
where
    R: AsyncRead + Unpin,
{
    let reason = loop {
        let frame = tokio::select! {
            biased;
            () = cancellation.cancelled() => break "LSP client stopped".to_owned(),
            frame = read_frame(&mut reader, shared.options.limits()) => frame,
        };
        match frame {
            Ok(Some(body)) => match serde_json::from_slice::<Value>(&body) {
                Ok(message) => {
                    if let Err(error) = shared.handle_message(message).await {
                        break error.to_string();
                    }
                }
                Err(error) => break format!("invalid JSON-RPC message: {error}"),
            },
            Ok(None) => break "LSP server closed stdout".to_owned(),
            Err(error) => break error.to_string(),
        }
    };

    if !cancellation.is_cancelled() {
        shared.set_terminal_error(reason.clone());
    }
    shared.fail_pending(&reason).await;
    cancellation.cancel();
}

async fn run_writer<W>(
    mut writer: W,
    mut outbound: mpsc::Receiver<Outbound>,
    shared: Arc<Shared>,
    cancellation: CancellationToken,
) where
    W: AsyncWrite + Unpin,
{
    let reason = loop {
        let message = tokio::select! {
            biased;
            () = cancellation.cancelled() => break "LSP client stopped".to_owned(),
            message = outbound.recv() => message,
        };
        let Some(Outbound { body, written }) = message else {
            break "LSP outbound channel closed".to_owned();
        };

        if let Err(error) = write_frame(&mut writer, &body, shared.options.limits()).await {
            let reason = error.to_string();
            if let Some(written) = written {
                let _ = written.send(Err(LspError::Transport(reason.clone())));
            }
            break reason;
        }
        if let Some(written) = written {
            let _ = written.send(Ok(()));
        }
    };

    if !cancellation.is_cancelled() {
        shared.set_terminal_error(reason.clone());
    }
    shared.fail_pending(&reason).await;
    cancellation.cancel();
}

fn lock_unpoison<T>(mutex: &StdMutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[cfg(test)]
mod tests;
