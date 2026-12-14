use std::net::SocketAddr;

use futures::StreamExt;
use harness_core::{ToolCall, Usage};
use harness_provider::{
    AnthropicProvider, CompletionRequest, ModelProvider, OpenAiProvider, ProviderError,
    ProviderErrorKind, ProviderStream, StopReason, StreamEvent,
};
use secrecy::SecretString;
use serde_json::{Map, Value, json};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
    task::JoinHandle,
};
use tokio_util::sync::CancellationToken;

const TEXT: &str = "Hello, 世界 🌍 — Ελληνικά\n";
const REASONING: &str = "Compare δ and 😀 before calling the tools.";
const USAGE: Usage =
    Usage { input_tokens: 11, output_tokens: 7, cache_read_tokens: 3, cache_write_tokens: 0 };

#[derive(Clone, Copy)]
enum ProviderKind {
    OpenAi,
    Anthropic,
}

impl ProviderKind {
    async fn stream(
        self,
        address: SocketAddr,
        cancellation: CancellationToken,
    ) -> Result<ProviderStream, ProviderError> {
        let base_url = format!("http://{address}");
        let request = CompletionRequest::new("test-model", vec![]);
        match self {
            Self::OpenAi => {
                OpenAiProvider::new(SecretString::from("secret"), base_url)?
                    .complete(request, cancellation)
                    .await
            }
            Self::Anthropic => {
                AnthropicProvider::new(SecretString::from("secret"), base_url)?
                    .complete(request, cancellation)
                    .await
            }
        }
    }

    fn request_path(self) -> &'static str {
        match self {
            Self::OpenAi => "POST /chat/completions",
            Self::Anthropic => "POST /v1/messages",
        }
    }
}

struct TestServer {
    address: SocketAddr,
    task: JoinHandle<()>,
}

impl TestServer {
    async fn finish(self) {
        self.task.await.unwrap();
    }
}

struct DeterministicRng(u64);

impl DeterministicRng {
    fn new(seed: u64) -> Self {
        Self(seed)
    }

    fn next(&mut self) -> u64 {
        self.0 =
            self.0.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
        self.0
    }

    fn range(&mut self, minimum: usize, maximum: usize) -> usize {
        minimum + (self.next() as usize % (maximum - minimum + 1))
    }
}

struct FixtureCall {
    index: usize,
    id: String,
    name: String,
    arguments: Value,
    argument_text: String,
}

impl FixtureCall {
    fn expected(&self) -> ToolCall {
        ToolCall {
            id: self.id.clone().into(),
            name: self.name.clone(),
            arguments: self.arguments.clone(),
        }
    }
}

struct CallFragments {
    index: usize,
    ids: Vec<String>,
    names: Vec<String>,
    arguments: Vec<String>,
}

fn fixture_calls() -> Vec<FixtureCall> {
    [
        (
            4,
            "call-β-高",
            "read_文件",
            json!({
                "path": "src/δ/😀.rs",
                "note": "雪\n\"quoted\"",
                "nested": { "ok": true },
                "items": [1, null, "Å"]
            }),
        ),
        (1, "call-🦀-低", "search_δοκιμή", json!({ "query": "naïve 猫", "mode": "fast" })),
    ]
    .into_iter()
    .map(|(index, id, name, arguments)| FixtureCall {
        index,
        id: id.into(),
        name: name.into(),
        argument_text: arguments.to_string(),
        arguments,
    })
    .collect()
}

fn fragment_text(text: &str, rng: &mut DeterministicRng) -> Vec<String> {
    let boundaries =
        text.char_indices().map(|(index, _)| index).chain([text.len()]).collect::<Vec<_>>();
    let mut fragments = Vec::new();
    let mut current = 0;
    while current + 1 < boundaries.len() {
        let remaining = boundaries.len() - current - 1;
        let width = rng.range(1, remaining.min(4));
        fragments.push(text[boundaries[current]..boundaries[current + width]].to_owned());
        current += width;
    }
    fragments
}

fn fragment_calls(calls: &[FixtureCall], rng: &mut DeterministicRng) -> Vec<CallFragments> {
    calls
        .iter()
        .map(|call| CallFragments {
            index: call.index,
            ids: fragment_text(&call.id, rng),
            names: fragment_text(&call.name, rng),
            arguments: fragment_text(&call.argument_text, rng),
        })
        .collect()
}

fn sse(value: Value) -> String {
    format!("data: {value}\n\n")
}

fn openai_body(seed: u64) -> String {
    let mut rng = DeterministicRng::new(seed ^ 0x4f50_454e_4149);
    let calls = fixture_calls();
    let fragments = fragment_calls(&calls, &mut rng);
    let mut body = String::new();

    for text in fragment_text(TEXT, &mut rng) {
        body.push_str(&sse(json!({
            "choices": [{ "delta": { "content": text }, "finish_reason": null }]
        })));
    }
    for reasoning in fragment_text(REASONING, &mut rng) {
        body.push_str(&sse(json!({
            "choices": [{ "delta": { "reasoning_content": reasoning }, "finish_reason": null }]
        })));
    }

    let steps = fragments
        .iter()
        .map(|call| call.ids.len().max(call.names.len()).max(call.arguments.len()))
        .max()
        .unwrap();
    for step in 0..steps {
        let deltas = fragments
            .iter()
            .filter_map(|call| {
                let id = call.ids.get(step);
                let name = call.names.get(step);
                let arguments = call.arguments.get(step);
                if id.is_none() && name.is_none() && arguments.is_none() {
                    return None;
                }
                let mut delta = json!({ "index": call.index });
                if let Some(id) = id {
                    delta["id"] = json!(id);
                }
                let mut function = Map::new();
                if let Some(name) = name {
                    function.insert("name".into(), json!(name));
                }
                if let Some(arguments) = arguments {
                    function.insert("arguments".into(), json!(arguments));
                }
                delta["function"] = Value::Object(function);
                Some(delta)
            })
            .collect::<Vec<_>>();
        if !deltas.is_empty() {
            body.push_str(&sse(json!({
                "choices": [{ "delta": { "tool_calls": deltas }, "finish_reason": null }]
            })));
        }
    }
    body.push_str(&sse(json!({
        "choices": [{ "delta": {}, "finish_reason": "tool_calls" }]
    })));
    body.push_str(&sse(json!({
        "choices": [],
        "usage": {
            "prompt_tokens": USAGE.input_tokens,
            "completion_tokens": USAGE.output_tokens,
            "prompt_tokens_details": { "cached_tokens": USAGE.cache_read_tokens }
        }
    })));
    body.push_str("data: [DONE]\n\n");
    body
}

fn anthropic_body(seed: u64) -> String {
    let mut rng = DeterministicRng::new(seed ^ 0x414e_5448_524f_5049);
    let calls = fixture_calls();
    let fragments = fragment_calls(&calls, &mut rng);
    let mut body = sse(json!({
        "type": "message_start",
        "message": {
            "usage": {
                "input_tokens": USAGE.input_tokens,
                "cache_read_input_tokens": USAGE.cache_read_tokens
            }
        }
    }));

    for text in fragment_text(TEXT, &mut rng) {
        body.push_str(&sse(json!({
            "type": "content_block_delta",
            "index": 99,
            "delta": { "type": "text_delta", "text": text }
        })));
    }
    for reasoning in fragment_text(REASONING, &mut rng) {
        body.push_str(&sse(json!({
            "type": "content_block_delta",
            "index": 99,
            "delta": { "type": "thinking_delta", "thinking": reasoning }
        })));
    }
    for call in &calls {
        body.push_str(&sse(json!({
            "type": "content_block_start",
            "index": call.index,
            "content_block": { "type": "tool_use", "id": call.id, "name": call.name }
        })));
    }

    let steps = fragments.iter().map(|call| call.arguments.len()).max().unwrap();
    for step in 0..steps {
        for call in &fragments {
            if let Some(arguments) = call.arguments.get(step) {
                body.push_str(&sse(json!({
                    "type": "content_block_delta",
                    "index": call.index,
                    "delta": { "type": "input_json_delta", "partial_json": arguments }
                })));
            }
        }
    }
    for call in &calls {
        body.push_str(&sse(json!({ "type": "content_block_stop", "index": call.index })));
    }
    body.push_str(&sse(json!({
        "type": "message_delta",
        "delta": { "stop_reason": "tool_use" },
        "usage": { "output_tokens": USAGE.output_tokens }
    })));
    body.push_str(&sse(json!({ "type": "message_stop" })));
    body
}

fn spawn_server(kind: ProviderKind, body: String, seed: u64) -> TestServer {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let address = listener.local_addr().unwrap();
    let listener = TcpListener::from_std(listener).unwrap();
    let task = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut request = [0_u8; 8192];
        let read = socket.read(&mut request).await.unwrap();
        assert!(String::from_utf8_lossy(&request[..read]).contains(kind.request_path()));

        let header = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
            body.len()
        );
        socket.write_all(header.as_bytes()).await.unwrap();

        let bytes = body.as_bytes();
        let mut rng = DeterministicRng::new(seed ^ 0x5353_455f_4259_5445);
        let mut offset = 0;
        while offset < bytes.len() {
            let width = rng.range(1, 23).min(bytes.len() - offset);
            socket.write_all(&bytes[offset..offset + width]).await.unwrap();
            offset += width;
            tokio::task::yield_now().await;
        }
    });
    TestServer { address, task }
}

async fn collect_fragmented(
    kind: ProviderKind,
    body: String,
    seed: u64,
) -> Vec<Result<StreamEvent, ProviderError>> {
    let server = spawn_server(kind, body, seed);
    let stream = kind.stream(server.address, CancellationToken::new()).await.unwrap();
    let events = stream.collect::<Vec<_>>().await;
    server.finish().await;
    events
}

fn assert_success(events: Vec<StreamEvent>, expected_calls: Vec<ToolCall>, seed: u64) {
    let text = events
        .iter()
        .filter_map(|event| match event {
            StreamEvent::TextDelta(text) => Some(text.as_str()),
            _ => None,
        })
        .collect::<String>();
    let reasoning = events
        .iter()
        .filter_map(|event| match event {
            StreamEvent::ReasoningDelta(reasoning) => Some(reasoning.as_str()),
            _ => None,
        })
        .collect::<String>();
    let calls = events
        .iter()
        .filter_map(|event| match event {
            StreamEvent::ToolCall(call) => Some(call.clone()),
            _ => None,
        })
        .collect::<Vec<_>>();
    let usage = events
        .iter()
        .filter_map(|event| match event {
            StreamEvent::Usage(usage) => Some(usage),
            _ => None,
        })
        .collect::<Vec<_>>();

    assert_eq!(text, TEXT, "text mismatch for seed {seed}");
    assert_eq!(reasoning, REASONING, "reasoning mismatch for seed {seed}");
    assert_eq!(calls, expected_calls, "tool calls mismatch for seed {seed}");
    assert_eq!(usage, [&USAGE], "usage mismatch for seed {seed}");
    assert_eq!(events.last(), Some(&StreamEvent::Done(StopReason::ToolUse)), "seed {seed}");
}

#[tokio::test]
async fn openai_assembly_is_invariant_under_fragmentation_and_interleaving() {
    for seed in 1..=16 {
        let calls = fixture_calls();
        let mut ordered_calls = calls.iter().collect::<Vec<_>>();
        ordered_calls.sort_by_key(|call| call.index);
        let expected_calls =
            ordered_calls.into_iter().map(FixtureCall::expected).collect::<Vec<_>>();

        let events = collect_fragmented(ProviderKind::OpenAi, openai_body(seed), seed).await;
        let events = events
            .into_iter()
            .collect::<Result<Vec<_>, _>>()
            .unwrap_or_else(|error| panic!("OpenAI seed {seed} failed: {error}"));
        assert_success(events, expected_calls, seed);
    }
}

#[tokio::test]
async fn anthropic_assembly_is_invariant_under_fragmentation_and_interleaving() {
    for seed in 1..=16 {
        let calls = fixture_calls();
        let expected_calls = calls.iter().map(FixtureCall::expected).collect::<Vec<_>>();

        let events = collect_fragmented(ProviderKind::Anthropic, anthropic_body(seed), seed).await;
        let events = events
            .into_iter()
            .collect::<Result<Vec<_>, _>>()
            .unwrap_or_else(|error| panic!("Anthropic seed {seed} failed: {error}"));
        assert_success(events, expected_calls, seed);
    }
}

fn argument_error_body(kind: ProviderKind, arguments: &str, close_call: bool) -> String {
    match kind {
        ProviderKind::OpenAi => {
            let mut body = sse(json!({
                "choices": [{
                    "delta": {
                        "tool_calls": [{
                            "index": 0,
                            "id": "call-1",
                            "function": { "name": "read_file", "arguments": arguments }
                        }]
                    },
                    "finish_reason": null
                }]
            }));
            body.push_str(&sse(json!({
                "choices": [{ "delta": {}, "finish_reason": "tool_calls" }]
            })));
            body.push_str("data: [DONE]\n\n");
            body
        }
        ProviderKind::Anthropic => {
            let mut body = sse(json!({
                "type": "content_block_start",
                "index": 0,
                "content_block": { "type": "tool_use", "id": "call-1", "name": "read_file" }
            }));
            body.push_str(&sse(json!({
                "type": "content_block_delta",
                "index": 0,
                "delta": { "type": "input_json_delta", "partial_json": arguments }
            })));
            if close_call {
                body.push_str(&sse(json!({ "type": "content_block_stop", "index": 0 })));
            }
            body.push_str(&sse(json!({ "type": "message_stop" })));
            body
        }
    }
}

fn assert_invalid_tool_call(events: Vec<Result<StreamEvent, ProviderError>>, context: &str) {
    let events = events.into_iter().collect::<Result<Vec<_>, _>>().unwrap();
    let calls = events
        .iter()
        .filter_map(|event| match event {
            StreamEvent::ToolCall(call) => Some(call),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(calls.len(), 1, "{context}: {events:?}");
    assert_eq!(calls[0].name, "read_file", "{context}");
    assert!(
        harness_provider::invalid_tool_arguments(&calls[0].arguments).is_some(),
        "{context}: arguments were not marked invalid: {}",
        calls[0].arguments
    );
    assert!(matches!(events.last(), Some(StreamEvent::Done(_))), "{context}: {events:?}");
}

#[tokio::test]
async fn malformed_and_truncated_tool_arguments_surface_as_invalid_tool_calls() {
    for (seed, arguments) in [(17, r#"{"path":]"#), (18, r#"{"path":"雪"#)] {
        let kind = ProviderKind::Anthropic;
        let events =
            collect_fragmented(kind, argument_error_body(kind, arguments, true), seed).await;
        assert_invalid_tool_call(events, &format!("anthropic seed {seed}"));

        let kind = ProviderKind::OpenAi;
        let events =
            collect_fragmented(kind, argument_error_body(kind, arguments, true), seed).await;
        assert_eq!(events.len(), 1, "unexpected events for seed {seed}: {events:?}");
        let error = events.into_iter().next().unwrap().unwrap_err();
        assert_eq!(error.kind, ProviderErrorKind::Protocol);
    }

    // A tool block the server never closed is still handed back to the model.
    let events = collect_fragmented(
        ProviderKind::Anthropic,
        argument_error_body(ProviderKind::Anthropic, r#"{"path":"雪"#, false),
        19,
    )
    .await;
    assert_invalid_tool_call(events, "anthropic unclosed block");
}

fn spawn_cancellation_server(kind: ProviderKind) -> TestServer {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let address = listener.local_addr().unwrap();
    let listener = TcpListener::from_std(listener).unwrap();
    let task = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut request = [0_u8; 8192];
        let read = socket.read(&mut request).await.unwrap();
        assert!(String::from_utf8_lossy(&request[..read]).contains(kind.request_path()));

        let first_block = match kind {
            ProviderKind::OpenAi => sse(json!({
                "choices": [{
                    "delta": {
                        "tool_calls": [{
                            "index": 0,
                            "id": "call-1",
                            "function": { "name": "read_file", "arguments": "{" }
                        }]
                    },
                    "finish_reason": null
                }]
            })),
            ProviderKind::Anthropic => {
                let mut body = sse(json!({
                    "type": "content_block_start",
                    "index": 0,
                    "content_block": {
                        "type": "tool_use",
                        "id": "call-1",
                        "name": "read_file"
                    }
                }));
                body.push_str(&sse(json!({
                    "type": "content_block_delta",
                    "index": 0,
                    "delta": { "type": "input_json_delta", "partial_json": "{" }
                })));
                body
            }
        };
        let text = match kind {
            ProviderKind::OpenAi => sse(json!({
                "choices": [{ "delta": { "content": "before" }, "finish_reason": null }]
            })),
            ProviderKind::Anthropic => sse(json!({
                "type": "content_block_delta",
                "index": 1,
                "delta": { "type": "text_delta", "text": "before" }
            })),
        };
        let response = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n{first_block}{text}"
        );
        socket.write_all(response.as_bytes()).await.unwrap();

        // Keep the response unfinished until the client drops it after cancellation.
        let _ = socket.read(&mut [0_u8; 1]).await;
    });
    TestServer { address, task }
}

#[tokio::test]
async fn cancellation_wins_over_finalizing_an_incomplete_tool_call() {
    for kind in [ProviderKind::OpenAi, ProviderKind::Anthropic] {
        let server = spawn_cancellation_server(kind);
        let cancellation = CancellationToken::new();
        let mut stream = kind.stream(server.address, cancellation.clone()).await.unwrap();

        assert_eq!(stream.next().await.unwrap().unwrap(), StreamEvent::TextDelta("before".into()));
        cancellation.cancel();
        assert_eq!(stream.next().await.unwrap().unwrap_err(), ProviderError::cancelled());
        assert!(stream.next().await.is_none());
        drop(stream);
        server.finish().await;
    }
}
