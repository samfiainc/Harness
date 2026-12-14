use std::{
    collections::{HashMap, HashSet, VecDeque},
    path::Path,
    process::Stdio,
    sync::{
        Arc, Mutex as StdMutex, OnceLock,
        atomic::{AtomicI64, AtomicU8, AtomicU64, Ordering},
    },
    time::Duration,
};

use lsp_types::{
    CodeActionOrCommand, Diagnostic, DocumentDiagnosticReport, DocumentDiagnosticReportKind,
    DocumentDiagnosticReportResult, DocumentSymbolResponse, GotoDefinitionResponse, Hover,
    InitializeResult, Location, Position, PublishDiagnosticsParams, Range, ServerCapabilities, Url,
    WorkspaceEdit, WorkspaceSymbolResponse,
};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite},
    process::{Child, Command},
    sync::{Mutex, Semaphore, broadcast, mpsc, oneshot, watch},
    task::JoinHandle,
    time::{Instant, sleep_until, timeout},
};
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

use crate::{FramingLimits, LspError, PositionEncoding, read_frame, write_frame};

mod diagnostics;

use diagnostics::DiagnosticStore;

const NEW: u8 = 0;
const INITIALIZING: u8 = 1;
const INITIALIZED: u8 = 2;
const SHUTTING_DOWN: u8 = 3;
const CLOSED: u8 = 4;

const SYNC_NONE: u64 = 0;

/// Concurrent work-done progress tokens tracked per server.
const MAX_PROGRESS_TOKENS: usize = 256;

/// Resource limits and timeouts applied to a client and its transport.
#[derive(Clone, Debug)]
pub struct ClientOptions {
    pub framing: FramingLimits,
    /// Deadline for ordinary requests and for writing a notification.
    pub request_timeout: Duration,
    /// Deadline for the `initialize` handshake; servers may index first.
    pub initialize_timeout: Duration,
    /// Deadline for `shutdown` and for the process to exit afterwards.
    pub shutdown_timeout: Duration,
    pub outbound_queue_capacity: usize,
    pub max_in_flight_requests: usize,
    pub diagnostic_broadcast_capacity: usize,
    pub max_diagnostic_documents: usize,
    /// Diagnostics kept per document; the rest of a larger report is dropped.
    pub max_diagnostics_per_document: usize,
    /// Open documents tracked at once; the least recently used is closed first.
    pub max_open_documents: usize,
    /// Bytes of server stderr retained for error reports.
    pub stderr_buffer_bytes: usize,
}

impl Default for ClientOptions {
    fn default() -> Self {
        Self {
            framing: FramingLimits {
                max_header_bytes: 8 * 1024,
                max_message_bytes: 16 * 1024 * 1024,
            },
            request_timeout: Duration::from_secs(30),
            initialize_timeout: Duration::from_secs(60),
            shutdown_timeout: Duration::from_secs(5),
            outbound_queue_capacity: 64,
            max_in_flight_requests: 64,
            diagnostic_broadcast_capacity: 64,
            max_diagnostic_documents: 1024,
            max_diagnostics_per_document: 1000,
            max_open_documents: 128,
            stderr_buffer_bytes: 16 * 1024,
        }
    }
}

impl ClientOptions {
    fn validate(&self) -> Result<(), LspError> {
        let positive = [
            (self.framing.max_header_bytes, "max_header_bytes must be positive"),
            (self.framing.max_message_bytes, "max_message_bytes must be positive"),
            (self.outbound_queue_capacity, "outbound_queue_capacity must be positive"),
            (self.max_in_flight_requests, "max_in_flight_requests must be positive"),
            (self.diagnostic_broadcast_capacity, "diagnostic_broadcast_capacity must be positive"),
            (self.max_diagnostic_documents, "max_diagnostic_documents must be positive"),
            (self.max_diagnostics_per_document, "max_diagnostics_per_document must be positive"),
            (self.max_open_documents, "max_open_documents must be positive"),
        ];
        match positive.iter().find(|(value, _)| *value == 0) {
            Some((_, message)) => Err(LspError::InvalidOptions(message)),
            None => Ok(()),
        }
    }

    fn limits(&self) -> FramingLimits {
        self.framing
    }
}

/// Server-specific values sent during the `initialize` handshake.
#[derive(Clone, Debug, Default)]
pub struct InitializeConfig {
    /// Sent as `initializationOptions`.
    pub initialization_options: Option<Value>,
    /// Answers `workspace/configuration` requests (looked up by dotted
    /// section) and is announced with `workspace/didChangeConfiguration`.
    pub settings: Option<Value>,
}

/// Result of synchronising a document with the server.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DocumentSync {
    /// The document version the server now has.
    pub version: i32,
    /// Whether this call opened the document or changed its text.
    pub changed: bool,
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
    stderr_task: Option<JoinHandle<()>>,
    /// Cancelled once the server's stderr has been read to the end.
    stderr_drained: CancellationToken,
    process_id: Option<u32>,
    /// Serialises version assignment with the matching notification.
    sync_lock: Mutex<()>,
}

struct Shared {
    options: ClientOptions,
    outbound: mpsc::Sender<Outbound>,
    pending: StdMutex<HashMap<i64, oneshot::Sender<Result<Value, LspError>>>>,
    request_permits: Arc<Semaphore>,
    next_request_id: AtomicI64,
    state: AtomicU8,
    /// Monotonic order of document syncs and diagnostic publications.
    clock: AtomicU64,
    session: OnceLock<Session>,
    handshake: StdMutex<Handshake>,
    documents: StdMutex<HashMap<Url, OpenDocument>>,
    diagnostics: StdMutex<DiagnosticStore>,
    diagnostics_tx: broadcast::Sender<PublishDiagnosticsParams>,
    /// Sequence number of the latest diagnostics publication or progress
    /// change; wakes diagnostics waiters.
    published: watch::Sender<u64>,
    /// Tokens of work-done progress the server has begun and not yet ended.
    progress: StdMutex<HashSet<String>>,
    last_activity: StdMutex<Instant>,
    terminal_error: StdMutex<Option<String>>,
    stderr: StdMutex<VecDeque<u8>>,
}

/// What the client told the server about itself, needed to answer its requests.
#[derive(Default)]
struct Handshake {
    workspace_folders: Value,
    settings: Option<Value>,
}

/// Negotiated facts about the running server.
struct Session {
    capabilities: Value,
    encoding: PositionEncoding,
    sync: SyncSupport,
}

#[derive(Clone, Copy, Debug)]
struct SyncSupport {
    open_close: bool,
    change: u64,
    /// `Some(include_text)` when the server wants `didSave`.
    save: Option<bool>,
}

impl SyncSupport {
    fn from_capabilities(capabilities: &Value) -> Self {
        match capabilities.get("textDocumentSync") {
            Some(Value::Number(kind)) => {
                let change = kind.as_u64().unwrap_or(SYNC_NONE);
                Self {
                    open_close: change != SYNC_NONE,
                    change,
                    save: (change != SYNC_NONE).then_some(false),
                }
            }
            Some(Value::Object(options)) => Self {
                open_close: options.get("openClose").and_then(Value::as_bool).unwrap_or(false),
                change: options.get("change").and_then(Value::as_u64).unwrap_or(SYNC_NONE),
                save: match options.get("save") {
                    Some(Value::Bool(true)) => Some(false),
                    Some(Value::Object(save)) => {
                        Some(save.get("includeText").and_then(Value::as_bool).unwrap_or(false))
                    }
                    _ => None,
                },
            },
            _ => Self { open_close: false, change: SYNC_NONE, save: None },
        }
    }
}

struct OpenDocument {
    version: i32,
    text: Arc<str>,
    language_id: String,
    /// Clock value when the current version was assigned.
    synced_seq: u64,
    last_used: u64,
}

struct Outbound {
    body: Vec<u8>,
    written: Option<oneshot::Sender<Result<(), LspError>>>,
}

impl LspClient {
    /// Spawn an LSP server with piped stdio.
    ///
    /// The caller configures the executable, arguments, environment, and working
    /// directory on `command`. Standard error is drained into a bounded buffer
    /// readable through [`LspClient::stderr_tail`]. Call
    /// [`LspClient::initialize`] before language requests.
    pub async fn spawn(mut command: Command, options: ClientOptions) -> Result<Self, LspError> {
        options.validate()?;
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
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
        let stderr = child.stderr.take();

        let process_id = child.id();
        let mut client = Self::new(stdout, stdin, Some(child), options)?;
        client.process_id = process_id;
        if let Some(stderr) = stderr {
            client.stderr_task = Some(tokio::spawn(drain_stderr(
                stderr,
                Arc::clone(&client.shared),
                client.stderr_drained.clone(),
            )));
        } else {
            client.stderr_drained.cancel();
        }
        Ok(client)
    }

    /// Connect to a server over arbitrary byte streams (sockets, pipes, tests).
    pub fn connect<R, W>(reader: R, writer: W, options: ClientOptions) -> Result<Self, LspError>
    where
        R: AsyncRead + Unpin + Send + 'static,
        W: AsyncWrite + Unpin + Send + 'static,
    {
        Self::new(reader, writer, None, options)
    }

    /// Initialize the server for one workspace folder and send `initialized`.
    pub async fn initialize(
        &self,
        workspace_root: &Path,
        cancellation: CancellationToken,
    ) -> Result<InitializeResult, LspError> {
        self.initialize_with(workspace_root, InitializeConfig::default(), cancellation).await
    }

    /// [`LspClient::initialize`] with initialization options and settings.
    pub async fn initialize_with(
        &self,
        workspace_root: &Path,
        config: InitializeConfig,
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

        let folders = json!([{ "uri": workspace_uri, "name": workspace_name }]);
        {
            let mut handshake = lock_unpoison(&self.shared.handshake);
            handshake.workspace_folders = folders.clone();
            handshake.settings.clone_from(&config.settings);
        }
        let mut params = json!({
            "processId": std::process::id(),
            "clientInfo": { "name": "harness-lsp", "version": env!("CARGO_PKG_VERSION") },
            "rootUri": workspace_uri,
            "workspaceFolders": folders,
            "capabilities": client_capabilities(),
        });
        if let Some(path) = workspace_root.to_str() {
            params["rootPath"] = json!(path);
        }
        if let Some(options) = config.initialization_options {
            params["initializationOptions"] = options;
        }

        let result = async {
            let value = self
                .request_value(
                    "initialize",
                    Some(params),
                    self.shared.options.initialize_timeout,
                    cancellation,
                )
                .await?;
            let capabilities = value.get("capabilities").cloned().unwrap_or_else(|| json!({}));
            let encoding = match capabilities.get("positionEncoding").and_then(Value::as_str) {
                Some("utf-8") => PositionEncoding::Utf8,
                Some("utf-32") => PositionEncoding::Utf32,
                _ => PositionEncoding::Utf16,
            };
            let typed = serde_json::from_value::<InitializeResult>(value).unwrap_or_else(|error| {
                // Behaviour is driven by the raw capabilities, so a server newer
                // than our protocol types is still usable.
                warn!(%error, "LSP initialize result did not match known types");
                InitializeResult { capabilities: ServerCapabilities::default(), server_info: None }
            });
            let sync = SyncSupport::from_capabilities(&capabilities);
            let _ = self.shared.session.set(Session { capabilities, encoding, sync });
            self.send_notification_value("initialized", Some(json!({}))).await?;
            if let Some(settings) = config.settings {
                self.send_notification_value(
                    "workspace/didChangeConfiguration",
                    Some(json!({ "settings": settings })),
                )
                .await?;
            }
            Ok(typed)
        }
        .await;

        let next = if result.is_ok() { INITIALIZED } else { CLOSED };
        self.shared.state.store(next, Ordering::SeqCst);
        result
    }

    /// The unit the server counts `Position::character` in.
    #[must_use]
    pub fn position_encoding(&self) -> PositionEncoding {
        self.shared.session.get().map(|session| session.encoding).unwrap_or_default()
    }

    /// The raw `capabilities` object the server returned from `initialize`.
    #[must_use]
    pub fn server_capabilities(&self) -> Option<&Value> {
        self.shared.session.get().map(|session| &session.capabilities)
    }

    /// Whether the server advertised the capability `key` (for example
    /// `"definitionProvider"`) as anything other than `false`.
    #[must_use]
    pub fn supports(&self, key: &str) -> bool {
        self.server_capabilities()
            .and_then(|capabilities| capabilities.get(key))
            .is_some_and(|value| !matches!(value, Value::Null | Value::Bool(false)))
    }

    /// Open `uri`, or replace its text when it is already open.
    pub async fn did_open(
        &self,
        uri: &Url,
        language_id: &str,
        text: &str,
    ) -> Result<DocumentSync, LspError> {
        self.sync_document(uri, language_id, text).await
    }

    /// Replace the text of an open document with a full-document change.
    ///
    /// Unchanged text keeps the current version and sends nothing.
    pub async fn did_change(&self, uri: &Url, text: &str) -> Result<DocumentSync, LspError> {
        let language_id = lock_unpoison(&self.shared.documents)
            .get(uri)
            .map(|document| document.language_id.clone())
            .ok_or_else(|| LspError::DocumentNotOpen(uri.to_string()))?;
        self.sync_document(uri, &language_id, text).await
    }

    /// Make the server's view of `uri` equal `text`, opening it if necessary.
    pub async fn sync_document(
        &self,
        uri: &Url,
        language_id: &str,
        text: &str,
    ) -> Result<DocumentSync, LspError> {
        let session = self.session()?;
        let _guard = self.sync_lock.lock().await;
        let now = self.shared.tick();

        enum Step {
            Unchanged(i32),
            Changed(i32),
            Opened(Option<Url>),
        }
        let step = {
            let mut documents = lock_unpoison(&self.shared.documents);
            match documents.get_mut(uri) {
                Some(document) if &*document.text == text => {
                    document.last_used = now;
                    Step::Unchanged(document.version)
                }
                Some(document) => {
                    document.version = document.version.saturating_add(1);
                    document.text = Arc::from(text);
                    document.synced_seq = now;
                    document.last_used = now;
                    Step::Changed(document.version)
                }
                None => {
                    let evicted = if documents.len() >= self.shared.options.max_open_documents {
                        documents
                            .iter()
                            .min_by_key(|(_, document)| document.last_used)
                            .map(|(uri, _)| uri.clone())
                    } else {
                        None
                    };
                    if let Some(evicted) = &evicted {
                        documents.remove(evicted);
                    }
                    documents.insert(
                        uri.clone(),
                        OpenDocument {
                            version: 1,
                            text: Arc::from(text),
                            language_id: language_id.to_owned(),
                            synced_seq: now,
                            last_used: now,
                        },
                    );
                    Step::Opened(evicted)
                }
            }
        };

        match step {
            Step::Unchanged(version) => Ok(DocumentSync { version, changed: false }),
            Step::Changed(version) => {
                if session.sync.change != SYNC_NONE {
                    let params = json!({
                        "textDocument": { "uri": uri, "version": version },
                        "contentChanges": [{ "text": text }],
                    });
                    self.send_notification_value("textDocument/didChange", Some(params)).await?;
                }
                Ok(DocumentSync { version, changed: true })
            }
            Step::Opened(evicted) => {
                if session.sync.open_close {
                    if let Some(evicted) = evicted {
                        let params = json!({ "textDocument": { "uri": evicted } });
                        self.send_notification_value("textDocument/didClose", Some(params)).await?;
                    }
                    let params = json!({
                        "textDocument": {
                            "uri": uri,
                            "languageId": language_id,
                            "version": 1,
                            "text": text,
                        },
                    });
                    self.send_notification_value("textDocument/didOpen", Some(params)).await?;
                }
                Ok(DocumentSync { version: 1, changed: true })
            }
        }
    }

    /// Tell the server an open document was saved, if it asked to be told.
    pub async fn did_save(&self, uri: &Url) -> Result<(), LspError> {
        let session = self.session()?;
        let _guard = self.sync_lock.lock().await;
        let text = lock_unpoison(&self.shared.documents)
            .get(uri)
            .map(|document| Arc::clone(&document.text))
            .ok_or_else(|| LspError::DocumentNotOpen(uri.to_string()))?;
        let Some(include_text) = session.sync.save else {
            return Ok(());
        };
        let mut params = json!({ "textDocument": { "uri": uri } });
        if include_text {
            params["text"] = json!(&*text);
        }
        self.send_notification_value("textDocument/didSave", Some(params)).await
    }

    /// Close a document. Closing a document that is not open is a no-op.
    pub async fn did_close(&self, uri: &Url) -> Result<(), LspError> {
        let session = self.session()?;
        let _guard = self.sync_lock.lock().await;
        if lock_unpoison(&self.shared.documents).remove(uri).is_none() {
            return Ok(());
        }
        if !session.sync.open_close {
            return Ok(());
        }
        let params = json!({ "textDocument": { "uri": uri } });
        self.send_notification_value("textDocument/didClose", Some(params)).await
    }

    /// The version last sent for an open document.
    #[must_use]
    pub fn document_version(&self, uri: &Url) -> Option<i32> {
        lock_unpoison(&self.shared.documents).get(uri).map(|document| document.version)
    }

    /// The text last sent for an open document.
    #[must_use]
    pub fn document_text(&self, uri: &Url) -> Option<Arc<str>> {
        lock_unpoison(&self.shared.documents).get(uri).map(|document| Arc::clone(&document.text))
    }

    /// Return the latest pushed diagnostics for a document, including its version.
    #[must_use]
    pub fn diagnostics(&self, uri: &Url) -> Option<PublishDiagnosticsParams> {
        lock_unpoison(&self.shared.diagnostics).pushed(uri).map(|entry| entry.params.clone())
    }

    /// Pushed and pulled diagnostics for a document, de-duplicated.
    #[must_use]
    pub fn merged_diagnostics(&self, uri: &Url) -> Vec<Diagnostic> {
        lock_unpoison(&self.shared.diagnostics).merged(uri)
    }

    /// Every document the client holds diagnostics for.
    #[must_use]
    pub fn diagnostic_uris(&self) -> Vec<Url> {
        lock_unpoison(&self.shared.diagnostics).uris()
    }

    /// Subscribe to bounded diagnostic notifications.
    ///
    /// Slow receivers can observe `RecvError::Lagged`; the cache remains available
    /// through [`LspClient::diagnostics`].
    pub fn subscribe_diagnostics(&self) -> broadcast::Receiver<PublishDiagnosticsParams> {
        self.shared.diagnostics_tx.subscribe()
    }

    /// Wait until pushed diagnostics for `version` of `uri` (or newer) settle.
    ///
    /// A publication counts when it carries a version `>= version`, or carries
    /// no version but arrived after that version was sent. Servers often
    /// publish several times (syntax first, semantics later), so the result is
    /// returned only once `debounce` passes without another publication for the
    /// document *and* the server reports no work in progress — a server that
    /// is still running its checker (rust-analyzer's `cargo check`, say) has
    /// more to publish. If `timeout` expires before anything qualifying arrives
    /// the call fails with [`LspError::Timeout`]; if it expires while waiting
    /// for things to settle, the diagnostics received so far are returned.
    pub async fn wait_for_diagnostics(
        &self,
        uri: &Url,
        version: i32,
        debounce: Duration,
        timeout: Duration,
    ) -> Result<Vec<Diagnostic>, LspError> {
        const METHOD: &str = "textDocument/publishDiagnostics";
        let deadline = Instant::now() + timeout;
        let mut published = self.shared.published.subscribe();
        loop {
            published.borrow_and_update();
            let synced_seq = lock_unpoison(&self.shared.documents)
                .get(uri)
                .filter(|document| document.version <= version)
                .map_or(0, |document| document.synced_seq);
            let qualifying = {
                let store = lock_unpoison(&self.shared.diagnostics);
                store.pushed(uri).and_then(|entry| {
                    let fresh = match entry.params.version {
                        Some(published_version) => published_version >= version,
                        None => entry.seq > synced_seq,
                    };
                    fresh.then(|| (entry.received_at, entry.params.diagnostics.clone()))
                })
            };

            let now = Instant::now();
            let wake_at = match qualifying {
                Some((received_at, diagnostics)) => {
                    let quiet_at = received_at + debounce;
                    if now >= deadline || (now >= quiet_at && !self.is_busy()) {
                        return Ok(diagnostics);
                    }
                    // Still debouncing, or debounced but the server is busy:
                    // in the latter case only new activity or the deadline helps.
                    if now >= quiet_at { deadline } else { quiet_at.min(deadline) }
                }
                None if now >= deadline => {
                    return Err(LspError::Timeout { method: METHOD.to_owned(), timeout });
                }
                None => deadline,
            };

            tokio::select! {
                biased;
                changed = published.changed() => {
                    if changed.is_err() {
                        return Err(self.shared.transport_error());
                    }
                }
                () = self.cancellation.cancelled() => return Err(self.shared.transport_error()),
                () = sleep_until(wake_at) => {}
            }
        }
    }

    /// Whether the server has announced work-done progress (indexing, a build,
    /// a checker run) that it has not yet reported finished.
    #[must_use]
    pub fn is_busy(&self) -> bool {
        !lock_unpoison(&self.shared.progress).is_empty()
    }

    /// Wait until the server has no work in progress and has been silent
    /// (no diagnostics, no progress changes) for `quiet`, or until `timeout`.
    ///
    /// Useful after pulling diagnostics: servers that answer pulls may still
    /// push more once a background check finishes.
    pub async fn wait_until_idle(&self, quiet: Duration, timeout: Duration) {
        let started = Instant::now();
        let deadline = started + timeout;
        let mut activity = self.shared.published.subscribe();
        loop {
            activity.borrow_and_update();
            let quiet_at = (*lock_unpoison(&self.shared.last_activity)).max(started) + quiet;
            let now = Instant::now();
            let busy = self.is_busy();
            if now >= deadline || (!busy && now >= quiet_at) {
                return;
            }
            let wake_at = if busy { deadline } else { quiet_at.min(deadline) };
            tokio::select! {
                biased;
                changed = activity.changed() => {
                    if changed.is_err() {
                        return;
                    }
                }
                () = self.cancellation.cancelled() => return,
                () = sleep_until(wake_at) => {}
            }
        }
    }

    /// Whether the server answers `textDocument/diagnostic`.
    #[must_use]
    pub fn supports_pull_diagnostics(&self) -> bool {
        self.supports("diagnosticProvider")
    }

    /// Request diagnostics for a document (`textDocument/diagnostic`).
    ///
    /// The previous result id is sent along, and an "unchanged" report resolves
    /// to the previously pulled items.
    pub async fn pull_diagnostics(
        &self,
        uri: &Url,
        cancellation: CancellationToken,
    ) -> Result<Vec<Diagnostic>, LspError> {
        const METHOD: &str = "textDocument/diagnostic";
        self.require("diagnosticProvider", METHOD)?;
        let mut params = json!({ "textDocument": { "uri": uri } });
        if let Some(identifier) = self
            .server_capabilities()
            .and_then(|capabilities| capabilities.get("diagnosticProvider"))
            .and_then(|provider| provider.get("identifier"))
            .filter(|identifier| identifier.is_string())
        {
            params["identifier"] = identifier.clone();
        }
        let previous = lock_unpoison(&self.shared.diagnostics)
            .pulled(uri)
            .and_then(|pulled| pulled.result_id.clone());
        if let Some(previous) = previous {
            params["previousResultId"] = json!(previous);
        }

        let report: Option<DocumentDiagnosticReportResult> =
            self.request(METHOD, params, cancellation).await?;
        let mut store = lock_unpoison(&self.shared.diagnostics);
        match report {
            Some(DocumentDiagnosticReportResult::Report(DocumentDiagnosticReport::Full(full))) => {
                for (related_uri, related) in full.related_documents.unwrap_or_default() {
                    if let DocumentDiagnosticReportKind::Full(related) = related {
                        store.insert_pulled(related_uri, related.result_id, related.items);
                    }
                }
                let report = full.full_document_diagnostic_report;
                store.insert_pulled(uri.clone(), report.result_id, report.items);
            }
            Some(DocumentDiagnosticReportResult::Report(DocumentDiagnosticReport::Unchanged(
                _,
            ))) => {}
            Some(DocumentDiagnosticReportResult::Partial(_)) | None => {
                store.insert_pulled(uri.clone(), None, Vec::new());
            }
        }
        Ok(store.pulled(uri).map(|pulled| pulled.items.clone()).unwrap_or_default())
    }

    /// `textDocument/definition`, normalised to plain locations.
    pub async fn definition(
        &self,
        uri: &Url,
        position: Position,
        cancellation: CancellationToken,
    ) -> Result<Vec<Location>, LspError> {
        self.goto("textDocument/definition", "definitionProvider", uri, position, cancellation)
            .await
    }

    /// `textDocument/typeDefinition`, normalised to plain locations.
    pub async fn type_definition(
        &self,
        uri: &Url,
        position: Position,
        cancellation: CancellationToken,
    ) -> Result<Vec<Location>, LspError> {
        self.goto(
            "textDocument/typeDefinition",
            "typeDefinitionProvider",
            uri,
            position,
            cancellation,
        )
        .await
    }

    /// `textDocument/implementation`, normalised to plain locations.
    pub async fn implementation(
        &self,
        uri: &Url,
        position: Position,
        cancellation: CancellationToken,
    ) -> Result<Vec<Location>, LspError> {
        self.goto(
            "textDocument/implementation",
            "implementationProvider",
            uri,
            position,
            cancellation,
        )
        .await
    }

    /// `textDocument/references`.
    pub async fn references(
        &self,
        uri: &Url,
        position: Position,
        include_declaration: bool,
        cancellation: CancellationToken,
    ) -> Result<Vec<Location>, LspError> {
        const METHOD: &str = "textDocument/references";
        self.require("referencesProvider", METHOD)?;
        let params = json!({
            "textDocument": { "uri": uri },
            "position": position,
            "context": { "includeDeclaration": include_declaration },
        });
        let locations: Option<Vec<Location>> = self.request(METHOD, params, cancellation).await?;
        Ok(locations.unwrap_or_default())
    }

    /// `textDocument/hover`.
    pub async fn hover(
        &self,
        uri: &Url,
        position: Position,
        cancellation: CancellationToken,
    ) -> Result<Option<Hover>, LspError> {
        const METHOD: &str = "textDocument/hover";
        self.require("hoverProvider", METHOD)?;
        let params = json!({ "textDocument": { "uri": uri }, "position": position });
        self.request(METHOD, params, cancellation).await
    }

    /// `textDocument/documentSymbol`; `None` when the server has no outline.
    pub async fn document_symbols(
        &self,
        uri: &Url,
        cancellation: CancellationToken,
    ) -> Result<Option<DocumentSymbolResponse>, LspError> {
        const METHOD: &str = "textDocument/documentSymbol";
        self.require("documentSymbolProvider", METHOD)?;
        let params = json!({ "textDocument": { "uri": uri } });
        self.request(METHOD, params, cancellation).await
    }

    /// `workspace/symbol`.
    pub async fn workspace_symbols(
        &self,
        query: &str,
        cancellation: CancellationToken,
    ) -> Result<Option<WorkspaceSymbolResponse>, LspError> {
        const METHOD: &str = "workspace/symbol";
        self.require("workspaceSymbolProvider", METHOD)?;
        self.request(METHOD, json!({ "query": query }), cancellation).await
    }

    /// `textDocument/rename`. The edit is returned, never applied.
    pub async fn rename(
        &self,
        uri: &Url,
        position: Position,
        new_name: &str,
        cancellation: CancellationToken,
    ) -> Result<Option<WorkspaceEdit>, LspError> {
        const METHOD: &str = "textDocument/rename";
        self.require("renameProvider", METHOD)?;
        let params = json!({
            "textDocument": { "uri": uri },
            "position": position,
            "newName": new_name,
        });
        self.request(METHOD, params, cancellation).await
    }

    /// `textDocument/codeAction` for a range. Actions are listed, never run.
    pub async fn code_actions(
        &self,
        uri: &Url,
        range: Range,
        diagnostics: Vec<Diagnostic>,
        cancellation: CancellationToken,
    ) -> Result<Vec<CodeActionOrCommand>, LspError> {
        const METHOD: &str = "textDocument/codeAction";
        self.require("codeActionProvider", METHOD)?;
        let params = json!({
            "textDocument": { "uri": uri },
            "range": range,
            "context": { "diagnostics": diagnostics, "triggerKind": 1 },
        });
        let actions: Option<Vec<CodeActionOrCommand>> =
            self.request(METHOD, params, cancellation).await?;
        Ok(actions.unwrap_or_default())
    }

    /// Whether the connection to the server has ended.
    #[must_use]
    pub fn is_closed(&self) -> bool {
        self.cancellation.is_cancelled()
    }

    /// Resolves when the connection to the server ends for any reason.
    pub async fn closed(&self) {
        self.cancellation.cancelled().await;
    }

    /// Like [`LspClient::closed`], but not borrowing the client.
    pub fn closed_owned(&self) -> impl Future<Output = ()> + Send + 'static {
        self.cancellation.clone().cancelled_owned()
    }

    /// Forget cached diagnostics for a document (for example a deleted file).
    pub fn clear_diagnostics(&self, uri: &Url) {
        lock_unpoison(&self.shared.diagnostics).remove(uri);
    }

    /// Whether any diagnostics, pushed or pulled, are cached for a document.
    #[must_use]
    pub fn has_diagnostics(&self, uri: &Url) -> bool {
        let store = lock_unpoison(&self.shared.diagnostics);
        store.pushed(uri).is_some() || store.pulled(uri).is_some()
    }

    /// Why the transport stopped, when it stopped unexpectedly.
    #[must_use]
    pub fn terminal_error(&self) -> Option<String> {
        lock_unpoison(&self.shared.terminal_error).clone()
    }

    /// The most recent bytes the server wrote to standard error.
    #[must_use]
    pub fn stderr_tail(&self) -> String {
        let buffer = lock_unpoison(&self.shared.stderr);
        let (front, back) = buffer.as_slices();
        let mut bytes = Vec::with_capacity(buffer.len());
        bytes.extend_from_slice(front);
        bytes.extend_from_slice(back);
        String::from_utf8_lossy(&bytes).into_owned()
    }

    /// [`LspClient::stderr_tail`], after giving a server that just exited up to
    /// `limit` to have its remaining output collected.
    pub async fn stderr_tail_settled(&self, limit: Duration) -> String {
        if self.stderr_task.is_some() {
            let _ = timeout(limit, self.stderr_drained.cancelled()).await;
        }
        self.stderr_tail()
    }

    /// Operating-system id of the server process, when the client spawned one.
    #[must_use]
    pub fn process_id(&self) -> Option<u32> {
        self.process_id
    }

    /// Gracefully shut down the server, send `exit`, and reap the child process.
    pub async fn shutdown(&self) -> Result<(), LspError> {
        let state = self.shared.state.load(Ordering::SeqCst);
        if state == CLOSED || state == NEW || self.is_closed() {
            self.shared.state.store(CLOSED, Ordering::SeqCst);
            return self.teardown().await;
        }
        self.shared
            .state
            .compare_exchange(INITIALIZED, SHUTTING_DOWN, Ordering::SeqCst, Ordering::SeqCst)
            .map_err(|_| LspError::InvalidState("shutdown requires an initialized client"))?;

        let shutdown = self
            .request_value(
                "shutdown",
                None,
                self.shared.options.shutdown_timeout,
                CancellationToken::new(),
            )
            .await;
        let result = match shutdown {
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
        let (published, _) = watch::channel(0);
        let shared = Arc::new(Shared {
            request_permits: Arc::new(Semaphore::new(options.max_in_flight_requests)),
            diagnostics: StdMutex::new(DiagnosticStore::new(
                options.max_diagnostic_documents,
                options.max_diagnostics_per_document,
            )),
            options,
            outbound: outbound_tx,
            pending: StdMutex::new(HashMap::new()),
            next_request_id: AtomicI64::new(1),
            state: AtomicU8::new(NEW),
            clock: AtomicU64::new(1),
            session: OnceLock::new(),
            handshake: StdMutex::new(Handshake::default()),
            documents: StdMutex::new(HashMap::new()),
            diagnostics_tx,
            published,
            progress: StdMutex::new(HashSet::new()),
            last_activity: StdMutex::new(Instant::now()),
            terminal_error: StdMutex::new(None),
            stderr: StdMutex::new(VecDeque::new()),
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
            stderr_task: None,
            stderr_drained: CancellationToken::new(),
            process_id: None,
            sync_lock: Mutex::new(()),
        })
    }

    fn session(&self) -> Result<&Session, LspError> {
        match self.shared.state.load(Ordering::SeqCst) {
            INITIALIZED => self.shared.session.get().ok_or(LspError::NotInitialized),
            NEW | INITIALIZING => Err(LspError::NotInitialized),
            _ => Err(LspError::InvalidState("client is shut down")),
        }
    }

    fn require(&self, capability: &str, method: &str) -> Result<(), LspError> {
        self.session()?;
        if self.supports(capability) {
            Ok(())
        } else {
            Err(LspError::Unsupported { method: method.to_owned() })
        }
    }

    async fn goto(
        &self,
        method: &str,
        capability: &str,
        uri: &Url,
        position: Position,
        cancellation: CancellationToken,
    ) -> Result<Vec<Location>, LspError> {
        self.require(capability, method)?;
        let params = json!({ "textDocument": { "uri": uri }, "position": position });
        let response: Option<GotoDefinitionResponse> =
            self.request(method, params, cancellation).await?;
        Ok(match response {
            None => Vec::new(),
            Some(GotoDefinitionResponse::Scalar(location)) => vec![location],
            Some(GotoDefinitionResponse::Array(locations)) => locations,
            Some(GotoDefinitionResponse::Link(links)) => links
                .into_iter()
                .map(|link| Location { uri: link.target_uri, range: link.target_selection_range })
                .collect(),
        })
    }

    async fn request<T: DeserializeOwned>(
        &self,
        method: &str,
        params: Value,
        cancellation: CancellationToken,
    ) -> Result<T, LspError> {
        let value = self
            .request_value(method, Some(params), self.shared.options.request_timeout, cancellation)
            .await?;
        serde_json::from_value(value)
            .map_err(|error| LspError::Protocol(format!("unexpected result for {method}: {error}")))
    }

    async fn request_value(
        &self,
        method: &str,
        params: Option<Value>,
        request_timeout: Duration,
        cancellation: CancellationToken,
    ) -> Result<Value, LspError> {
        let method = method.to_owned();
        if cancellation.is_cancelled() {
            return Err(LspError::Cancelled { method });
        }
        let deadline = Instant::now() + request_timeout;
        let permits = Arc::clone(&self.shared.request_permits);
        let _permit = tokio::select! {
            biased;
            result = permits.acquire_owned() => {
                result.map_err(|_| LspError::Transport("request semaphore closed".to_owned()))?
            }
            () = cancellation.cancelled() => return Err(LspError::Cancelled { method }),
            () = sleep_until(deadline) => {
                return Err(LspError::Timeout { method, timeout: request_timeout });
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
        lock_unpoison(&self.shared.pending).insert(id, response_tx);
        // Also covers the caller dropping this future: the entry is removed and
        // the server is told to stop working on the request.
        let _guard = PendingRequest { shared: &self.shared, id };

        let operation = async {
            self.shared
                .outbound
                .send(Outbound { body, written: None })
                .await
                .map_err(|_| self.shared.transport_error())?;
            response_rx.await.map_err(|_| self.shared.transport_error())?
        };

        tokio::select! {
            biased;
            response = operation => response,
            () = cancellation.cancelled() => Err(LspError::Cancelled { method }),
            () = sleep_until(deadline) => {
                Err(LspError::Timeout { method, timeout: request_timeout })
            }
        }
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
        self.shared.fail_pending("LSP client shut down");

        let Some(child) = &self.child else {
            return Ok(());
        };
        let mut child = child.lock().await;
        if child.try_wait()?.is_some() {
            return Ok(());
        }
        match timeout(self.shared.options.shutdown_timeout, child.wait()).await {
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
        if let Some(task) = &self.stderr_task {
            task.abort();
        }
        if let Some(child) = &self.child {
            if let Ok(mut child) = child.try_lock() {
                let _ = child.start_kill();
            }
        }
    }
}

/// Removes a request from the pending table when its future completes or is
/// dropped; if no response had arrived, the server is asked to cancel it.
struct PendingRequest<'a> {
    shared: &'a Shared,
    id: i64,
}

impl Drop for PendingRequest<'_> {
    fn drop(&mut self) {
        if lock_unpoison(&self.shared.pending).remove(&self.id).is_some() {
            self.shared.cancel_request(self.id);
        }
    }
}

impl Shared {
    fn tick(&self) -> u64 {
        self.clock.fetch_add(1, Ordering::SeqCst)
    }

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

    fn fail_pending(&self, reason: &str) {
        let pending = std::mem::take(&mut *lock_unpoison(&self.pending));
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

    fn note_activity(&self, seq: u64) {
        *lock_unpoison(&self.last_activity) = Instant::now();
        self.published.send_replace(seq);
    }

    /// Follow `$/progress` begin/end pairs so waiters know when the server is
    /// still working. Report notifications and partial results are ignored.
    fn track_progress(&self, params: &Value) {
        let token = match params.get("token") {
            Some(Value::String(token)) => token.clone(),
            Some(Value::Number(token)) => token.to_string(),
            _ => return,
        };
        let changed = {
            let mut progress = lock_unpoison(&self.progress);
            match params.pointer("/value/kind").and_then(Value::as_str) {
                Some("begin") if progress.len() < MAX_PROGRESS_TOKENS => progress.insert(token),
                Some("end") => progress.remove(&token),
                _ => false,
            }
        };
        if changed {
            self.note_activity(self.tick());
        }
    }

    /// Answer a request the server sent to the client.
    ///
    /// Servers block on several of these during start-up, so every request gets
    /// a reply: a useful one where the client has something to say, a polite
    /// refusal for edits, and "method not found" otherwise.
    fn answer_server_request(&self, method: &str, params: &Value) -> Result<Value, (i64, String)> {
        match method {
            "workspace/configuration" => {
                let handshake = lock_unpoison(&self.handshake);
                let items = params.get("items").and_then(Value::as_array);
                let answers = items
                    .map(|items| {
                        items
                            .iter()
                            .map(|item| {
                                let section = item.get("section").and_then(Value::as_str);
                                lookup_section(handshake.settings.as_ref(), section)
                            })
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default();
                Ok(Value::Array(answers))
            }
            "workspace/workspaceFolders" => {
                Ok(lock_unpoison(&self.handshake).workspace_folders.clone())
            }
            "workspace/applyEdit" => Ok(json!({
                "applied": false,
                "failureReason": "harness-lsp does not apply server-initiated edits",
            })),
            "window/showDocument" => Ok(json!({ "success": false })),
            "client/registerCapability"
            | "client/unregisterCapability"
            | "window/workDoneProgress/create"
            | "window/showMessageRequest"
            | "workspace/codeLens/refresh"
            | "workspace/semanticTokens/refresh"
            | "workspace/inlayHint/refresh"
            | "workspace/inlineValue/refresh"
            | "workspace/diagnostic/refresh" => Ok(Value::Null),
            _ => Err((-32601, format!("client method not supported: {method}"))),
        }
    }

    async fn handle_message(&self, message: Value) -> Result<(), LspError> {
        let object = message
            .as_object()
            .ok_or_else(|| LspError::Protocol("JSON-RPC message must be an object".to_owned()))?;

        if let Some(method) = object.get("method").and_then(Value::as_str) {
            let params = object.get("params").cloned().unwrap_or(Value::Null);
            if let Some(id) = object.get("id") {
                let response = match self.answer_server_request(method, &params) {
                    Ok(result) => json!({ "jsonrpc": "2.0", "id": id, "result": result }),
                    Err((code, message)) => json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "error": { "code": code, "message": message },
                    }),
                };
                let body = serde_json::to_vec(&response)?;
                self.outbound
                    .send(Outbound { body, written: None })
                    .await
                    .map_err(|_| self.transport_error())?;
            } else if method == "textDocument/publishDiagnostics" {
                match serde_json::from_value::<PublishDiagnosticsParams>(params) {
                    Ok(params) => {
                        let seq = self.tick();
                        lock_unpoison(&self.diagnostics).insert_pushed(params.clone(), seq);
                        self.note_activity(seq);
                        let _ = self.diagnostics_tx.send(params);
                    }
                    Err(error) => warn!(%error, "ignoring malformed publishDiagnostics"),
                }
            } else if method == "$/progress" {
                self.track_progress(&params);
            } else {
                debug!(method, "ignoring unsupported LSP server notification");
            }
            return Ok(());
        }

        let Some(id) = object.get("id").and_then(Value::as_i64) else {
            debug!("ignoring LSP message without a numeric response id");
            return Ok(());
        };
        let Some(response) = lock_unpoison(&self.pending).remove(&id) else {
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

/// Resolve a dotted configuration section (`"python.analysis"`) in `settings`.
fn lookup_section(settings: Option<&Value>, section: Option<&str>) -> Value {
    let Some(settings) = settings else {
        return Value::Null;
    };
    let Some(section) = section.filter(|section| !section.is_empty()) else {
        return settings.clone();
    };
    section
        .split('.')
        .try_fold(settings, |value, key| value.get(key))
        .cloned()
        .unwrap_or(Value::Null)
}

fn client_capabilities() -> Value {
    json!({
        "general": { "positionEncodings": PositionEncoding::offered() },
        "window": { "workDoneProgress": true },
        "workspace": {
            "workspaceFolders": true,
            "configuration": true,
            "applyEdit": false,
            "symbol": { "dynamicRegistration": false },
            "workspaceEdit": { "documentChanges": true },
        },
        "textDocument": {
            "synchronization": {
                "dynamicRegistration": false,
                "didSave": true,
                "willSave": false,
                "willSaveWaitUntil": false,
            },
            "publishDiagnostics": { "versionSupport": true, "relatedInformation": true },
            "diagnostic": { "dynamicRegistration": false, "relatedDocumentSupport": true },
            "hover": { "contentFormat": ["markdown", "plaintext"] },
            "definition": { "linkSupport": true },
            "typeDefinition": { "linkSupport": true },
            "implementation": { "linkSupport": true },
            "references": { "dynamicRegistration": false },
            "documentSymbol": { "hierarchicalDocumentSymbolSupport": true },
            "rename": { "prepareSupport": false },
            "codeAction": {
                "codeActionLiteralSupport": {
                    "codeActionKind": {
                        "valueSet": ["quickfix", "refactor", "source", "source.organizeImports"],
                    },
                },
            },
        },
    })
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
    shared.fail_pending(&reason);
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
    shared.fail_pending(&reason);
    cancellation.cancel();
}

/// Keep the newest `stderr_buffer_bytes` of server stderr.
///
/// The pipe is drained until the process closes it, even with a zero-sized
/// buffer, so a chatty server can never block on a full pipe.
async fn drain_stderr<R>(mut stderr: R, shared: Arc<Shared>, drained: CancellationToken)
where
    R: AsyncRead + Unpin,
{
    let _signal = drained.drop_guard();
    let capacity = shared.options.stderr_buffer_bytes;
    let mut chunk = [0_u8; 4096];
    loop {
        let read = match stderr.read(&mut chunk).await {
            Ok(read) if read > 0 => read,
            _ => break,
        };
        let mut buffer = lock_unpoison(&shared.stderr);
        buffer.extend(&chunk[..read]);
        let excess = buffer.len().saturating_sub(capacity);
        buffer.drain(..excess);
    }
}

fn lock_unpoison<T>(mutex: &StdMutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[cfg(test)]
mod tests;
