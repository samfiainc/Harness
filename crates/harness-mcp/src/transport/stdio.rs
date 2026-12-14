//! Newline-delimited JSON-RPC over a byte stream pair, usually a child process's stdin/stdout.

use std::{process::Stdio, time::Duration};

use tokio::{
    io::{
        AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader, BufWriter,
    },
    process::{Child, Command},
    sync::mpsc,
    task::JoinHandle,
    time,
};
use tokio_util::sync::CancellationToken;

use super::{Frame, Incoming, StderrBuffer, Transport, TransportGuard, excerpt, finish_or_abort};
use crate::McpError;

/// How long to wait for the stderr reader to drain after the process has exited.
const STDERR_DRAIN: Duration = Duration::from_millis(250);

#[derive(Clone, Copy, Debug)]
pub(crate) struct StdioLimits {
    pub max_message_bytes: usize,
    pub outbound_capacity: usize,
    pub inbound_capacity: usize,
    pub max_stderr_bytes: usize,
}

/// A spawned server and the tail of what it wrote to stderr.
pub(crate) struct ServerProcess {
    child: Child,
    stderr: StderrBuffer,
    stderr_task: Option<JoinHandle<()>>,
}

impl ServerProcess {
    pub(crate) fn stderr(&self) -> StderrBuffer {
        self.stderr.clone()
    }

    /// Wait up to `grace` for the process to exit by itself (its stdin has been closed by now),
    /// then kill and reap it.
    pub(crate) async fn stop(&mut self, grace: Duration) {
        if time::timeout(grace, self.child.wait()).await.is_err() {
            if let Err(error) = self.child.kill().await {
                tracing::debug!(%error, "could not kill MCP server process");
            }
        }
        if let Some(task) = self.stderr_task.take() {
            finish_or_abort(task, STDERR_DRAIN).await;
        }
    }
}

/// Run a transport over an existing stream pair.
pub(crate) fn from_streams<R, W>(reader: R, writer: W, limits: StdioLimits) -> Transport
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let cancel = CancellationToken::new();
    let (outbound, outbound_rx) = mpsc::channel(limits.outbound_capacity);
    let (inbound_tx, inbound) = mpsc::channel(limits.inbound_capacity);
    let tasks = vec![
        tokio::spawn(write_loop(writer, outbound_rx, inbound_tx.clone(), cancel.clone())),
        tokio::spawn(read_loop(reader, inbound_tx, limits.max_message_bytes, cancel.clone())),
    ];
    Transport { outbound, inbound, guard: TransportGuard::new(cancel, tasks) }
}

/// Spawn `command` with piped stdio and run a transport over it.
///
/// stderr is captured into a bounded ring buffer instead of being inherited, so server
/// diagnostics neither corrupt the terminal UI nor get lost when startup fails. The child is
/// killed if the transport is dropped.
pub(crate) fn spawn(command: &mut Command, limits: StdioLimits) -> Result<Transport, McpError> {
    let program = command.as_std().get_program().to_string_lossy().into_owned();
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|error| McpError::Startup {
            reason: format!(
                "could not run {program:?}: {error}; check that the command is installed and on \
                 PATH"
            ),
            stderr: String::new(),
        })?;
    let (Some(stdin), Some(stdout), Some(stderr)) =
        (child.stdin.take(), child.stdout.take(), child.stderr.take())
    else {
        return Err(McpError::Startup {
            reason: format!("{program:?} did not provide piped stdin, stdout and stderr"),
            stderr: String::new(),
        });
    };
    let buffer = StderrBuffer::new(limits.max_stderr_bytes);
    let stderr_task = tokio::spawn(capture_stderr(stderr, buffer.clone()));
    let mut transport = from_streams(stdout, stdin, limits);
    transport.guard.process =
        Some(ServerProcess { child, stderr: buffer, stderr_task: Some(stderr_task) });
    Ok(transport)
}

async fn capture_stderr<R>(mut stderr: R, buffer: StderrBuffer)
where
    R: AsyncRead + Unpin,
{
    let mut chunk = [0_u8; 4096];
    loop {
        match stderr.read(&mut chunk).await {
            Ok(0) | Err(_) => return,
            Ok(read) => buffer.push(&chunk[..read]),
        }
    }
}

async fn write_loop<W>(
    writer: W,
    mut outbound: mpsc::Receiver<Frame>,
    inbound: mpsc::Sender<Incoming>,
    cancel: CancellationToken,
) where
    W: AsyncWrite + Unpin,
{
    let mut writer = BufWriter::new(writer);
    loop {
        let frame = tokio::select! {
            biased;
            () = cancel.cancelled() => break,
            frame = outbound.recv() => match frame {
                Some(frame) => frame,
                None => break,
            },
        };
        let result = async {
            writer.write_all(&frame.bytes).await?;
            writer.write_all(b"\n").await?;
            writer.flush().await
        }
        .await;
        if let Err(error) = result {
            let _ =
                inbound.send(Incoming::Closed(McpError::io("writing MCP message", error))).await;
            return;
        }
    }
    // Closing the write half is what tells a well-behaved stdio server to exit.
    let _ = writer.shutdown().await;
}

async fn read_loop<R>(
    reader: R,
    inbound: mpsc::Sender<Incoming>,
    max_message_bytes: usize,
    cancel: CancellationToken,
) where
    R: AsyncRead + Unpin,
{
    let mut reader = BufReader::new(reader);
    loop {
        let incoming = match read_frame(&mut reader, max_message_bytes).await {
            Ok(Some(frame)) if frame.iter().all(u8::is_ascii_whitespace) => continue,
            Ok(Some(frame)) => match serde_json::from_slice(&frame) {
                Ok(message) => Incoming::Message(message),
                Err(error) => Incoming::Malformed(format!("{error}: {}", excerpt(&frame))),
            },
            Ok(None) => {
                Incoming::Closed(McpError::Closed("server closed its output stream".into()))
            }
            Err(error) => Incoming::Closed(error),
        };
        let closed = matches!(incoming, Incoming::Closed(_));
        if inbound.send(incoming).await.is_err() || closed {
            // Nothing more will be read, so stop writing too. That closes the server's stdin,
            // which is how a stdio server learns it should exit.
            cancel.cancel();
            return;
        }
    }
}

/// Read one line without ever buffering more than `max_bytes` of it (plus a trailing `\r`).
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

    #[tokio::test]
    async fn a_line_without_end_is_rejected_once_it_exceeds_the_limit() {
        let (mut writer, reader) = tokio::io::duplex(64);
        let feeder = tokio::spawn(async move {
            // Never sends a newline; stops once the reader gives up and drops its end.
            while writer.write_all(&[b'x'; 32]).await.is_ok() {}
        });
        let mut reader = BufReader::with_capacity(16, reader);
        let error = read_frame(&mut reader, 100).await.unwrap_err();
        assert!(matches!(error, McpError::MessageTooLarge { max: 100, size } if size <= 116));
        drop(reader);
        feeder.await.unwrap();
    }

    #[tokio::test]
    async fn truncated_final_line_is_a_protocol_error() {
        let mut reader = BufReader::new(&b"{\"partial\":"[..]);
        assert!(matches!(read_frame(&mut reader, 100).await, Err(McpError::Protocol(_))));
        let mut empty = BufReader::new(&b""[..]);
        assert_eq!(read_frame(&mut empty, 100).await.unwrap(), None);
    }
}
