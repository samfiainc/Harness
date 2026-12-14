//! The legacy HTTP+SSE transport (MCP 2024-11-05).
//!
//! The client opens one long-lived event stream. The server's first event names the endpoint to
//! POST messages to; every server message, including responses, then arrives on the stream.

use futures::StreamExt;
use reqwest::header::{ACCEPT, CONTENT_TYPE};
use tokio::{sync::mpsc, time};
use tokio_util::sync::CancellationToken;

use super::{
    Frame, Incoming, Transport, TransportGuard,
    events::{EventStream, describe, sse_events},
    excerpt,
    http::{HttpOptions, build_client, http_error, parse_url},
};
use crate::McpError;

/// Open the event stream and wait for the server to announce its message endpoint.
pub(crate) async fn connect(options: HttpOptions) -> Result<Transport, McpError> {
    let client = build_client(&options.headers)?;
    let url = parse_url(&options.url)?;
    let handshake = async {
        let response = client
            .get(url.clone())
            .header(ACCEPT, "text/event-stream")
            .send()
            .await
            .map_err(|error| McpError::Transport(describe(error)))?;
        if !response.status().is_success() {
            return Err(http_error(response).await);
        }
        let mut events = sse_events(response, options.max_message_bytes);
        loop {
            match events.next().await {
                Some(Ok(event)) if event.event == "endpoint" => {
                    return Ok((resolve_endpoint(&url, &event.data)?, events));
                }
                Some(Ok(_)) => {}
                Some(Err(error)) => return Err(error),
                None => {
                    return Err(McpError::Closed(
                        "the event stream ended before the server announced its endpoint".into(),
                    ));
                }
            }
        }
    };
    let (endpoint, events) = time::timeout(options.request_timeout, handshake)
        .await
        .map_err(|_| McpError::Timeout(options.request_timeout))??;

    let cancel = CancellationToken::new();
    let (outbound, outbound_rx) = mpsc::channel(options.outbound_capacity);
    let (inbound_tx, inbound) = mpsc::channel(options.inbound_capacity);
    let tasks = vec![
        tokio::spawn(read_events(events, inbound_tx.clone())),
        tokio::spawn(post_frames(
            client,
            endpoint,
            outbound_rx,
            inbound_tx,
            cancel.clone(),
            options.request_timeout,
        )),
    ];
    Ok(Transport { outbound, inbound, guard: TransportGuard::new(cancel, tasks) })
}

/// Resolve the announced endpoint against the stream URL. It must stay on the same origin so a
/// compromised or misconfigured server cannot redirect requests (and their credentials) elsewhere.
fn resolve_endpoint(base: &reqwest::Url, announced: &str) -> Result<reqwest::Url, McpError> {
    let endpoint = base.join(announced.trim()).map_err(|error| {
        McpError::Protocol(format!("the server announced an invalid endpoint: {error}"))
    })?;
    if endpoint.origin() != base.origin() {
        return Err(McpError::Protocol(
            "the server announced a message endpoint on a different origin".into(),
        ));
    }
    Ok(endpoint)
}

async fn read_events(mut events: EventStream, inbound: mpsc::Sender<Incoming>) {
    loop {
        let incoming = match events.next().await {
            Some(Ok(event)) => {
                if event.data.is_empty() || !matches!(event.event.as_str(), "" | "message") {
                    continue;
                }
                match serde_json::from_str(&event.data) {
                    Ok(message) => Incoming::Message(message),
                    Err(error) => {
                        Incoming::Malformed(format!("{error}: {}", excerpt(event.data.as_bytes())))
                    }
                }
            }
            Some(Err(error)) => Incoming::Closed(error),
            None => Incoming::Closed(McpError::Closed("server closed the event stream".into())),
        };
        let closed = matches!(incoming, Incoming::Closed(_));
        if inbound.send(incoming).await.is_err() || closed {
            return;
        }
    }
}

async fn post_frames(
    client: reqwest::Client,
    endpoint: reqwest::Url,
    mut outbound: mpsc::Receiver<Frame>,
    inbound: mpsc::Sender<Incoming>,
    cancel: CancellationToken,
    request_timeout: std::time::Duration,
) {
    loop {
        let frame = tokio::select! {
            biased;
            () = cancel.cancelled() => return,
            frame = outbound.recv() => match frame {
                Some(frame) => frame,
                None => return,
            },
        };
        let delivery = async {
            let response = client
                .post(endpoint.clone())
                .header(CONTENT_TYPE, "application/json")
                .timeout(request_timeout)
                .body(frame.bytes)
                .send()
                .await
                .map_err(|error| McpError::Transport(describe(error)))?;
            if response.status().is_success() { Ok(()) } else { Err(http_error(response).await) }
        };
        if let Err(error) = delivery.await {
            match frame.id {
                Some(id) => {
                    if inbound.send(Incoming::RequestFailed { id, error }).await.is_err() {
                        return;
                    }
                }
                None => tracing::debug!(%error, kind = ?frame.kind, "MCP SSE delivery failed"),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn endpoints_resolve_relative_to_the_stream_and_stay_on_its_origin() {
        let base = reqwest::Url::parse("http://localhost:9000/mcp/sse?x=1").unwrap();
        let resolve = |announced: &str| resolve_endpoint(&base, announced);
        assert_eq!(
            resolve("/messages?sessionId=abc").unwrap().as_str(),
            "http://localhost:9000/messages?sessionId=abc"
        );
        assert_eq!(resolve("post\n").unwrap().as_str(), "http://localhost:9000/mcp/post");
        assert_eq!(
            resolve("http://localhost:9000/absolute").unwrap().as_str(),
            "http://localhost:9000/absolute"
        );
        for foreign in
            ["http://evil.test/messages", "https://localhost:9000/m", "http://localhost:9001/m"]
        {
            assert!(matches!(resolve(foreign), Err(McpError::Protocol(m)) if m.contains("origin")));
        }
    }
}
