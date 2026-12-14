//! A scriptable, in-process language server speaking real LSP framing.
//!
//! Tests describe the server's behaviour with per-method handlers, connect a
//! real [`LspClient`] to it over `tokio::io::duplex`, and then inspect what the
//! client sent or drive the server side (publish diagnostics, send requests,
//! answer out of order, crash) through a [`Peer`].

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicI64, Ordering},
    },
    time::Duration,
};

use serde_json::{Value, json};
use tokio::{
    io::{DuplexStream, ReadHalf, WriteHalf, duplex},
    sync::{Notify, mpsc, oneshot},
};
use tokio_util::sync::CancellationToken;

use crate::{
    ClientOptions, CommandResolver, FramingLimits, LspClient, LspError, ResolvedServer,
    ServerLauncher, read_frame, write_frame,
};

const LIMITS: FramingLimits =
    FramingLimits { max_header_bytes: 8 * 1024, max_message_bytes: 16 * 1024 * 1024 };

/// How long test helpers wait for an expected message before failing.
const PATIENCE: Duration = Duration::from_secs(10);

/// What a request handler wants done with the request.
pub(crate) enum Reply {
    Result(Value),
    Error(i64, &'static str),
    /// Send nothing now; the test answers later via [`Peer::respond`] (or never).
    Deferred,
    /// Drop the connection, as a crashing server would.
    Crash,
}

type Handler = Arc<dyn Fn(&Value, &Peer) -> Reply + Send + Sync>;

/// Capabilities of a server that supports everything the client can ask for.
pub(crate) fn full_capabilities() -> Value {
    json!({
        "textDocumentSync": { "openClose": true, "change": 1, "save": { "includeText": false } },
        "definitionProvider": true,
        "typeDefinitionProvider": true,
        "implementationProvider": true,
        "referencesProvider": true,
        "hoverProvider": true,
        "documentSymbolProvider": true,
        "workspaceSymbolProvider": true,
        "renameProvider": true,
        "codeActionProvider": true,
    })
}

/// Client options with timeouts short enough for tests to fail fast.
pub(crate) fn test_options() -> ClientOptions {
    ClientOptions {
        request_timeout: Duration::from_secs(5),
        initialize_timeout: Duration::from_secs(5),
        shutdown_timeout: Duration::from_secs(5),
        ..Default::default()
    }
}

pub(crate) struct FakeServer {
    capabilities: Value,
    handlers: HashMap<String, Handler>,
}

impl FakeServer {
    pub(crate) fn new() -> Self {
        Self { capabilities: full_capabilities(), handlers: HashMap::new() }
    }

    /// Replace the capabilities returned from `initialize`.
    pub(crate) fn capabilities(mut self, capabilities: Value) -> Self {
        self.capabilities = capabilities;
        self
    }

    /// Set one top-level capability.
    pub(crate) fn capability(mut self, key: &str, value: Value) -> Self {
        self.capabilities[key] = value;
        self
    }

    /// Handle a request or notification. For notifications the reply is ignored.
    pub(crate) fn on(
        mut self,
        method: &str,
        handler: impl Fn(&Value, &Peer) -> Reply + Send + Sync + 'static,
    ) -> Self {
        self.handlers.insert(method.to_owned(), Arc::new(handler));
        self
    }

    /// Answer every `method` request with a fixed result.
    pub(crate) fn reply(self, method: &str, result: Value) -> Self {
        self.on(method, move |_, _| Reply::Result(result.clone()))
    }

    /// Publish diagnostics whenever a document is opened or changed. `produce`
    /// maps the document text to an LSP `Diagnostic[]` value.
    pub(crate) fn diagnose(self, produce: impl Fn(&str) -> Value + Send + Sync + 'static) -> Self {
        let produce = Arc::new(produce);
        let on_open = Arc::clone(&produce);
        self.on("textDocument/didOpen", move |params, peer| {
            let document = &params["textDocument"];
            let text = document["text"].as_str().unwrap_or_default();
            peer.publish(
                document["uri"].as_str().unwrap(),
                document["version"].as_i64(),
                on_open(text),
            );
            Reply::Deferred
        })
        .on("textDocument/didChange", move |params, peer| {
            let document = &params["textDocument"];
            let text = params["contentChanges"][0]["text"].as_str().unwrap_or_default();
            peer.publish(
                document["uri"].as_str().unwrap(),
                document["version"].as_i64(),
                produce(text),
            );
            Reply::Deferred
        })
    }

    /// Start serving and return the client's ends of the connection.
    pub(crate) fn start(self) -> (ReadHalf<DuplexStream>, WriteHalf<DuplexStream>, Peer) {
        let (client_io, server_io) = duplex(64 * 1024);
        let (client_reader, client_writer) = tokio::io::split(client_io);
        let (outbound, outbound_rx) = mpsc::unbounded_channel();
        let peer = Peer {
            outbound,
            log: Arc::default(),
            arrived: Arc::default(),
            awaiting: Arc::default(),
            next_id: Arc::new(AtomicI64::new(1)),
            kill: CancellationToken::new(),
            stopped: CancellationToken::new(),
        };
        tokio::spawn(serve(server_io, outbound_rx, self, peer.clone()));
        (client_reader, client_writer, peer)
    }

    /// Start serving and connect a client (not yet initialized).
    pub(crate) fn connect(self, options: ClientOptions) -> (LspClient, Peer) {
        let (reader, writer, peer) = self.start();
        (LspClient::connect(reader, writer, options).unwrap(), peer)
    }
}

/// The test's handle on a running fake server.
#[derive(Clone)]
pub(crate) struct Peer {
    outbound: mpsc::UnboundedSender<Value>,
    log: Arc<Mutex<Vec<Value>>>,
    arrived: Arc<Notify>,
    awaiting: Arc<Mutex<HashMap<String, oneshot::Sender<Value>>>>,
    next_id: Arc<AtomicI64>,
    kill: CancellationToken,
    stopped: CancellationToken,
}

impl Peer {
    /// Send a server → client notification.
    pub(crate) fn notify(&self, method: &str, params: Value) {
        let _ = self.outbound.send(json!({ "jsonrpc": "2.0", "method": method, "params": params }));
    }

    /// Send `textDocument/publishDiagnostics`.
    pub(crate) fn publish(&self, uri: &str, version: Option<i64>, diagnostics: Value) {
        let mut params = json!({ "uri": uri, "diagnostics": diagnostics });
        if let Some(version) = version {
            params["version"] = json!(version);
        }
        self.notify("textDocument/publishDiagnostics", params);
    }

    /// Answer a request the handler deferred.
    pub(crate) fn respond(&self, id: &Value, result: Value) {
        let _ = self.outbound.send(json!({ "jsonrpc": "2.0", "id": id, "result": result }));
    }

    /// Send a raw message, valid or not.
    pub(crate) fn send_raw(&self, message: Value) {
        let _ = self.outbound.send(message);
    }

    /// Send a server → client request and wait for the client's response
    /// message (containing either `result` or `error`).
    pub(crate) async fn request(&self, method: &str, params: Value) -> Value {
        let id = json!(format!("srv-{}", self.next_id.fetch_add(1, Ordering::SeqCst)));
        self.request_with_id(id, method, params).await
    }

    pub(crate) async fn request_with_id(&self, id: Value, method: &str, params: Value) -> Value {
        let (tx, rx) = oneshot::channel();
        self.awaiting.lock().unwrap().insert(id.to_string(), tx);
        let _ = self
            .outbound
            .send(json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }));
        tokio::time::timeout(PATIENCE, rx)
            .await
            .unwrap_or_else(|_| panic!("client never answered {method}"))
            .expect("fake server stopped before the client answered")
    }

    /// Drop the connection abruptly.
    pub(crate) fn crash(&self) {
        self.kill.cancel();
    }

    /// Resolves once the server has stopped serving (crash, `exit`, or EOF).
    pub(crate) async fn stopped(&self) {
        tokio::time::timeout(PATIENCE, self.stopped.cancelled())
            .await
            .expect("fake server never stopped");
    }

    /// Every message received from the client so far, in order.
    pub(crate) fn received(&self) -> Vec<Value> {
        self.log.lock().unwrap().clone()
    }

    /// Methods of every request and notification received so far.
    pub(crate) fn methods(&self) -> Vec<String> {
        self.received()
            .iter()
            .filter_map(|message| message.get("method").and_then(Value::as_str).map(str::to_owned))
            .collect()
    }

    /// All received messages with `method`.
    pub(crate) fn all(&self, method: &str) -> Vec<Value> {
        self.received().into_iter().filter(|message| message["method"] == method).collect()
    }

    /// Wait for the first message with `method`.
    pub(crate) async fn wait_for(&self, method: &str) -> Value {
        self.wait_for_nth(method, 0).await
    }

    /// Wait for the `index`-th (zero-based) message with `method`.
    pub(crate) async fn wait_for_nth(&self, method: &str, index: usize) -> Value {
        let search = async {
            loop {
                let arrived = self.arrived.notified();
                tokio::pin!(arrived);
                arrived.as_mut().enable();
                if let Some(message) = self.all(method).into_iter().nth(index) {
                    return message;
                }
                arrived.await;
            }
        };
        tokio::time::timeout(PATIENCE, search)
            .await
            .unwrap_or_else(|_| panic!("never received {method} #{index}: {:?}", self.methods()))
    }
}

async fn serve(
    io: DuplexStream,
    mut outbound: mpsc::UnboundedReceiver<Value>,
    server: FakeServer,
    peer: Peer,
) {
    let _stopped = peer.stopped.clone().drop_guard();
    let (mut reader, mut writer) = tokio::io::split(io);
    loop {
        tokio::select! {
            biased;
            () = peer.kill.cancelled() => break,
            Some(message) = outbound.recv() => {
                let body = serde_json::to_vec(&message).unwrap();
                if write_frame(&mut writer, &body, LIMITS).await.is_err() {
                    break;
                }
            }
            frame = read_frame(&mut reader, LIMITS) => {
                let Ok(Some(body)) = frame else { break };
                let message: Value = serde_json::from_slice(&body).unwrap();
                peer.log.lock().unwrap().push(message.clone());
                peer.arrived.notify_waiters();
                if !dispatch(&server, &peer, &message) {
                    break;
                }
            }
        }
    }
}

/// Handle one client message. Returns `false` when the server should stop.
fn dispatch(server: &FakeServer, peer: &Peer, message: &Value) -> bool {
    let Some(method) = message.get("method").and_then(Value::as_str) else {
        // A response to one of our requests.
        if let Some(waiter) = peer.awaiting.lock().unwrap().remove(&message["id"].to_string()) {
            let _ = waiter.send(message.clone());
        }
        return true;
    };
    let params = message.get("params").cloned().unwrap_or(Value::Null);
    let handler = server.handlers.get(method);
    let Some(id) = message.get("id") else {
        if let Some(handler) = handler {
            if matches!(handler(&params, peer), Reply::Crash) {
                return false;
            }
        }
        return method != "exit";
    };
    let reply = match handler {
        Some(handler) => handler(&params, peer),
        None => match method {
            "initialize" => Reply::Result(json!({ "capabilities": server.capabilities })),
            "shutdown" => Reply::Result(Value::Null),
            _ => Reply::Error(-32601, "method not found"),
        },
    };
    match reply {
        Reply::Result(result) => peer.respond(id, result),
        Reply::Error(code, text) => peer.send_raw(json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": code, "message": text },
        })),
        Reply::Deferred => {}
        Reply::Crash => return false,
    }
    true
}

/// A resolver that "finds" exactly the commands it lists.
pub(crate) struct Installed(pub(crate) Vec<&'static str>);

impl CommandResolver for Installed {
    fn resolve(&self, command: &str) -> Option<PathBuf> {
        self.0.contains(&command).then(|| PathBuf::from("/fake/bin").join(command))
    }
}

/// One server start requested from a [`FakeLauncher`].
#[derive(Clone)]
pub(crate) struct Launch {
    pub(crate) id: String,
    pub(crate) root: PathBuf,
    pub(crate) program: PathBuf,
    pub(crate) peer: Peer,
}

type Factory = dyn Fn(&str, usize) -> Result<FakeServer, LspError> + Send + Sync;

/// Launches in-process fake servers instead of child processes.
///
/// The factory receives the server id and how many times that id has been
/// launched before, so tests can script "crash the first time, work the second".
pub(crate) struct FakeLauncher {
    factory: Box<Factory>,
    launches: Mutex<Vec<Launch>>,
}

impl FakeLauncher {
    pub(crate) fn new(
        factory: impl Fn(&str, usize) -> Result<FakeServer, LspError> + Send + Sync + 'static,
    ) -> Arc<Self> {
        Arc::new(Self { factory: Box::new(factory), launches: Mutex::default() })
    }

    pub(crate) fn launches(&self) -> Vec<Launch> {
        self.launches.lock().unwrap().clone()
    }

    /// How many times `id` was launched.
    pub(crate) fn count(&self, id: &str) -> usize {
        self.launches().iter().filter(|launch| launch.id == id).count()
    }

    /// Wait for `id` to be launched by a concurrently running task.
    pub(crate) async fn launched(&self, id: &str) -> Peer {
        let search = async {
            while self.count(id) == 0 {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
            self.peer(id)
        };
        tokio::time::timeout(PATIENCE, search)
            .await
            .unwrap_or_else(|_| panic!("{id} was never launched"))
    }

    /// The most recently launched instance of `id`.
    pub(crate) fn peer(&self, id: &str) -> Peer {
        self.launches()
            .into_iter()
            .rev()
            .find(|launch| launch.id == id)
            .unwrap_or_else(|| panic!("{id} was never launched"))
            .peer
    }
}

#[async_trait::async_trait]
impl ServerLauncher for FakeLauncher {
    async fn launch(
        &self,
        server: &ResolvedServer,
        root: &Path,
        options: &ClientOptions,
    ) -> Result<LspClient, LspError> {
        let id = server.definition.id.clone();
        let server_fake = (self.factory)(&id, self.count(&id))?;
        let (reader, writer, peer) = server_fake.start();
        self.launches.lock().unwrap().push(Launch {
            id,
            root: root.to_path_buf(),
            program: server.program.clone(),
            peer,
        });
        LspClient::connect(reader, writer, options.clone())
    }
}
