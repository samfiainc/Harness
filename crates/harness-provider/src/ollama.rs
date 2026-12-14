use std::time::Duration;

use async_trait::async_trait;
use futures::StreamExt;
use harness_core::{ContentPart, Message, Role, ToolCall, ToolSpec, Usage};
use reqwest::{Client, StatusCode, header};
use serde_json::{Map, Value, json};
use tokio_util::sync::CancellationToken;

use crate::{
    CompletionRequest, ModelProvider, ProviderError, ProviderErrorKind, ProviderStream, StopReason,
    StreamEvent, http, image,
};

pub(crate) const DEFAULT_BASE_URL: &str = "http://127.0.0.1:11434";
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

    /// Sends one request; a non-success status is returned with its body.
    async fn post(
        &self,
        body: &Value,
        cancellation: &CancellationToken,
    ) -> Result<Result<reqwest::Response, HttpFailure>, ProviderError> {
        let response = tokio::select! {
            biased;
            () = cancellation.cancelled() => return Err(ProviderError::cancelled()),
            response = self.client
                .post(self.endpoint())
                .header(header::ACCEPT, "application/x-ndjson")
                .json(body)
                .send() => {
                    response.map_err(|error| ProviderError::new(ProviderErrorKind::Network, error.to_string()))?
                }
        };
        let status = response.status();
        if status.is_success() {
            return Ok(Ok(response));
        }
        let retry_after = http::retry_after(response.headers());
        let body = tokio::select! {
            biased;
            () = cancellation.cancelled() => return Err(ProviderError::cancelled()),
            body = http::read_error_body(response) => body,
        };
        Ok(Err(HttpFailure { status, retry_after, body }))
    }
}

/// A non-success HTTP response, before it is turned into an error.
struct HttpFailure {
    status: StatusCode,
    retry_after: Option<Duration>,
    body: String,
}

impl HttpFailure {
    fn into_error(self) -> ProviderError {
        api_error(self.status, &self.body, self.retry_after)
    }
}

/// Whether an error body says the model has no thinking mode.
///
/// Ollama answers such a request with HTTP 400 and a message of the form
/// `"<model>" does not support thinking`. The wording is taken from Ollama's
/// server, not from its documentation, so the match is deliberately loose.
fn rejects_thinking(body: &str) -> bool {
    let body = body.to_ascii_lowercase();
    body.contains("does not support thinking") || body.contains("doesn't support thinking")
}

/// The `think` value for a request.
///
/// `think` takes a boolean or one of the level names a model defines, and a
/// name the model does not define falls back to the model's default, so the
/// common names are safe to send to any thinking model.
/// <https://docs.ollama.com/capabilities/thinking>
fn think_value(request: &CompletionRequest) -> Option<Value> {
    let reasoning = request.reasoning?;
    if reasoning.budget_tokens.is_some() {
        tracing::debug!(
            model = %request.model,
            "Ollama models are steered by a thinking level; the thinking budget is ignored"
        );
    }
    Some(json!(crate::TopEffort::High.wire_name(reasoning.effort)))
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
        let mut body = request_body(&request)?;
        let response = match self.post(&body, &cancellation).await? {
            Ok(response) => response,
            // A model without a thinking mode rejects the `think` field.
            // Reasoning is a preference, so the request goes out again
            // without it instead of failing the turn.
            Err(failure) if body.get("think").is_some() && rejects_thinking(&failure.body) => {
                tracing::debug!(
                    model = %request.model,
                    "model does not support thinking; the reasoning option is ignored"
                );
                if let Some(object) = body.as_object_mut() {
                    object.remove("think");
                }
                self.post(&body, &cancellation).await?.map_err(HttpFailure::into_error)?
            }
            Err(failure) => return Err(failure.into_error()),
        };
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
    // Ollama has no model catalog here, so only the encoding is checked.
    image::validate(request, &image::OLLAMA, None)?;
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
    if let Some(think) = think_value(request) {
        body["think"] = think;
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
                if let Some(text) = message.get("content").and_then(Value::as_str)
                    && !text.is_empty() {
                        yield Ok(StreamEvent::TextDelta(text.to_owned()));
                    }
                if let Some(thinking) = message.get("thinking").and_then(Value::as_str)
                    && !thinking.is_empty() {
                        yield Ok(StreamEvent::ReasoningDelta(thinking.to_owned()));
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

/// Converts Ollama's counts into Harness usage, whose categories are disjoint.
///
/// `prompt_eval_count` is the number of tokens in the prompt and
/// `prompt_eval_cached_count` the part of them read from the cache, so the
/// cached part is subtracted from the input.
/// <https://docs.ollama.com/api/chat>
fn parse_usage(value: &Value) -> Option<Usage> {
    let prompt_tokens = value.get("prompt_eval_count").and_then(Value::as_u64);
    let output_tokens = value.get("eval_count").and_then(Value::as_u64);
    let cached_tokens = value.get("prompt_eval_cached_count").and_then(Value::as_u64);
    if prompt_tokens.is_none() && output_tokens.is_none() && cached_tokens.is_none() {
        return None;
    }
    let prompt_tokens = prompt_tokens.unwrap_or(0);
    let cache_read_tokens = cached_tokens.unwrap_or(0).min(prompt_tokens);
    Some(Usage {
        input_tokens: prompt_tokens - cache_read_tokens,
        output_tokens: output_tokens.unwrap_or(0),
        cache_read_tokens,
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

fn api_error(status: StatusCode, body: &str, retry_after: Option<Duration>) -> ProviderError {
    let mut error = ProviderError::new(
        http::kind_for_status(status),
        format!("Ollama HTTP {}: {}", status.as_u16(), http::excerpt(body.trim())),
    );
    error.retry_after = retry_after;
    error
}

#[cfg(test)]
mod usage_tests {
    use super::*;

    #[test]
    fn cached_prompt_tokens_are_subtracted_from_the_input() {
        let usage = parse_usage(&json!({
            "prompt_eval_count": 19,
            "prompt_eval_cached_count": 7,
            "eval_count": 5,
        }))
        .unwrap();
        assert_eq!(
            usage,
            Usage {
                input_tokens: 12,
                output_tokens: 5,
                cache_read_tokens: 7,
                cache_write_tokens: 0
            }
        );
        assert_eq!(usage.prompt_tokens(), 19);

        // A cached count above the prompt count cannot underflow.
        let odd =
            parse_usage(&json!({"prompt_eval_count": 3, "prompt_eval_cached_count": 9})).unwrap();
        assert_eq!((odd.input_tokens, odd.cache_read_tokens), (0, 3));
        // No counts at all: no usage event.
        assert_eq!(parse_usage(&json!({"done": true})), None);
        assert_eq!(
            parse_usage(&json!({"eval_count": 2})),
            Some(Usage { output_tokens: 2, ..Usage::default() })
        );
    }
}

#[cfg(test)]
mod image_tests {
    use super::*;
    use crate::image::test_images::PNG;

    #[test]
    fn images_are_bare_base64_strings_and_malformed_data_is_rejected() {
        let mut user = Message::user("What is this?");
        user.content.push(ContentPart::Image { media_type: "image/png".into(), data: PNG.into() });
        let body = request_body(&CompletionRequest::new("llava", vec![user])).unwrap();
        assert_eq!(
            body["messages"],
            json!([{"role": "user", "content": "What is this?", "images": [PNG]}])
        );

        let mut bad = Message::user("look");
        bad.content.push(ContentPart::Image {
            media_type: "image/png".into(),
            data: format!("data:image/png;base64,{PNG}"),
        });
        let error = request_body(&CompletionRequest::new("llava", vec![bad])).unwrap_err();
        assert_eq!(error.kind, ProviderErrorKind::InvalidRequest);
        assert!(error.message.contains("is a data URL"), "{error}");
    }
}

#[cfg(test)]
mod reasoning_tests {
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };

    use super::*;
    use crate::{ReasoningConfig, ReasoningEffort};

    fn request(effort: Option<ReasoningEffort>) -> CompletionRequest {
        let mut request = CompletionRequest::new("qwen3", vec![Message::user("hi")]);
        request.reasoning = effort.map(Into::into);
        request.max_output_tokens = 64;
        request
    }

    #[test]
    fn think_carries_the_level_and_is_absent_without_the_option() {
        assert_eq!(
            request_body(&request(Some(ReasoningEffort::Medium))).unwrap(),
            json!({
                "model": "qwen3",
                "messages": [{"role": "user", "content": "hi"}],
                "stream": true,
                "options": {"num_predict": 64},
                "think": "medium",
            })
        );
        for (effort, level) in [
            (ReasoningEffort::Low, "low"),
            (ReasoningEffort::High, "high"),
            (ReasoningEffort::Max, "high"),
        ] {
            assert_eq!(request_body(&request(Some(effort))).unwrap()["think"], level);
        }
        assert!(request_body(&request(None)).unwrap().get("think").is_none());

        let mut budget = request(None);
        budget.reasoning = Some(ReasoningConfig::new(ReasoningEffort::Low).with_budget_tokens(9));
        assert_eq!(request_body(&budget).unwrap()["think"], "low");
    }

    #[test]
    fn recognises_the_no_thinking_error_and_nothing_else() {
        assert!(rejects_thinking(r#"{"error":"\"llama3.2\" does not support thinking"}"#));
        assert!(rejects_thinking("model DOES NOT SUPPORT THINKING"));
        assert!(!rejects_thinking(r#"{"error":"model 'x' not found"}"#));
        assert!(!rejects_thinking(""));
    }

    /// Serves `responses` to consecutive connections and returns each request.
    async fn serve(responses: Vec<String>) -> (String, tokio::task::JoinHandle<Vec<String>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let mut requests = Vec::new();
            for response in responses {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut received = Vec::new();
                let mut buffer = [0_u8; 4096];
                loop {
                    let read = socket.read(&mut buffer).await.unwrap();
                    received.extend_from_slice(&buffer[..read]);
                    if read == 0 || String::from_utf8_lossy(&received).contains("\"num_predict\"") {
                        break;
                    }
                }
                socket.write_all(response.as_bytes()).await.unwrap();
                requests.push(String::from_utf8_lossy(&received).into_owned());
            }
            requests
        });
        (format!("http://{address}"), server)
    }

    fn http(status: &str, body: &str) -> String {
        format!(
            "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        )
    }

    #[tokio::test]
    async fn a_model_without_thinking_is_retried_without_the_field() {
        let done = r#"{"message":{"content":"ok"},"done":true,"done_reason":"stop"}"#;
        let (base_url, server) = serve(vec![
            http("400 Bad Request", r#"{"error":"\"qwen3\" does not support thinking"}"#),
            http("200 OK", &format!("{done}\n")),
        ])
        .await;
        let provider = OllamaProvider::new(base_url).unwrap();
        let events = provider
            .complete(request(Some(ReasoningEffort::High)), CancellationToken::new())
            .await
            .unwrap()
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(
            events,
            vec![StreamEvent::TextDelta("ok".into()), StreamEvent::Done(StopReason::EndTurn)]
        );
        let requests = server.await.unwrap();
        assert!(requests[0].contains("\"think\":\"high\""), "{}", requests[0]);
        assert!(!requests[1].contains("\"think\""), "{}", requests[1]);
    }

    #[tokio::test]
    async fn other_errors_are_not_retried() {
        let (base_url, server) =
            serve(vec![http("404 Not Found", r#"{"error":"model 'qwen3' not found"}"#)]).await;
        let provider = OllamaProvider::new(base_url).unwrap();
        let error = provider
            .complete(request(Some(ReasoningEffort::High)), CancellationToken::new())
            .await
            .err()
            .unwrap();
        assert_eq!(error.kind, ProviderErrorKind::InvalidRequest);
        assert!(error.message.contains("not found"), "{error}");
        assert_eq!(server.await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn a_thinking_error_without_the_field_is_reported_as_is() {
        let (base_url, server) = serve(vec![http(
            "400 Bad Request",
            r#"{"error":"\"qwen3\" does not support thinking"}"#,
        )])
        .await;
        let provider = OllamaProvider::new(base_url).unwrap();
        let error = provider.complete(request(None), CancellationToken::new()).await.err().unwrap();
        assert_eq!(error.kind, ProviderErrorKind::InvalidRequest);
        assert_eq!(server.await.unwrap().len(), 1);
    }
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
                input_tokens: 12,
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
