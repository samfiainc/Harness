//! End-to-end checks that a resolved provider talks to the configured server
//! with the configured credentials.

use std::{collections::BTreeMap, net::SocketAddr};

use futures::StreamExt;
use harness_core::Message;
use harness_provider::{
    CompletionRequest, ProviderErrorKind, ProviderRegistry, RetryPolicy, StopReason, StreamEvent,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
    task::JoinHandle,
};
use tokio_util::sync::CancellationToken;

/// A key assembled at run time so no credential-shaped literal is stored.
fn fake_key(provider: &str) -> String {
    ["test", "key", "for", provider].join("-")
}

fn registry(vars: Vec<(&str, String)>) -> ProviderRegistry {
    let vars =
        vars.into_iter().map(|(name, value)| (name.to_owned(), value)).collect::<BTreeMap<_, _>>();
    ProviderRegistry::new(move |name| vars.get(name).cloned())
}

/// Reads one HTTP request, including its body, from `socket`.
async fn read_request(socket: &mut tokio::net::TcpStream) -> String {
    let mut request = Vec::new();
    let mut buffer = [0_u8; 4096];
    loop {
        let read = socket.read(&mut buffer).await.unwrap();
        assert!(read > 0, "client closed the connection mid-request");
        request.extend_from_slice(&buffer[..read]);
        let text = String::from_utf8_lossy(&request);
        if let Some((head, body)) = text.split_once("\r\n\r\n") {
            let length = head
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>())
                })
                .and_then(Result::ok)
                .unwrap_or(0);
            if body.len() >= length {
                return text.into_owned();
            }
        }
    }
}

/// Serves `responses` to successive connections and returns each request seen.
fn serve(responses: Vec<String>) -> (SocketAddr, JoinHandle<Vec<String>>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let address = listener.local_addr().unwrap();
    let listener = TcpListener::from_std(listener).unwrap();
    let task = tokio::spawn(async move {
        let mut requests = Vec::new();
        for response in responses {
            let (mut socket, _) = listener.accept().await.unwrap();
            requests.push(read_request(&mut socket).await);
            socket.write_all(response.as_bytes()).await.unwrap();
            socket.shutdown().await.unwrap();
        }
        requests
    });
    (address, task)
}

fn sse_response(events: &[&str]) -> String {
    let body = events.iter().map(|event| format!("data: {event}\n\n")).collect::<String>();
    format!(
        "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    )
}

fn error_response(status: &str, body: &str) -> String {
    format!(
        "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    )
}

const OPENAI_ANSWER: [&str; 3] = [
    r#"{"choices":[{"delta":{"content":"pong"},"finish_reason":null}]}"#,
    r#"{"choices":[{"delta":{},"finish_reason":"stop"}]}"#,
    "[DONE]",
];

const ANTHROPIC_ANSWER: [&str; 4] = [
    r#"{"type":"message_start","message":{"usage":{"input_tokens":3}}}"#,
    r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"pong"}}"#,
    r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":1}}"#,
    r#"{"type":"message_stop"}"#,
];

fn text(events: &[StreamEvent]) -> String {
    events
        .iter()
        .filter_map(|event| match event {
            StreamEvent::TextDelta(text) => Some(text.as_str()),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn openai_compatible_preset_sends_the_key_and_model_to_its_base_url() {
    let (address, server) = serve(vec![sse_response(&OPENAI_ANSWER)]);
    let key = fake_key("groq");
    let registry = registry(vec![
        ("GROQ_API_KEY", key.clone()),
        ("GROQ_BASE_URL", format!("http://{address}/openai/v1/")),
    ]);

    let (provider, model) = registry.resolve("groq/llama-3.3-70b").unwrap().into_parts();
    let request = CompletionRequest::new(model.as_str(), vec![Message::user("ping")]);
    let events = provider
        .complete(request, CancellationToken::new())
        .await
        .unwrap()
        .collect::<Vec<_>>()
        .await
        .into_iter()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();

    assert_eq!(text(&events), "pong");
    assert_eq!(events.last(), Some(&StreamEvent::Done(StopReason::EndTurn)));
    let requests = server.await.unwrap();
    let request = requests[0].to_ascii_lowercase();
    assert!(request.starts_with("post /openai/v1/chat/completions "), "{request}");
    assert!(request.contains(&format!("authorization: bearer {key}\r\n")), "{request}");
    assert!(requests[0].contains(r#""model":"llama-3.3-70b""#), "{}", requests[0]);
    // Compatible servers get the widely supported field name.
    assert!(requests[0].contains(r#""max_tokens":"#), "{}", requests[0]);
}

#[tokio::test]
async fn keyless_openai_compatible_server_gets_no_authorization_header() {
    let (address, server) = serve(vec![sse_response(&OPENAI_ANSWER)]);
    let registry = registry(vec![("OPENAI_COMPATIBLE_BASE_URL", format!("http://{address}/v1"))]);

    let (provider, model) =
        registry.resolve("openai-compatible/org/local-model").unwrap().into_parts();
    let request = CompletionRequest::new(model.as_str(), vec![Message::user("ping")]);
    let events = provider.complete(request, CancellationToken::new()).await.unwrap();
    assert_eq!(events.collect::<Vec<_>>().await.len(), 2);

    let requests = server.await.unwrap();
    assert!(!requests[0].to_ascii_lowercase().contains("authorization:"), "{}", requests[0]);
    assert!(requests[0].contains(r#""model":"org/local-model""#), "{}", requests[0]);
}

#[tokio::test]
async fn anthropic_requests_carry_the_key_and_cache_breakpoints() {
    let (address, server) = serve(vec![sse_response(&ANTHROPIC_ANSWER)]);
    let key = fake_key("anthropic");
    let registry = registry(vec![
        ("ANTHROPIC_API_KEY", key.clone()),
        ("ANTHROPIC_BASE_URL", format!("http://{address}")),
    ]);

    // A bare catalog name is enough to find the provider.
    let resolved = registry.resolve("claude-sonnet-5-5").unwrap();
    assert_eq!(resolved.provider_name, "anthropic");
    let request = CompletionRequest::new(
        resolved.model.as_str(),
        vec![Message::system("You are terse."), Message::user("ping")],
    );
    let events = resolved
        .provider
        .complete(request, CancellationToken::new())
        .await
        .unwrap()
        .collect::<Vec<_>>()
        .await
        .into_iter()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();

    assert_eq!(text(&events), "pong");
    let requests = server.await.unwrap();
    let lowered = requests[0].to_ascii_lowercase();
    assert!(lowered.starts_with("post /v1/messages "), "{lowered}");
    assert!(lowered.contains(&format!("x-api-key: {key}\r\n")), "{lowered}");
    assert!(requests[0].contains(r#""model":"claude-sonnet-5-5""#), "{}", requests[0]);
    assert_eq!(requests[0].matches(r#""cache_control":{"type":"ephemeral"}"#).count(), 2);
}

#[tokio::test]
async fn resolved_providers_retry_an_overloaded_response() {
    let overloaded = error_response(
        "529 Overloaded",
        r#"{"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}"#,
    );
    let (address, server) = serve(vec![overloaded, sse_response(&ANTHROPIC_ANSWER)]);
    let policy = RetryPolicy::new(
        2,
        std::time::Duration::from_millis(1),
        std::time::Duration::from_millis(1),
        None,
    );
    let registry = registry(vec![
        ("ANTHROPIC_API_KEY", fake_key("anthropic")),
        ("ANTHROPIC_BASE_URL", format!("http://{address}")),
    ])
    .with_retry_policy(Some(policy));

    let (provider, model) = registry.resolve("anthropic/claude-opus-5-5").unwrap().into_parts();
    let request = CompletionRequest::new(model.as_str(), vec![Message::user("ping")]);
    let events = provider
        .complete(request, CancellationToken::new())
        .await
        .unwrap()
        .collect::<Vec<_>>()
        .await
        .into_iter()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();

    assert_eq!(text(&events), "pong");
    assert_eq!(server.await.unwrap().len(), 2);
}

#[tokio::test]
async fn fallback_chain_moves_to_the_next_provider_with_its_own_model() {
    let unavailable = error_response("503 Service Unavailable", r#"{"error":{"message":"down"}}"#);
    let (primary_address, primary) = serve(vec![unavailable]);
    let (backup_address, backup) = serve(vec![sse_response(&ANTHROPIC_ANSWER)]);
    let registry = registry(vec![
        ("OPENAI_API_KEY", fake_key("openai")),
        ("OPENAI_BASE_URL", format!("http://{primary_address}/v1")),
        ("ANTHROPIC_API_KEY", fake_key("anthropic")),
        ("ANTHROPIC_BASE_URL", format!("http://{backup_address}")),
    ])
    .with_retry_policy(None);

    let resolved = registry
        .resolve_with_fallbacks(&["openai/gpt-5.4", "anthropic/claude-sonnet-5-5"])
        .unwrap();
    let request = CompletionRequest::new(resolved.model.as_str(), vec![Message::user("ping")]);
    let events = resolved
        .provider
        .complete(request, CancellationToken::new())
        .await
        .unwrap()
        .collect::<Vec<_>>()
        .await
        .into_iter()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();

    assert_eq!(text(&events), "pong");
    assert!(primary.await.unwrap()[0].contains(r#""model":"gpt-5.4""#));
    assert!(backup.await.unwrap()[0].contains(r#""model":"claude-sonnet-5-5""#));
}

#[tokio::test]
async fn authentication_failure_is_not_retried() {
    let unauthorized = error_response(
        "401 Unauthorized",
        r#"{"type":"error","error":{"type":"authentication_error","message":"invalid x-api-key"}}"#,
    );
    let (address, server) = serve(vec![unauthorized]);
    let registry = registry(vec![
        ("ANTHROPIC_API_KEY", fake_key("anthropic")),
        ("ANTHROPIC_BASE_URL", format!("http://{address}")),
    ]);

    let (provider, model) = registry.resolve("anthropic/claude-opus-5-5").unwrap().into_parts();
    let request = CompletionRequest::new(model.as_str(), vec![Message::user("ping")]);
    let error = match provider.complete(request, CancellationToken::new()).await {
        Err(error) => error,
        Ok(_) => panic!("an unauthorized request must not produce a stream"),
    };

    assert_eq!(error.kind, ProviderErrorKind::Authentication);
    assert!(error.message.contains("invalid x-api-key"), "{error}");
    // Exactly one request reached the server.
    assert_eq!(server.await.unwrap().len(), 1);
}
