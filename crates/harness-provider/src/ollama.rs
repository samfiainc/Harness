use std::time::Duration;

use async_trait::async_trait;
use futures::StreamExt;
use harness_core::{ContentPart, Message, Role, ToolCall, ToolSpec, Usage};
use reqwest::{Client, StatusCode, header};
use serde_json::{Map, Value, json};
use tokio_util::sync::CancellationToken;

use crate::{
    CompletionRequest, ModelProvider, ProviderError, ProviderErrorKind, ProviderStream, StopReason,
    StreamEvent,
};

const DEFAULT_BASE_URL: &str = "http://127.0.0.1:11434";
const MAX_NDJSON_LINE_BYTES: usize = 16 * 1024 * 1024;

/// A provider for an Ollama server's native streaming chat API.
pub struct OllamaProvider {
    client: Client,
    base_url: String,
}

impl OllamaProvider {
    pub fn new(base_url: impl Into<String>) -> Result<Self, ProviderError> {
        let client = Client::builder()
            .connect_timeout(Duration::from_secs(15))
            .user_agent(concat!("harness/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|error| ProviderError::new(ProviderErrorKind::Network, error.to_string()))?;
        let base_url = base_url.into();
        let base_url = base_url.trim().trim_end_matches('/').to_owned();
        if base_url.is_empty() {
            return Err(ProviderError::new(
                ProviderErrorKind::InvalidRequest,
                "Ollama base URL must not be empty",
            ));
        }
        Ok(Self { client, base_url })
    }

    pub fn from_env() -> Result<Self, ProviderError> {
        let base_url = std::env::var("OLLAMA_BASE_URL")
            .or_else(|_| std::env::var("OLLAMA_HOST"))
            .unwrap_or_else(|_| DEFAULT_BASE_URL.into());
        Self::new(base_url)
    }

    fn endpoint(&self) -> String {
        format!("{}/api/chat", self.base_url)
    }
}

#[async_trait]
impl ModelProvider for OllamaProvider {
    fn id(&self) -> &str {
        "ollama"
    }

    async fn complete(
        &self,
        request: CompletionRequest,
        cancellation: CancellationToken,
    ) -> Result<ProviderStream, ProviderError> {
        if cancellation.is_cancelled() {
            return Err(ProviderError::cancelled());
        }
        let body = request_body(&request)?;
        let response = tokio::select! {
            biased;
            () = cancellation.cancelled() => return Err(ProviderError::cancelled()),
            response = self.client
                .post(self.endpoint())
                .header(header::ACCEPT, "application/x-ndjson")
                .json(&body)
                .send() => {
                    response.map_err(|error| ProviderError::new(ProviderErrorKind::Network, error.to_string()))?
                }
        };
        let status = response.status();
        if !status.is_success() {
            let message = tokio::select! {
                biased;
                () = cancellation.cancelled() => return Err(ProviderError::cancelled()),
                message = response.text() => message.unwrap_or_else(|_| "unknown API error".into()),
            };
            return Err(api_error(status, &message));
        }
        Ok(Box::pin(ollama_stream(response, cancellation)))
    }
}

fn request_body(request: &CompletionRequest) -> Result<Value, ProviderError> {
    if request.model.trim().is_empty() {
        return Err(ProviderError::new(
            ProviderErrorKind::InvalidRequest,
            "model must not be empty",
        ));
    }
    let messages = request.messages.iter().map(message_json).collect::<Result<Vec<_>, _>>()?;
    let mut body = json!({
        "model": request.model,
        "messages": messages,
        "stream": true,
        "options": { "num_predict": request.max_output_tokens },
    });
    if let Some(temperature) = request.temperature {
        body["options"]["temperature"] = json!(temperature);
    }
    if !request.tools.is_empty() {
        body["tools"] = request.tools.iter().map(tool_json).collect();
    }
    Ok(body)
}

fn message_json(message: &Message) -> Result<Value, ProviderError> {
    let role = match message.role {
        Role::System => "system",
        Role::User => "user",
        Role::Assistant => "assistant",
        Role::Tool => "tool",
    };
    let mut value = json!({ "role": role, "content": message.text() });
    let images = message
        .content
        .iter()
        .filter_map(|part| match part {
            ContentPart::Image { data, .. } => Some(json!(data)),
            ContentPart::Text { .. } => None,
        })
        .collect::<Vec<_>>();
    if !images.is_empty() {
        value["images"] = Value::Array(images);
    }
    if !message.tool_calls.is_empty() {
        value["tool_calls"] = message
            .tool_calls
            .iter()
            .enumerate()
            .map(|(index, call)| {
                json!({
                    "function": {
                        "index": index,
                        "name": call.name,
                        "arguments": call.arguments,
                    }
                })
            })
            .collect();
    }
    if message.role == Role::Tool {
        let name =
            message.name.as_deref().filter(|name| !name.trim().is_empty()).ok_or_else(|| {
                ProviderError::new(ProviderErrorKind::InvalidRequest, "tool message has no name")
            })?;
        value["tool_name"] = json!(name);
    }
    Ok(value)
}

fn tool_json(tool: &ToolSpec) -> Value {
    json!({
        "type": "function",
        "function": {
            "name": tool.name,
            "description": tool.description,
            "parameters": tool.input_schema,
        }
    })
}

fn ollama_stream(
    response: reqwest::Response,
    cancellation: CancellationToken,
) -> impl futures::Stream<Item = Result<StreamEvent, ProviderError>> + Send {
    async_stream::stream! {
        let mut bytes = response.bytes_stream();
        let mut buffer = Vec::new();
        let mut pending = Vec::<PendingToolCall>::new();
        let mut usage = None;
        let mut stop_reason = StopReason::EndTurn;
        let mut ended = false;
        'stream: loop {
            if ended {
                break;
            }
            let next = tokio::select! {
                biased;
                () = cancellation.cancelled() => {
                    yield Err(ProviderError::cancelled());
                    return;
                }
                next = bytes.next() => next,
            };
            match next {
                Some(Ok(chunk)) => buffer.extend_from_slice(&chunk),
                Some(Err(error)) => {
                    yield Err(ProviderError::new(ProviderErrorKind::Network, error.to_string()));
                    return;
                }
                None => {
                    if !buffer.ends_with(b"\n") {
                        buffer.push(b'\n');
                    }
                    ended = true;
                }
            }
            while let Some(newline) = buffer.iter().position(|byte| *byte == b'\n') {
                let line = buffer.drain(..=newline).collect::<Vec<_>>();
                if line.len() > MAX_NDJSON_LINE_BYTES {
                    yield Err(ProviderError::new(ProviderErrorKind::Protocol, "NDJSON line exceeds size limit"));
                    return;
                }
                let value = match parse_line(&line[..line.len() - 1]) {
                    Ok(Some(value)) => value,
                    Ok(None) => continue,
                    Err(error) => {
                        yield Err(error);
                        return;
                    }
                };
                if let Some(error) = value.get("error") {
                    let message = error.as_str().map_or_else(|| error.to_string(), str::to_owned);
                    yield Err(ProviderError::new(ProviderErrorKind::Server, message));
                    return;
                }
                if let Some(value) = parse_usage(&value) {
                    usage = Some(value);
                }
                let message = value.get("message").unwrap_or(&Value::Null);
                if let Some(text) = message.get("content").and_then(Value::as_str) {
                    if !text.is_empty() {
                        yield Ok(StreamEvent::TextDelta(text.to_owned()));
                    }
                }
                if let Some(thinking) = message.get("thinking").and_then(Value::as_str) {
                    if !thinking.is_empty() {
                        yield Ok(StreamEvent::ReasoningDelta(thinking.to_owned()));
                    }
                }
                if let Some(calls) = message.get("tool_calls").and_then(Value::as_array) {
                    for call in calls {
                        if let Err(error) = accumulate_tool_call(&mut pending, call) {
                            yield Err(error);
                            return;
                        }
                    }
                }
                if value.get("done").and_then(Value::as_bool) == Some(true) {
                    stop_reason = map_done_reason(value.get("done_reason").and_then(Value::as_str));
                    break 'stream;
                }
            }
            if buffer.len() > MAX_NDJSON_LINE_BYTES {
                yield Err(ProviderError::new(ProviderErrorKind::Protocol, "NDJSON line exceeds size limit"));
                return;
            }
        }
        let has_tool_calls = !pending.is_empty();
        for call in pending {
            match call.finish() {
                Ok(call) => yield Ok(StreamEvent::ToolCall(call)),
                Err(error) => {
                    yield Err(error);
                    return;
                }
            }
        }
        if let Some(usage) = usage {
            yield Ok(StreamEvent::Usage(usage));
        }
        yield Ok(StreamEvent::Done(if has_tool_calls { StopReason::ToolUse } else { stop_reason }));
    }
}

fn parse_line(line: &[u8]) -> Result<Option<Value>, ProviderError> {
    if line.iter().all(u8::is_ascii_whitespace) {
        return Ok(None);
    }
    serde_json::from_slice(line).map(Some).map_err(|error| {
        ProviderError::new(ProviderErrorKind::Protocol, format!("invalid stream JSON: {error}"))
    })
}

#[derive(Default)]
struct PendingToolCall {
    index: Option<usize>,
    name: String,
    arguments: PendingArguments,
}

#[derive(Default)]
enum PendingArguments {
    #[default]
    Unset,
    Object(Map<String, Value>),
    Json(String),
}

impl PendingArguments {
    fn push(&mut self, value: &Value) -> Result<(), ProviderError> {
        match (self, value) {
            (pending @ PendingArguments::Unset, Value::Object(object)) => {
                *pending = PendingArguments::Object(object.clone());
            }
            (PendingArguments::Object(pending), Value::Object(object)) => {
                pending.extend(object.clone());
            }
            (pending @ PendingArguments::Unset, Value::String(fragment)) => {
                *pending = PendingArguments::Json(fragment.clone());
            }
            (PendingArguments::Json(pending), Value::String(fragment)) => {
                pending.push_str(fragment)
            }
            _ => {
                return Err(ProviderError::new(
                    ProviderErrorKind::Protocol,
                    "tool arguments must consistently be an object or JSON string",
                ));
            }
        }
        Ok(())
    }

    fn finish(self) -> Result<Value, ProviderError> {
        match self {
            Self::Unset => Ok(json!({})),
            Self::Object(object) => Ok(Value::Object(object)),
            Self::Json(arguments) if arguments.trim().is_empty() => Ok(json!({})),
            Self::Json(arguments) => serde_json::from_str(&arguments).map_err(|error| {
                ProviderError::new(
                    ProviderErrorKind::Protocol,
                    format!("malformed tool arguments: {error}"),
                )
            }),
        }
    }
}

impl PendingToolCall {
    fn finish(self) -> Result<ToolCall, ProviderError> {
        if self.name.trim().is_empty() {
            return Err(ProviderError::new(
                ProviderErrorKind::Protocol,
                "incomplete tool call identity",
            ));
        }
        Ok(ToolCall::new(self.name, self.arguments.finish()?))
    }
}

fn accumulate_tool_call(
    pending: &mut Vec<PendingToolCall>,
    call: &Value,
) -> Result<(), ProviderError> {
    let function =
        call.get("function").filter(|function| function.is_object()).ok_or_else(|| {
            ProviderError::new(ProviderErrorKind::Protocol, "tool call has no function object")
        })?;
    let index = match function.get("index") {
        Some(index) => {
            Some(index.as_u64().and_then(|index| usize::try_from(index).ok()).ok_or_else(|| {
                ProviderError::new(ProviderErrorKind::Protocol, "tool call has no valid index")
            })?)
        }
        None => None,
    };
    let position =
        index.and_then(|index| pending.iter().position(|call| call.index == Some(index)));
    let position = position.unwrap_or_else(|| {
        pending.push(PendingToolCall { index, ..PendingToolCall::default() });
        pending.len() - 1
    });
    let pending = &mut pending[position];
    if let Some(name) = function.get("name").and_then(Value::as_str) {
        pending.name.push_str(name);
    }
    if let Some(arguments) = function.get("arguments").filter(|arguments| !arguments.is_null()) {
        pending.arguments.push(arguments)?;
    }
    Ok(())
}

fn parse_usage(value: &Value) -> Option<Usage> {
    let input_tokens = value.get("prompt_eval_count").and_then(Value::as_u64);
    let output_tokens = value.get("eval_count").and_then(Value::as_u64);
    let cache_read_tokens = value.get("prompt_eval_cached_count").and_then(Value::as_u64);
    if input_tokens.is_none() && output_tokens.is_none() && cache_read_tokens.is_none() {
        return None;
    }
    Some(Usage {
        input_tokens: input_tokens.unwrap_or(0),
        output_tokens: output_tokens.unwrap_or(0),
        cache_read_tokens: cache_read_tokens.unwrap_or(0),
        cache_write_tokens: 0,
    })
}

fn map_done_reason(reason: Option<&str>) -> StopReason {
    match reason {
        Some("length") => StopReason::MaxTokens,
        Some("stop_sequence") => StopReason::StopSequence,
        _ => StopReason::EndTurn,
    }
}

fn api_error(status: StatusCode, body: &str) -> ProviderError {
    let kind = match status {
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => ProviderErrorKind::Authentication,
        StatusCode::TOO_MANY_REQUESTS => ProviderErrorKind::RateLimited,
        StatusCode::BAD_REQUEST | StatusCode::NOT_FOUND | StatusCode::UNPROCESSABLE_ENTITY => {
            ProviderErrorKind::InvalidRequest
        }
        _ if status.is_server_error() => ProviderErrorKind::Server,
        _ => ProviderErrorKind::Network,
    };
    let excerpt = body.chars().take(4096).collect::<String>();
    ProviderError::new(kind, format!("Ollama HTTP {status}: {excerpt}"))
}

#[cfg(test)]
mod tests {
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::{TcpListener, TcpStream},
    };

    use super::*;

    #[test]
    fn serializes_native_messages_tools_and_options() {
        let mut user = Message::user("inspect this");
        user.content
            .push(ContentPart::Image { media_type: "image/png".into(), data: "AAAA".into() });
        let assistant = Message::assistant("checking")
            .with_tool_calls(vec![ToolCall::new("read_file", json!({"path":"a.rs"}))]);
        let tool = Message::tool("call-1".into(), "read_file", "contents");
        let mut request = CompletionRequest::new("qwen3", vec![user, assistant, tool]);
        request.max_output_tokens = 128;
        request.temperature = Some(0.25);
        request.tools = vec![ToolSpec {
            name: "read_file".into(),
            description: "Read a file".into(),
            input_schema: json!({"type":"object"}),
        }];

        let body = request_body(&request).unwrap();
        assert_eq!(body["options"], json!({"num_predict":128,"temperature":0.25}));
        assert_eq!(body["messages"][0]["images"], json!(["AAAA"]));
        assert_eq!(body["messages"][1]["tool_calls"][0]["function"]["index"], 0);
        assert_eq!(
            body["messages"][1]["tool_calls"][0]["function"]["arguments"],
            json!({"path":"a.rs"})
        );
        assert_eq!(body["messages"][2]["tool_name"], "read_file");
        assert_eq!(body["tools"][0]["function"]["parameters"], json!({"type":"object"}));
    }

    #[test]
    fn rejects_empty_models_and_unnamed_tool_results() {
        let error = request_body(&CompletionRequest::new("  ", vec![])).unwrap_err();
        assert_eq!(error.kind, ProviderErrorKind::InvalidRequest);
        let mut tool = Message::tool("call-1".into(), "read_file", "contents");
        tool.name = None;
        assert_eq!(message_json(&tool).unwrap_err().kind, ProviderErrorKind::InvalidRequest);
    }

    #[test]
    fn assembles_indexed_fragments_and_native_tool_objects() {
        let mut pending = Vec::new();
        accumulate_tool_call(
            &mut pending,
            &json!({"function":{"index":0,"name":"read_","arguments":"{\"path\":"}}),
        )
        .unwrap();
        accumulate_tool_call(
            &mut pending,
            &json!({"function":{"index":0,"name":"file","arguments":"\"a.rs\"}"}}),
        )
        .unwrap();
        accumulate_tool_call(
            &mut pending,
            &json!({"function":{"name":"list_files","arguments":{"path":"."}}}),
        )
        .unwrap();
        let calls = pending
            .into_iter()
            .map(PendingToolCall::finish)
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(calls[0].name, "read_file");
        assert_eq!(calls[0].arguments, json!({"path":"a.rs"}));
        assert_eq!(calls[1].name, "list_files");
        assert_eq!(calls[1].arguments, json!({"path":"."}));
    }

    #[test]
    fn constructs_local_endpoint_without_duplicate_slashes() {
        let provider = OllamaProvider::new("http://localhost:11434/").unwrap();
        assert_eq!(provider.id(), "ollama");
        assert_eq!(provider.endpoint(), "http://localhost:11434/api/chat");
    }

    #[tokio::test]
    async fn parses_fragmented_ndjson_tool_calls_and_usage() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let request = read_http_request(&mut socket).await;
            assert!(request.starts_with("POST /api/chat HTTP/1.1\r\n"));
            assert!(request.to_ascii_lowercase().contains("accept: application/x-ndjson\r\n"));
            let body: Value =
                serde_json::from_str(request.split("\r\n\r\n").nth(1).unwrap()).unwrap();
            assert_eq!(body["model"], "qwen3");
            assert_eq!(body["stream"], true);
            assert_eq!(body["options"]["num_predict"], 64);
            assert_eq!(body["tools"][0]["function"]["name"], "read_file");

            let chunks = [
                r#"{"model":"qwen3","message":{"role":"assistant","content":"Hello","thinking":"Thinking"},"done":false}"#,
                r#"{"model":"qwen3","message":{"role":"assistant","tool_calls":[{"function":{"index":0,"name":"read_","arguments":"{\"path\":"}}]},"done":false}"#,
                r#"{"model":"qwen3","message":{"role":"assistant","tool_calls":[{"function":{"index":0,"name":"file","arguments":"\"a.rs\"}"}}]},"done":false}"#,
                r#"{"model":"qwen3","message":{"role":"assistant","tool_calls":[{"function":{"name":"list_files","arguments":{"path":"."}}}]},"done":false}"#,
                r#"{"model":"qwen3","message":{"role":"assistant","content":""},"done":true,"done_reason":"stop","prompt_eval_count":19,"prompt_eval_cached_count":7,"eval_count":5}"#,
            ];
            let mut response = String::from(
                "HTTP/1.1 200 OK\r\ncontent-type: application/x-ndjson\r\nconnection: close\r\n\r\n",
            );
            for chunk in chunks {
                response.push_str(chunk);
                response.push_str("\r\n");
            }
            for fragment in response.as_bytes().chunks(17) {
                socket.write_all(fragment).await.unwrap();
            }
        });

        let provider = OllamaProvider::new(format!("http://{address}")).unwrap();
        let mut request = CompletionRequest::new("qwen3", vec![Message::user("inspect")]);
        request.max_output_tokens = 64;
        request.tools = vec![ToolSpec {
            name: "read_file".into(),
            description: "Read a file".into(),
            input_schema: json!({"type":"object"}),
        }];
        let stream = provider.complete(request, CancellationToken::new()).await.unwrap();
        let events =
            stream.collect::<Vec<_>>().await.into_iter().collect::<Result<Vec<_>, _>>().unwrap();
        server.await.unwrap();

        assert_eq!(events.len(), 6);
        assert_eq!(events[0], StreamEvent::TextDelta("Hello".into()));
        assert_eq!(events[1], StreamEvent::ReasoningDelta("Thinking".into()));
        assert!(
            matches!(&events[2], StreamEvent::ToolCall(call) if call.name == "read_file" && call.arguments == json!({"path":"a.rs"}))
        );
        assert!(
            matches!(&events[3], StreamEvent::ToolCall(call) if call.name == "list_files" && call.arguments == json!({"path":"."}))
        );
        assert_eq!(
            events[4],
            StreamEvent::Usage(Usage {
                input_tokens: 19,
                output_tokens: 5,
                cache_read_tokens: 7,
                cache_write_tokens: 0,
            })
        );
        assert_eq!(events[5], StreamEvent::Done(StopReason::ToolUse));
    }

    #[tokio::test]
    async fn maps_model_not_found_http_errors() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            read_http_request(&mut socket).await;
            socket
                .write_all(
                    b"HTTP/1.1 404 Not Found\r\ncontent-type: application/json\r\nconnection: close\r\n\r\n{\"error\":\"model 'missing' not found\"}",
                )
                .await
                .unwrap();
        });
        let provider = OllamaProvider::new(format!("http://{address}")).unwrap();
        let error = match provider
            .complete(
                CompletionRequest::new("missing", vec![Message::user("hello")]),
                CancellationToken::new(),
            )
            .await
        {
            Err(error) => error,
            Ok(_) => panic!("missing model unexpectedly succeeded"),
        };
        server.await.unwrap();
        assert_eq!(error.kind, ProviderErrorKind::InvalidRequest);
        assert!(error.message.contains("model 'missing' not found"));
    }

    #[tokio::test]
    async fn cancellation_interrupts_an_active_ndjson_stream() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            read_http_request(&mut socket).await;
            socket
                .write_all(
                    b"HTTP/1.1 200 OK\r\ncontent-type: application/x-ndjson\r\nconnection: close\r\n\r\n{\"message\":{\"role\":\"assistant\",\"content\":\"started\"},\"done\":false}\n",
                )
                .await
                .unwrap();
            let mut closed = [0_u8; 1];
            assert_eq!(socket.read(&mut closed).await.unwrap(), 0);
        });
        let provider = OllamaProvider::new(format!("http://{address}")).unwrap();
        let cancellation = CancellationToken::new();
        let mut stream = provider
            .complete(
                CompletionRequest::new("qwen3", vec![Message::user("hello")]),
                cancellation.clone(),
            )
            .await
            .unwrap();
        assert_eq!(stream.next().await.unwrap().unwrap(), StreamEvent::TextDelta("started".into()));
        cancellation.cancel();
        assert_eq!(stream.next().await.unwrap().unwrap_err().kind, ProviderErrorKind::Cancelled);
        drop(stream);
        tokio::time::timeout(Duration::from_secs(2), server)
            .await
            .expect("server did not observe the cancelled response")
            .unwrap();
    }

    async fn read_http_request(socket: &mut TcpStream) -> String {
        let mut request = Vec::new();
        let mut buffer = [0_u8; 1024];
        loop {
            let read = socket.read(&mut buffer).await.unwrap();
            assert_ne!(read, 0, "connection closed before the request was complete");
            request.extend_from_slice(&buffer[..read]);
            if let Some(headers_end) = request
                .windows(4)
                .position(|window| window == b"\r\n\r\n")
                .map(|position| position + 4)
            {
                let headers = String::from_utf8_lossy(&request[..headers_end]);
                let content_length = headers
                    .lines()
                    .find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        name.eq_ignore_ascii_case("content-length")
                            .then(|| value.trim().parse::<usize>().unwrap())
                    })
                    .unwrap_or(0);
                if request.len() >= headers_end + content_length {
                    return String::from_utf8(request).unwrap();
                }
            }
        }
    }
}
