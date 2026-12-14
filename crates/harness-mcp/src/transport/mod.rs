//! Message transports. Each transport moves whole JSON-RPC messages between the client core and
//! one server through a pair of bounded channels, so the core never depends on how bytes travel.

mod events;
pub(crate) mod http;
pub(crate) mod sse;
pub(crate) mod stdio;

use std::{
    collections::VecDeque,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::Duration,
};

use serde_json::Value;
use tokio::{sync::mpsc, task::JoinHandle, time};
use tokio_util::sync::CancellationToken;

use crate::McpError;

/// What an outbound message is, so transports can treat lifecycle messages specially without
/// re-parsing them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FrameKind {
    Initialize,
    Initialized,
    Request,
    Notification,
    Response,
}

/// One serialized JSON-RPC message travelling to the server.
#[derive(Clone, Debug)]
pub(crate) struct Frame {
    pub bytes: Vec<u8>,
    pub kind: FrameKind,
    /// The request ID, for `Initialize` and `Request` frames.
    pub id: Option<u64>,
    /// Set on `notifications/cancelled`: the request the client has stopped waiting for.
    pub cancels: Option<u64>,
}

/// What a transport reports to the client core.
#[derive(Debug)]
pub(crate) enum Incoming {
    Message(Value),
    /// The server sent something that is not JSON. It is counted and skipped.
    Malformed(String),
    /// One request could not be delivered or answered; the connection itself is still usable.
    RequestFailed {
        id: u64,
        error: McpError,
    },
    /// The connection is gone. Nothing follows.
    Closed(McpError),
}

pub(crate) struct Transport {
    pub outbound: mpsc::Sender<Frame>,
    pub inbound: mpsc::Receiver<Incoming>,
    pub guard: TransportGuard,
}

/// Owns everything a transport runs in the background. Dropping it stops the tasks and kills a
/// spawned server process; [`shutdown`](Self::shutdown) does the same gracefully.
pub(crate) struct TransportGuard {
    cancel: CancellationToken,
    tasks: Vec<JoinHandle<()>>,
    process: Option<stdio::ServerProcess>,
    http: Option<Arc<http::HttpShared>>,
}

impl TransportGuard {
    pub(crate) fn new(cancel: CancellationToken, tasks: Vec<JoinHandle<()>>) -> Self {
        Self { cancel, tasks, process: None, http: None }
    }

    pub(crate) fn stderr(&self) -> Option<StderrBuffer> {
        self.process.as_ref().map(stdio::ServerProcess::stderr)
    }

    /// Stop the transport: stop writing (which closes a child's stdin), end an HTTP session,
    /// give a child process `grace` to exit before killing it, then stop the tasks.
    pub(crate) async fn shutdown(&mut self, grace: Duration) {
        self.cancel.cancel();
        if let Some(http) = self.http.take() {
            http.terminate(grace).await;
        }
        if let Some(mut process) = self.process.take() {
            process.stop(grace).await;
        }
        for task in self.tasks.drain(..) {
            task.abort();
            let _ = task.await;
        }
    }
}

impl Drop for TransportGuard {
    fn drop(&mut self) {
        self.cancel.cancel();
        for task in &self.tasks {
            task.abort();
        }
    }
}

/// A bounded ring buffer holding the most recent bytes a server wrote to stderr.
#[derive(Clone, Debug)]
pub(crate) struct StderrBuffer {
    ring: Arc<Mutex<Ring>>,
}

#[derive(Debug)]
struct Ring {
    bytes: VecDeque<u8>,
    capacity: usize,
}

impl StderrBuffer {
    pub(crate) fn new(capacity: usize) -> Self {
        Self { ring: Arc::new(Mutex::new(Ring { bytes: VecDeque::new(), capacity })) }
    }

    pub(crate) fn push(&self, chunk: &[u8]) {
        let mut ring = lock(&self.ring);
        let capacity = ring.capacity;
        let chunk = &chunk[chunk.len().saturating_sub(capacity)..];
        let overflow = (ring.bytes.len() + chunk.len()).saturating_sub(capacity);
        ring.bytes.drain(..overflow);
        ring.bytes.extend(chunk);
    }

    /// The last `max_bytes` of captured output, decoded lossily.
    pub(crate) fn tail(&self, max_bytes: usize) -> String {
        let ring = lock(&self.ring);
        let skip = ring.bytes.len().saturating_sub(max_bytes);
        let bytes: Vec<u8> = ring.bytes.iter().skip(skip).copied().collect();
        String::from_utf8_lossy(&bytes).into_owned()
    }
}

pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Wait for a task to finish on its own, aborting it if it does not within `limit`.
pub(crate) async fn finish_or_abort(mut task: JoinHandle<()>, limit: Duration) {
    if time::timeout(limit, &mut task).await.is_err() {
        task.abort();
        let _ = task.await;
    }
}

/// A short, single-line excerpt of untrusted bytes for diagnostics.
pub(crate) fn excerpt(bytes: &[u8]) -> String {
    const MAX: usize = 120;
    let text = String::from_utf8_lossy(&bytes[..bytes.len().min(MAX)]);
    let mut excerpt: String = text
        .chars()
        .map(|character| if character.is_control() { ' ' } else { character })
        .collect();
    if bytes.len() > MAX {
        excerpt.push('…');
    }
    excerpt
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stderr_buffer_keeps_only_the_most_recent_bytes() {
        let buffer = StderrBuffer::new(8);
        buffer.push(b"abc");
        assert_eq!(buffer.tail(usize::MAX), "abc");
        buffer.push(b"defgh");
        assert_eq!(buffer.tail(usize::MAX), "abcdefgh");
        buffer.push(b"ij");
        assert_eq!(buffer.tail(usize::MAX), "cdefghij");
        buffer.push(b"0123456789ABCDEF");
        assert_eq!(buffer.tail(usize::MAX), "89ABCDEF");
        assert_eq!(buffer.tail(3), "DEF");
        buffer.push(&[0xff, b'!']);
        assert_eq!(buffer.tail(2), "\u{fffd}!");
    }

    #[test]
    fn zero_capacity_stderr_buffer_stores_nothing() {
        let buffer = StderrBuffer::new(0);
        buffer.push(b"ignored");
        assert_eq!(buffer.tail(usize::MAX), "");
    }

    #[test]
    fn excerpts_are_bounded_and_single_line() {
        assert_eq!(excerpt(b"line one\nline two"), "line one line two");
        let long = excerpt(&[b'x'; 500]);
        assert_eq!(long.chars().count(), 121);
        assert!(long.ends_with('…'));
    }
}
