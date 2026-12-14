//! Bounded server-sent-event decoding shared by the HTTP transports.

use std::{error::Error as _, pin::Pin};

use eventsource_stream::{Event, EventStreamError, Eventsource};
use futures::{Stream, StreamExt};

use crate::McpError;

pub(crate) type EventStream = Pin<Box<dyn Stream<Item = Result<Event, McpError>> + Send>>;

/// Decode a response body as server-sent events, failing instead of buffering once a single
/// event exceeds `max_event_bytes`.
pub(crate) fn sse_events(response: reqwest::Response, max_event_bytes: usize) -> EventStream {
    let mut guard = EventSizeGuard::new(max_event_bytes);
    let bytes = response.bytes_stream().map(move |chunk| match chunk {
        Ok(chunk) => guard.observe(&chunk).map(|()| chunk),
        Err(error) => Err(McpError::Transport(describe(error))),
    });
    Box::pin(bytes.eventsource().map(|event| {
        event.map_err(|error| match error {
            EventStreamError::Transport(error) => error,
            EventStreamError::Utf8(error) => {
                McpError::Protocol(format!("event stream is not valid UTF-8: {error}"))
            }
            EventStreamError::Parser(error) => {
                McpError::Protocol(format!("event stream is malformed: {error}"))
            }
        })
    }))
}

/// Tracks how many bytes have arrived since the last blank line, which is where the decoder
/// releases the event it has been accumulating.
struct EventSizeGuard {
    max: usize,
    current: usize,
    at_line_start: bool,
}

impl EventSizeGuard {
    fn new(max: usize) -> Self {
        Self { max, current: 0, at_line_start: true }
    }

    fn observe(&mut self, chunk: &[u8]) -> Result<(), McpError> {
        for byte in chunk {
            match byte {
                b'\n' if self.at_line_start => self.current = 0,
                b'\n' => {
                    self.current += 1;
                    self.at_line_start = true;
                }
                b'\r' => self.current += 1,
                _ => {
                    self.current += 1;
                    self.at_line_start = false;
                }
            }
            if self.current > self.max {
                return Err(McpError::MessageTooLarge { size: self.current, max: self.max });
            }
        }
        Ok(())
    }
}

/// Describe a request failure without the URL, which may carry credentials in its query.
pub(crate) fn describe(error: reqwest::Error) -> String {
    let error = error.without_url();
    let mut description = error.to_string();
    let mut source = error.source();
    while let Some(cause) = source {
        let cause_text = cause.to_string();
        if !description.contains(&cause_text) {
            description.push_str(": ");
            description.push_str(&cause_text);
        }
        source = cause.source();
    }
    description
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn size_guard_resets_at_event_boundaries() {
        let mut guard = EventSizeGuard::new(16);
        for _ in 0..100 {
            guard.observe(b"data: 12345\n\n").unwrap();
            guard.observe(b"data: 12345\r\n\r\n").unwrap();
        }
        // Boundaries split across chunks are still recognised.
        guard.observe(b"data: 1234\n").unwrap();
        guard.observe(b"\ndata: 1234\n").unwrap();
        guard.observe(b"\n").unwrap();
    }

    #[test]
    fn size_guard_rejects_an_oversized_event() {
        let mut guard = EventSizeGuard::new(16);
        guard.observe(b"data: 12345\n").unwrap();
        let error = guard.observe(b"data: 12345\n").unwrap_err();
        assert_eq!(error, McpError::MessageTooLarge { size: 17, max: 16 });

        let mut unterminated = EventSizeGuard::new(1024);
        let mut result = Ok(());
        for _ in 0..100 {
            result = unterminated.observe(&[b'x'; 64]);
            if result.is_err() {
                break;
            }
        }
        assert!(matches!(result, Err(McpError::MessageTooLarge { max: 1024, .. })));
    }
}
