use std::{
    collections::{BTreeMap, BTreeSet},
    process::Stdio,
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicU64, Ordering},
    },
};

use serde::Deserialize;
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader, BufWriter},
    process::{Child, Command},
    sync::{broadcast, mpsc, oneshot},
    task::JoinHandle,
    time,
};
use tokio_util::sync::CancellationToken;

use crate::{
    CallToolResult, InitializeResult, McpConfig, McpError, McpTool, NamespacedTool,
    ServerNotification, namespaced_tool_specs, protocol::RpcErrorObject, tool::remote_name,
};

type PendingRequest = oneshot::Sender<Result<Value, McpError>>;

struct Shared {
    next_request_id: AtomicU64,
    pending: Mutex<BTreeMap<u64, PendingRequest>>,
    outbound: mpsc::Sender<Vec<u8>>,
    notifications: broadcast::Sender<ServerNotification>,
    closed: Mutex<Option<McpError>>,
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
    }
}

/// An initialized MCP client connected to one server.
///
/// Dropping the client aborts its transport tasks. Clients created with [`McpClient::spawn`]
/// also terminate their child process. Use [`McpClient::shutdown`] to wait for process cleanup.
pub struct McpClient {
    config: McpConfig,
    shared: Arc<Shared>,
    reader_task: JoinHandle<()>,
    writer_task: JoinHandle<()>,
    child: Option<Child>,
    initialization: Option<InitializeResult>,
}

impl McpClient {
    /// Spawn an MCP server and connect to its stdin/stdout.
    ///
    /// The command's stdin and stdout are always piped; stderr remains inherited so server
    /// diagnostics cannot corrupt JSON-RPC messages. The child is killed if initialization fails.
    pub async fn spawn(command: &mut Command, config: McpConfig) -> Result<Self, McpError> {
        config.validate()?;
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .kill_on_drop(true)
            .spawn()
            .map_err(|error| McpError::io("spawning MCP server", error))?;
        let stdin = child.stdin.take();
        let stdout = child.stdout.take();
        let (Some(stdin), Some(stdout)) = (stdin, stdout) else {
            let _ = child.kill().await;
            return Err(McpError::Protocol(
                "spawned MCP server did not provide piped stdin and stdout".into(),
            ));
        };
        Self::start(stdout, stdin, Some(child), config).await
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
        Self::start(reader, writer, None, config).await
    }

    async fn start<R, W>(
        reader: R,
        writer: W,
        child: Option<Child>,
        config: McpConfig,
    ) -> Result<Self, McpError>
    where
        R: AsyncRead + Unpin + Send + 'static,
        W: AsyncWrite + Unpin + Send + 'static,
    {
        let (outbound, outbound_rx) = mpsc::channel(config.outbound_queue_capacity);
        let (notifications, _) = broadcast::channel(config.notification_capacity);
        let shared = Arc::new(Shared {
            next_request_id: AtomicU64::new(1),
            pending: Mutex::new(BTreeMap::new()),
            outbound,
            notifications,
            closed: Mutex::new(None),
            max_message_bytes: config.max_message_bytes,
        });
        let writer_task = tokio::spawn(writer_loop(writer, outbound_rx, shared.clone()));
        let reader_task = tokio::spawn(reader_loop(reader, shared.clone()));
        let mut client =
            Self { config, shared, reader_task, writer_task, child, initialization: None };
        let initialization = client.initialize().await?;
        client.initialization = Some(initialization);
        Ok(client)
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
        let result = self.request("initialize", params, CancellationToken::new()).await?;
        let initialization: InitializeResult = serde_json::from_value(result)
            .map_err(|error| McpError::Protocol(format!("invalid initialize result: {error}")))?;
        if initialization.protocol_version != self.config.protocol_version {
            return Err(McpError::Protocol(format!(
                "server selected unsupported MCP protocol {:?}; client requested {:?}",
                initialization.protocol_version, self.config.protocol_version
            )));
        }
        self.notify("notifications/initialized", None).await?;
        Ok(initialization)
    }

    /// The server's initialization response, including capabilities and instructions.
    #[must_use]
    pub fn initialization(&self) -> &InitializeResult {
        self.initialization.as_ref().expect("client is initialized by its constructor")
    }

    #[must_use]
    pub fn supports_tools(&self) -> bool {
        self.initialization().capabilities.tools.is_some()
    }

    /// Subscribe to server notifications. Slow subscribers receive a lagged error rather than
    /// blocking JSON-RPC response processing.
    #[must_use]
    pub fn subscribe_notifications(&self) -> broadcast::Receiver<ServerNotification> {
        self.shared.notifications.subscribe()
    }

    /// List all tool pages, rejecting excessive, duplicate, or cyclic pagination.
    pub async fn list_tools(
        &self,
        cancellation: CancellationToken,
    ) -> Result<Vec<McpTool>, McpError> {
        let mut tools = Vec::new();
        let mut names = BTreeSet::new();
        let mut cursors = BTreeSet::new();
        let mut cursor = None;
        loop {
            let params = match &cursor {
                Some(cursor) => json!({ "cursor": cursor }),
                None => json!({}),
            };
            let result = self.request("tools/list", params, cancellation.clone()).await?;
            let page: ListToolsResult = serde_json::from_value(result).map_err(|error| {
                McpError::Protocol(format!("invalid tools/list result: {error}"))
            })?;
            if tools.len().saturating_add(page.tools.len()) > self.config.max_tools {
                return Err(McpError::Protocol(format!(
                    "tools/list exceeded the {}-tool limit",
                    self.config.max_tools
                )));
            }
            for tool in page.tools {
                if !names.insert(tool.name.clone()) {
                    return Err(McpError::Protocol(format!(
                        "tools/list returned duplicate tool {:?}",
                        tool.name
                    )));
                }
                tools.push(tool);
            }
            let Some(next_cursor) = page.next_cursor else { break };
            if !cursors.insert(next_cursor.clone()) {
                return Err(McpError::Protocol(format!(
                    "tools/list repeated pagination cursor {next_cursor:?}"
                )));
            }
            if cursors.len() >= self.config.max_list_pages {
                return Err(McpError::Protocol(format!(
                    "tools/list exceeded the {}-page limit",
                    self.config.max_list_pages
                )));
            }
            cursor = Some(next_cursor);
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
        if name.is_empty() {
            return Err(McpError::InvalidToolName("remote tool name cannot be empty".into()));
        }
        let result = self
            .request("tools/call", json!({ "name": name, "arguments": arguments }), cancellation)
            .await?;
        serde_json::from_value(result)
            .map_err(|error| McpError::Protocol(format!("invalid tools/call result: {error}")))
    }

    /// Call a previously namespaced tool, rejecting names owned by another server namespace.
    pub async fn call_namespaced_tool(
        &self,
        namespace: &str,
        name: &str,
        arguments: Value,
        cancellation: CancellationToken,
    ) -> Result<CallToolResult, McpError> {
        self.call_tool(remote_name(namespace, name)?, arguments, cancellation).await
    }

    /// Close the transport and, for spawned clients, terminate and reap the server process.
    pub async fn shutdown(mut self) -> Result<(), McpError> {
        self.shared.close(McpError::Closed("client shut down".into()));
        self.reader_task.abort();
        self.writer_task.abort();
        if let Some(mut child) = self.child.take() {
            child.kill().await.map_err(|error| McpError::io("stopping MCP server", error))?;
        }
        Ok(())
    }

    async fn request(
        &self,
        method: &str,
        params: Value,
        cancellation: CancellationToken,
    ) -> Result<Value, McpError> {
        if cancellation.is_cancelled() {
            return Err(McpError::Cancelled);
        }
        self.shared.check_open()?;
        let id = self.shared.next_request_id.fetch_add(1, Ordering::Relaxed);
        let frame = self.encode(json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        }))?;
        let (response, receiver) = oneshot::channel();
        lock(&self.shared.pending).insert(id, response);
        if let Err(error) = self.shared.check_open() {
            lock(&self.shared.pending).remove(&id);
            return Err(error);
        }

        let operation = async {
            self.shared.outbound.send(frame).await.map_err(|_| self.shared.closed_error())?;
            receiver.await.map_err(|_| self.shared.closed_error())?
        };
        tokio::pin!(operation);
        let outcome = tokio::select! {
            biased;
            () = cancellation.cancelled() => Err(McpError::Cancelled),
            () = time::sleep(self.config.request_timeout) => {
                Err(McpError::Timeout(self.config.request_timeout))
            }
            result = &mut operation => result,
        };
        if let Err(error @ (McpError::Cancelled | McpError::Timeout(_))) = &outcome {
            lock(&self.shared.pending).remove(&id);
            self.send_cancellation(id, error);
        }
        outcome
    }

    async fn notify(&self, method: &str, params: Option<Value>) -> Result<(), McpError> {
        self.shared.check_open()?;
        let mut message = json!({ "jsonrpc": "2.0", "method": method });
        if let Some(params) = params {
            message["params"] = params;
        }
        let frame = self.encode(message)?;
        time::timeout(self.config.request_timeout, self.shared.outbound.send(frame))
            .await
            .map_err(|_| McpError::Timeout(self.config.request_timeout))?
            .map_err(|_| self.shared.closed_error())
    }

    fn send_cancellation(&self, id: u64, outcome: &McpError) {
        let reason = match outcome {
            McpError::Cancelled => "client cancelled the request",
            McpError::Timeout(_) => "request timed out",
            _ => return,
        };
        match self.encode(json!({
            "jsonrpc": "2.0",
            "method": "notifications/cancelled",
            "params": { "requestId": id, "reason": reason }
        })) {
            Ok(frame) => {
                if let Err(error) = self.shared.outbound.try_send(frame) {
                    tracing::debug!(%error, request_id = id, "could not queue MCP cancellation");
                }
            }
            Err(error) => {
                tracing::debug!(%error, request_id = id, "could not encode MCP cancellation")
            }
        }
    }

    fn encode(&self, message: Value) -> Result<Vec<u8>, McpError> {
        let bytes = serde_json::to_vec(&message)
            .map_err(|error| McpError::Protocol(format!("could not encode JSON-RPC: {error}")))?;
        if bytes.len() > self.config.max_message_bytes {
            return Err(McpError::MessageTooLarge {
                size: bytes.len(),
                max: self.config.max_message_bytes,
            });
        }
        Ok(bytes)
    }
}

impl Drop for McpClient {
    fn drop(&mut self) {
        self.reader_task.abort();
        self.writer_task.abort();
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ListToolsResult {
    tools: Vec<McpTool>,
    #[serde(default)]
    next_cursor: Option<String>,
}

async fn writer_loop<W>(writer: W, mut outbound: mpsc::Receiver<Vec<u8>>, shared: Arc<Shared>)
where
    W: AsyncWrite + Unpin,
{
    let mut writer = BufWriter::new(writer);
    while let Some(frame) = outbound.recv().await {
        let result = async {
            writer.write_all(&frame).await?;
            writer.write_all(b"\n").await?;
            writer.flush().await
        }
        .await;
        if let Err(error) = result {
            shared.close(McpError::io("writing MCP message", error));
            return;
        }
    }
}

async fn reader_loop<R>(reader: R, shared: Arc<Shared>)
where
    R: AsyncRead + Unpin,
{
    let mut reader = BufReader::new(reader);
    loop {
        match read_frame(&mut reader, shared.max_message_bytes).await {
            Ok(Some(frame)) if frame.is_empty() => {}
            Ok(Some(frame)) => {
                if let Err(error) = handle_frame(&shared, &frame) {
                    shared.close(error);
                    return;
                }
            }
            Ok(None) => {
                shared.close(McpError::Closed("server closed its output stream".into()));
                return;
            }
            Err(error) => {
                shared.close(error);
                return;
            }
        }
    }
}

async fn read_frame<R>(reader: &mut R, max_bytes: usize) -> Result<Option<Vec<u8>>, McpError>
where
    R: AsyncBufReadExt + Unpin,
{
    let mut frame = Vec::new();
    loop {
        let available =
            reader.fill_buf().await.map_err(|error| McpError::io("reading MCP message", error))?;
        if available.is_empty() {
            if frame.is_empty() {
                return Ok(None);
            }
            return Err(McpError::Protocol("truncated JSON-RPC line at end of stream".into()));
        }
        if let Some(newline) = available.iter().position(|byte| *byte == b'\n') {
            let trailing_carriage_return = if newline > 0 {
                available[newline - 1] == b'\r'
            } else {
                frame.last() == Some(&b'\r')
            };
            let size = frame
                .len()
                .saturating_add(newline)
                .saturating_sub(usize::from(trailing_carriage_return));
            if size > max_bytes {
                return Err(McpError::MessageTooLarge { size, max: max_bytes });
            }
            frame.extend_from_slice(&available[..newline]);
            reader.consume(newline + 1);
            if frame.last() == Some(&b'\r') {
                frame.pop();
            }
            return Ok(Some(frame));
        }
        let size = frame.len().saturating_add(available.len());
        let pending_crlf = size == max_bytes.saturating_add(1) && available.last() == Some(&b'\r');
        if size > max_bytes && !pending_crlf {
            return Err(McpError::MessageTooLarge { size, max: max_bytes });
        }
        frame.extend_from_slice(available);
        let consumed = available.len();
        reader.consume(consumed);
    }
}

fn handle_frame(shared: &Arc<Shared>, frame: &[u8]) -> Result<(), McpError> {
    let message: Value = serde_json::from_slice(frame)
        .map_err(|error| McpError::Protocol(format!("invalid JSON-RPC message: {error}")))?;
    let object = message
        .as_object()
        .ok_or_else(|| McpError::Protocol("JSON-RPC message must be an object".into()))?;
    if object.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return Err(McpError::Protocol("JSON-RPC version must be \"2.0\"".into()));
    }
    if let Some(method) = object.get("method") {
        let method = method
            .as_str()
            .ok_or_else(|| McpError::Protocol("JSON-RPC method must be a string".into()))?;
        if let Some(id) = object.get("id") {
            handle_server_request(shared, id, method)
        } else {
            let notification = ServerNotification {
                method: method.into(),
                params: object.get("params").cloned().unwrap_or(Value::Null),
            };
            let _ = shared.notifications.send(notification);
            Ok(())
        }
    } else {
        handle_response(shared, object)
    }
}

fn handle_server_request(shared: &Arc<Shared>, id: &Value, method: &str) -> Result<(), McpError> {
    if !(id.is_u64() || id.is_i64() || id.is_string()) {
        return Err(McpError::Protocol("JSON-RPC request ID must be a string or number".into()));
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
    let frame = serde_json::to_vec(&response).map_err(|error| {
        McpError::Protocol(format!("could not encode JSON-RPC response: {error}"))
    })?;
    if frame.len() > shared.max_message_bytes {
        return Err(McpError::MessageTooLarge { size: frame.len(), max: shared.max_message_bytes });
    }
    shared.outbound.try_send(frame).map_err(|error| {
        McpError::Protocol(format!("could not queue response to server request: {error}"))
    })
}

fn handle_response(
    shared: &Arc<Shared>,
    object: &serde_json::Map<String, Value>,
) -> Result<(), McpError> {
    let id = object
        .get("id")
        .and_then(Value::as_u64)
        .ok_or_else(|| McpError::Protocol("response ID must be an unsigned integer".into()))?;
    let has_result = object.contains_key("result");
    let has_error = object.contains_key("error");
    if has_result == has_error {
        return Err(McpError::Protocol(
            "JSON-RPC response must contain exactly one of result or error".into(),
        ));
    }
    let result = if has_error {
        let error: RpcErrorObject = serde_json::from_value(object["error"].clone())
            .map_err(|error| McpError::Protocol(format!("invalid JSON-RPC error: {error}")))?;
        Err(McpError::Rpc { code: error.code, message: error.message, data: error.data })
    } else {
        Ok(object["result"].clone())
    };
    let Some(request) = lock(&shared.pending).remove(&id) else {
        tracing::debug!(request_id = id, "ignoring late or unknown JSON-RPC response");
        return Ok(());
    };
    let _ = request.send(result);
    Ok(())
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn frame_limit_excludes_crlf_and_handles_fragmentation() {
        let (mut writer, reader) = tokio::io::duplex(8);
        writer.write_all(b"{}\r\n").await.unwrap();
        let mut reader = BufReader::with_capacity(1, reader);
        assert_eq!(read_frame(&mut reader, 2).await.unwrap(), Some(b"{}".to_vec()));
    }
}
