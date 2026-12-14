use std::{collections::BTreeMap, time::Duration};

use async_trait::async_trait;
use eventsource_stream::{EventStreamError, Eventsource};
use futures::{Stream, StreamExt};
use harness_core::{ContentPart, Message, Role, ToolCall, ToolCallId, ToolSpec, Usage};
use reqwest::{Client, StatusCode, header};
use secrecy::{ExposeSecret, SecretString};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use crate::{
    CompletionRequest, ModelProvider, ProviderError, ProviderErrorKind, ProviderStream,
    RateLimitTracker, StopReason, StreamEvent, http,
    tool_args::{MAX_TOOL_ARGUMENT_BYTES, parse_tool_arguments},
};

/// Name of the request field that caps the completion length.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MaxTokensParam {
    /// `max_tokens`, understood by nearly every OpenAI-compatible server.
    MaxTokens,
    /// `max_completion_tokens`, required by OpenAI's reasoning models.
    MaxCompletionTokens,
}

impl MaxTokensParam {
    const fn field(self) -> &'static str {
        match self {
            Self::MaxTokens => "max_tokens",
            Self::MaxCompletionTokens => "max_completion_tokens",
        }
    }
}

/// Adapter for the OpenAI Chat Completions API and servers compatible with it.
pub struct OpenAiProvider {
    client: Client,
    api_key: Option<SecretString>,
    base_url: String,
    id: String,
    max_tokens_param: MaxTokensParam,
    stream_usage: bool,
    rate_limits: Option<RateLimitTracker>,
}

impl OpenAiProvider {
    /// Creates an adapter for `base_url`, which must include any `/v1` suffix.
    ///
    /// The completion-length field defaults to `max_completion_tokens` for
    /// OpenAI's own endpoint and to `max_tokens` everywhere else.
    pub fn new(api_key: SecretString, base_url: impl Into<String>) -> Result<Self, ProviderError> {
        Self::build("openai", Some(api_key), base_url.into())
    }

    /// Creates an adapter for an OpenAI-compatible server.
    ///
    /// `id` names the provider in logs and rate-limit bookkeeping. `api_key`
    /// may be `None` for local servers that need no credentials.
    pub fn compatible(
        id: impl Into<String>,
        api_key: Option<SecretString>,
        base_url: impl Into<String>,
    ) -> Result<Self, ProviderError> {
        Self::build(&id.into(), api_key, base_url.into())
    }

    fn build(
        id: &str,
        api_key: Option<SecretString>,
        base_url: String,
    ) -> Result<Self, ProviderError> {
        let base_url = base_url.trim().trim_end_matches('/').to_owned();
        if base_url.is_empty() {
            return Err(ProviderError::new(
                ProviderErrorKind::InvalidRequest,
                format!("{id} base URL must not be empty"),
            ));
        }
        let client = Client::builder()
            .connect_timeout(Duration::from_secs(15))
            .user_agent(concat!("harness/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|error| ProviderError::new(ProviderErrorKind::Network, error.to_string()))?;
        let max_tokens_param = if base_url.contains("://api.openai.com") {
            MaxTokensParam::MaxCompletionTokens
        } else {
            MaxTokensParam::MaxTokens
        };
        Ok(Self {
            client,
            api_key,
            base_url,
            id: id.to_owned(),
            max_tokens_param,
            stream_usage: true,
            rate_limits: None,
        })
    }

    pub fn from_env() -> Result<Self, ProviderError> {
        let api_key = std::env::var("OPENAI_API_KEY").map_err(|_| {
            ProviderError::new(ProviderErrorKind::Authentication, "OPENAI_API_KEY is not set")
        })?;
        let base_url =
            std::env::var("OPENAI_BASE_URL").unwrap_or_else(|_| "https://api.openai.com/v1".into());
        Self::new(SecretString::from(api_key), base_url)
    }

    /// Overrides the provider name reported by [`ModelProvider::id`].
    #[must_use]
    pub fn with_id(mut self, id: impl Into<String>) -> Self {
        self.id = id.into();
        self
    }

    /// Chooses the request field that carries the output-token limit.
    #[must_use]
    pub fn with_max_tokens_param(mut self, param: MaxTokensParam) -> Self {
        self.max_tokens_param = param;
        self
    }

    /// Controls whether `stream_options.include_usage` is requested.
    ///
    /// Disable it for servers that reject the field; no usage is reported then.
    #[must_use]
    pub fn with_stream_usage(mut self, enabled: bool) -> Self {
        self.stream_usage = enabled;
        self
    }

    /// Records the rate-limit headers of every response into `rate_limits`.
    #[must_use]
    pub fn with_rate_limits(mut self, rate_limits: RateLimitTracker) -> Self {
        self.rate_limits = Some(rate_limits);
        self
    }

    fn endpoint(&self) -> String {
        format!("{}/chat/completions", self.base_url)
    }
}

#[async_trait]
impl ModelProvider for OpenAiProvider {
    fn id(&self) -> &str {
        &self.id
    }

    async fn complete(
        &self,
        request: CompletionRequest,
        cancellation: CancellationToken,
    ) -> Result<ProviderStream, ProviderError> {
        if cancellation.is_cancelled() {
            return Err(ProviderError::cancelled());
        }
        let body = request_body(&request, self.max_tokens_param, self.stream_usage)?;
        let mut builder =
            self.client.post(self.endpoint()).header(header::ACCEPT, "text/event-stream");
        if let Some(api_key) = &self.api_key {
            builder = builder.bearer_auth(api_key.expose_secret());
        }
        let send = builder.json(&body).send();
        let response = tokio::select! {
            biased;
            () = cancellation.cancelled() => return Err(ProviderError::cancelled()),
            response = send => response.map_err(|error| http::transport_error(&error))?,
        };
        http::record_rate_limits(
            self.rate_limits.as_ref(),
            http::RateLimitHeaders::OpenAi,
            self.id(),
            &request.model,
            response.headers(),
        );
        let status = response.status();
        if !status.is_success() {
            let retry_after = http::retry_after(response.headers());
            let body = tokio::select! {
                biased;
                () = cancellation.cancelled() => return Err(ProviderError::cancelled()),
                body = http::read_error_body(response) => body,
            };
            return Err(api_error(&self.id, status, &body, retry_after));
        }
        Ok(Box::pin(openai_stream(response.bytes_stream(), cancellation, self.id.clone())))
    }
}

fn request_body(
    request: &CompletionRequest,
    max_tokens_param: MaxTokensParam,
    stream_usage: bool,
) -> Result<Value, ProviderError> {
    let messages = request.messages.iter().map(message_json).collect::<Result<Vec<_>, _>>()?;
    let tools = request.tools.iter().map(tool_json).collect::<Vec<_>>();
    let mut body = json!({
        "model": request.model,
        "messages": messages,
        "stream": true,
    });
    body[max_tokens_param.field()] = json!(request.max_output_tokens);
    if stream_usage {
        body["stream_options"] = json!({ "include_usage": true });
    }
    if let Some(temperature) = request.temperature {
        body["temperature"] = json!(temperature);
    }
    if !tools.is_empty() {
        body["tools"] = Value::Array(tools);
        body["tool_choice"] = json!("auto");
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
    let mut value = json!({ "role": role });
    let has_image = message.content.iter().any(|part| matches!(part, ContentPart::Image { .. }));
    value["content"] = if message.role == Role::User && has_image {
        Value::Array(message.content.iter().map(content_json).collect())
    } else if message.role == Role::Assistant
        && !message.tool_calls.is_empty()
        && message.text().is_empty()
    {
        // An assistant turn that only calls tools has no content at all.
        Value::Null
    } else {
        // Plain strings are accepted by every compatible server; content-part
        // arrays are not.
        json!(message.text())
    };
    if message.role == Role::Tool {
        value["tool_call_id"] = json!(message.tool_call_id.as_ref().ok_or_else(|| {
            ProviderError::new(
                ProviderErrorKind::InvalidRequest,
                "tool message has no tool_call_id",
            )
        })?);
    }
    if !message.tool_calls.is_empty() {
        value["tool_calls"] = message
            .tool_calls
            .iter()
            .map(|call| {
                json!({
                    "id": call.id,
                    "type": "function",
                    "function": { "name": call.name, "arguments": call.arguments.to_string() }
                })
            })
            .collect();
    }
    Ok(value)
}

fn content_json(part: &ContentPart) -> Value {
    match part {
        ContentPart::Text { text } => json!({"type":"text","text":text}),
        ContentPart::Image { media_type, data } => json!({
            "type": "image_url",
            "image_url": { "url": format!("data:{media_type};base64,{data}") }
        }),
    }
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

/// Translates a Chat Completions server-sent-event byte stream into [`StreamEvent`]s.
fn openai_stream<S, B, E>(
    bytes: S,
    cancellation: CancellationToken,
    provider: String,
) -> impl Stream<Item = Result<StreamEvent, ProviderError>> + Send
where
    S: Stream<Item = Result<B, E>> + Send + 'static,
    B: AsRef<[u8]> + Send,
    E: std::fmt::Display + Send,
{
    async_stream::stream! {
        let mut events = Box::pin(bytes.eventsource());
        let mut calls = ToolCallAssembler::default();
        let mut finish_reason: Option<String> = None;
        let mut usage = None;
        let mut done = false;
        loop {
            let next = tokio::select! {
                biased;
                () = cancellation.cancelled() => {
                    yield Err(ProviderError::cancelled());
                    return;
                }
                next = events.next() => next,
            };
            let Some(next) = next else { break; };
            let event = match next {
                Ok(event) => event,
                Err(EventStreamError::Transport(error)) => {
                    yield Err(ProviderError::new(
                        ProviderErrorKind::Network,
                        format!("{provider} stream interrupted: {error}"),
                    ));
                    return;
                }
                Err(error) => {
                    yield Err(ProviderError::new(
                        ProviderErrorKind::Protocol,
                        format!("invalid {provider} event stream: {error}"),
                    ));
                    return;
                }
            };
            let data = event.data.trim();
            if data == "[DONE]" {
                done = true;
                break;
            }
            if data.is_empty() {
                continue;
            }
            let value: Value = match serde_json::from_str(data) {
                Ok(value) => value,
                Err(error) => {
                    yield Err(ProviderError::new(ProviderErrorKind::Protocol, format!("invalid stream JSON: {error}")));
                    return;
                }
            };
            if let Some(error) = value.get("error").filter(|error| !error.is_null()) {
                yield Err(stream_error(&provider, error));
                return;
            }
            if let Some(value) = value.get("usage").filter(|value| !value.is_null()) {
                usage = Some(parse_usage(value));
            }
            let Some(choice) = value.get("choices").and_then(Value::as_array).and_then(|choices| choices.first()) else {
                continue;
            };
            let delta = choice.get("delta").unwrap_or(&Value::Null);
            // `refusal` is the model's own explanation for declining; it is
            // the visible answer for that turn.
            for field in ["content", "refusal"] {
                if let Some(text) = delta.get(field).and_then(Value::as_str).filter(|text| !text.is_empty()) {
                    yield Ok(StreamEvent::TextDelta(text.to_owned()));
                }
            }
            // `reasoning_content` is DeepSeek's and others' field; OpenRouter
            // and Groq use `reasoning`.
            for field in ["reasoning_content", "reasoning"] {
                if let Some(text) = delta.get(field).and_then(Value::as_str).filter(|text| !text.is_empty()) {
                    yield Ok(StreamEvent::ReasoningDelta(text.to_owned()));
                    break;
                }
            }
            if let Some(deltas) = delta.get("tool_calls").and_then(Value::as_array) {
                for call in deltas {
                    if let Err(error) = calls.push(call) {
                        yield Err(error);
                        return;
                    }
                }
            }
            if let Some(reason) = choice.get("finish_reason").and_then(Value::as_str) {
                finish_reason = Some(reason.to_owned());
            }
        }
        if !done && finish_reason.is_none() {
            // Neither the terminator nor a finish reason arrived: the
            // connection dropped mid-answer.
            yield Err(ProviderError::new(
                ProviderErrorKind::Network,
                format!("{provider} stream ended before the response finished"),
            ));
            return;
        }
        let mut emitted_calls = false;
        for pending in calls.finish() {
            match pending.finish() {
                Ok(call) => {
                    emitted_calls = true;
                    yield Ok(StreamEvent::ToolCall(call));
                }
                Err(error) => {
                    yield Err(error);
                    return;
                }
            }
        }
        if let Some(usage) = usage {
            yield Ok(StreamEvent::Usage(usage));
        }
        match finish_reason.as_deref() {
            Some("content_filter") => {
                yield Err(ProviderError::new(
                    ProviderErrorKind::InvalidRequest,
                    format!(
                        "{provider} content filter stopped the response \
                         (finish_reason: content_filter); any tool calls from this turn must not be executed"
                    ),
                ));
            }
            Some("length") => yield Ok(StreamEvent::Done(StopReason::MaxTokens)),
            // Several servers report `stop` for a turn that called tools, and a
            // `tool_calls` reason without calls leaves nothing to run.
            _ if emitted_calls => yield Ok(StreamEvent::Done(StopReason::ToolUse)),
            _ => yield Ok(StreamEvent::Done(StopReason::EndTurn)),
        }
    }
}

/// Reassembles tool calls from deltas that may interleave several calls.
///
/// OpenAI identifies the call a delta belongs to by `index` and sends `id` and
/// `name` once. Compatible servers vary: some repeat the id and name on every
/// delta, some reuse index 0 for every parallel call, some omit the index.
#[derive(Default)]
struct ToolCallAssembler {
    calls: Vec<PendingToolCall>,
    /// The call currently receiving deltas for each wire index.
    open: BTreeMap<u64, usize>,
}

impl ToolCallAssembler {
    fn push(&mut self, delta: &Value) -> Result<(), ProviderError> {
        let index = delta.get("index").and_then(Value::as_u64);
        let id = delta.get("id").and_then(Value::as_str).filter(|id| !id.is_empty());
        let function = delta.get("function");
        let name = function
            .and_then(|function| function.get("name"))
            .and_then(Value::as_str)
            .filter(|name| !name.is_empty());
        let arguments =
            function.and_then(|function| function.get("arguments")).and_then(Value::as_str);

        let slot = match index {
            Some(index) => match self.open.get(&index).copied() {
                // A different id on a known index starts another call.
                Some(slot) if !self.calls[slot].is_other_call(id) => slot,
                _ => self.start(index),
            },
            None => match id.and_then(|id| self.calls.iter().position(|call| call.id == id)) {
                Some(slot) => slot,
                None if id.is_some() || self.calls.is_empty() => {
                    let index = self.open.keys().next_back().map_or(0, |last| last + 1);
                    self.start(index)
                }
                None => self.calls.len() - 1,
            },
        };
        let call = &mut self.calls[slot];
        if call.id.is_empty()
            && let Some(id) = id
        {
            call.id.push_str(id);
        }
        if call.name.is_empty()
            && let Some(name) = name
        {
            call.name.push_str(name);
        }
        if let Some(arguments) = arguments {
            if call.arguments.len().saturating_add(arguments.len()) > MAX_TOOL_ARGUMENT_BYTES {
                return Err(ProviderError::new(
                    ProviderErrorKind::Protocol,
                    format!(
                        "tool `{}` arguments exceed {MAX_TOOL_ARGUMENT_BYTES} bytes",
                        call.name
                    ),
                ));
            }
            call.arguments.push_str(arguments);
        }
        Ok(())
    }

    fn start(&mut self, index: u64) -> usize {
        self.calls.push(PendingToolCall { index, ..PendingToolCall::default() });
        let slot = self.calls.len() - 1;
        self.open.insert(index, slot);
        slot
    }

    /// Calls ordered by wire index, then by arrival.
    fn finish(mut self) -> Vec<PendingToolCall> {
        self.calls.sort_by_key(|call| call.index);
        self.calls
    }
}

#[derive(Default)]
struct PendingToolCall {
    index: u64,
    id: String,
    name: String,
    arguments: String,
}

impl PendingToolCall {
    fn is_other_call(&self, id: Option<&str>) -> bool {
        id.is_some_and(|id| !self.id.is_empty() && self.id != id)
    }

    fn finish(self) -> Result<ToolCall, ProviderError> {
        if self.name.is_empty() {
            return Err(ProviderError::new(
                ProviderErrorKind::Protocol,
                "incomplete tool call identity: the function name is missing",
            ));
        }
        // Some servers send no call id. The id only has to correlate the
        // result within this conversation, so a local one is sufficient.
        let id = if self.id.is_empty() { ToolCallId::new() } else { self.id.into() };
        Ok(ToolCall { id, name: self.name, arguments: parse_tool_arguments(&self.arguments) })
    }
}

/// Converts provider usage into Harness usage, whose categories are disjoint:
/// `input_tokens` excludes the tokens also counted as cache reads or writes.
///
/// OpenAI's `prompt_tokens` is the whole prompt. `prompt_tokens_details`
/// breaks out `cached_tokens` and, on models that bill cache writes,
/// `cache_write_tokens`; the two do not overlap.
/// <https://developers.openai.com/api/docs/guides/prompt-caching>
fn parse_usage(value: &Value) -> Usage {
    let prompt_tokens = value.get("prompt_tokens").and_then(Value::as_u64).unwrap_or(0);
    let cache_read_tokens = value
        .pointer("/prompt_tokens_details/cached_tokens")
        // DeepSeek reports cache hits at the top level.
        .or_else(|| value.get("prompt_cache_hit_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0)
        .min(prompt_tokens);
    let cache_write_tokens = value
        .pointer("/prompt_tokens_details/cache_write_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0)
        .min(prompt_tokens - cache_read_tokens);
    Usage {
        input_tokens: prompt_tokens - cache_read_tokens - cache_write_tokens,
        output_tokens: value.get("completion_tokens").and_then(Value::as_u64).unwrap_or(0),
        cache_read_tokens,
        cache_write_tokens,
    }
}

/// Classifies the `type` and `code` strings of an OpenAI-style error object.
fn kind_for_error(error: &Value) -> Option<ProviderErrorKind> {
    let field = |name: &str| error.get(name).and_then(Value::as_str).unwrap_or_default();
    let (error_type, code) = (field("type"), field("code"));
    let any = |needles: &[&str]| {
        needles.iter().any(|needle| error_type.contains(needle) || code.contains(needle))
    };
    if any(&["insufficient_quota", "billing", "invalid_api_key", "authentication", "permission"]) {
        // Out of credit is not a transient limit: waiting will not fix it.
        Some(ProviderErrorKind::Authentication)
    } else if any(&["rate_limit", "too_many_requests"]) {
        Some(ProviderErrorKind::RateLimited)
    } else if any(&["context_length", "invalid_request", "not_found", "content_filter"]) {
        Some(ProviderErrorKind::InvalidRequest)
    } else if any(&["server_error", "overloaded", "unavailable", "timeout", "internal"]) {
        Some(ProviderErrorKind::Server)
    } else {
        // OpenRouter and other gateways forward the upstream HTTP status here.
        error
            .get("code")
            .and_then(Value::as_u64)
            .and_then(|code| u16::try_from(code).ok())
            .and_then(|code| StatusCode::from_u16(code).ok())
            .map(http::kind_for_status)
    }
}

fn error_message(error: &Value) -> String {
    match error.get("message").and_then(Value::as_str) {
        Some(message) => http::excerpt(message),
        None => http::excerpt(&error.to_string()),
    }
}

/// Builds the error for an `error` payload received after a 200 response.
fn stream_error(provider: &str, error: &Value) -> ProviderError {
    // An unclassified mid-stream failure is the server's, not the request's.
    let kind = kind_for_error(error).unwrap_or(ProviderErrorKind::Server);
    ProviderError::new(kind, format!("{provider} stream error: {}", error_message(error)))
}

fn api_error(
    provider: &str,
    status: StatusCode,
    body: &str,
    retry_after: Option<Duration>,
) -> ProviderError {
    let parsed = serde_json::from_str::<Value>(body).ok();
    let error = parsed.as_ref().and_then(|value| value.get("error")).filter(|e| e.is_object());
    let status_kind = http::kind_for_status(status);
    let kind = match error.and_then(kind_for_error) {
        // The body may only make a rate limit more specific; a quota error
        // sent with 429 must not be retried as if it were transient.
        Some(ProviderErrorKind::Authentication) => ProviderErrorKind::Authentication,
        Some(kind) if status_kind == ProviderErrorKind::Protocol => kind,
        _ => status_kind,
    };
    let message = error.map_or_else(|| http::excerpt(body.trim()), error_message);
    let mut error =
        ProviderError::new(kind, format!("{provider} HTTP {}: {message}", status.as_u16()));
    error.retry_after = retry_after;
    error
}

#[cfg(test)]
mod usage_tests {
    use super::*;

    #[test]
    fn cache_reads_and_writes_are_subtracted_from_the_prompt() {
        let usage = parse_usage(&json!({
            "prompt_tokens": 12_000,
            "completion_tokens": 40,
            "prompt_tokens_details": {"cached_tokens": 4_000, "cache_write_tokens": 7_000},
        }));
        assert_eq!(
            usage,
            Usage {
                input_tokens: 1_000,
                output_tokens: 40,
                cache_read_tokens: 4_000,
                cache_write_tokens: 7_000,
            }
        );
        assert_eq!(usage.prompt_tokens(), 12_000);
    }

    #[test]
    fn inconsistent_cache_counts_never_underflow() {
        let usage = parse_usage(&json!({
            "prompt_tokens": 100,
            "prompt_tokens_details": {"cached_tokens": 90, "cache_write_tokens": 50},
        }));
        assert_eq!(usage.cache_read_tokens, 90);
        assert_eq!(usage.cache_write_tokens, 10);
        assert_eq!(usage.input_tokens, 0);
        assert_eq!(parse_usage(&json!({})), Usage::default());
    }
}

#[cfg(test)]
mod tests {
    use harness_core::{Message, ToolCall, ToolSpec};
    use secrecy::SecretString;

    use super::*;

    #[test]
    fn assistant_tool_arguments_are_json_strings() {
        let message = Message::assistant("working")
            .with_tool_calls(vec![ToolCall::new("read_file", json!({"path":"a.rs"}))]);
        let value = message_json(&message).unwrap();
        assert_eq!(value["tool_calls"][0]["function"]["arguments"], "{\"path\":\"a.rs\"}");
    }

    #[test]
    fn provider_can_be_constructed_without_debugging_secrets() {
        let provider =
            OpenAiProvider::new(SecretString::from("secret"), "http://localhost/").unwrap();
        assert_eq!(provider.endpoint(), "http://localhost/chat/completions");
        assert_eq!(provider.id(), "openai");
        assert_eq!(provider.max_tokens_param, MaxTokensParam::MaxTokens);

        let official =
            OpenAiProvider::new(SecretString::from("secret"), "https://api.openai.com/v1").unwrap();
        assert_eq!(official.max_tokens_param, MaxTokensParam::MaxCompletionTokens);

        let local = OpenAiProvider::compatible("lmstudio", None, "http://localhost:1234/v1")
            .unwrap()
            .with_max_tokens_param(MaxTokensParam::MaxCompletionTokens)
            .with_stream_usage(false);
        assert_eq!(local.id(), "lmstudio");
        assert_eq!(local.max_tokens_param, MaxTokensParam::MaxCompletionTokens);
        assert!(!local.stream_usage);
        assert_eq!(local.with_id("renamed").id(), "renamed");

        let error = match OpenAiProvider::compatible("custom", None, "  ") {
            Err(error) => error,
            Ok(_) => panic!("an empty base URL must be rejected"),
        };
        assert_eq!(error.kind, ProviderErrorKind::InvalidRequest);
    }

    #[test]
    fn request_body_uses_the_configured_token_field_and_usage_option() {
        let mut request = CompletionRequest::new(
            "gpt-test",
            vec![
                Message::system("be brief"),
                Message::user("hi"),
                Message::assistant("").with_tool_calls(vec![ToolCall {
                    id: "call_1".into(),
                    name: "read_file".into(),
                    arguments: json!({"path": "a.rs"}),
                }]),
                Message::tool("call_1".into(), "read_file", "contents"),
            ],
        );
        request.max_output_tokens = 512;
        request.temperature = Some(0.5);
        request.tools = vec![ToolSpec {
            name: "read_file".into(),
            description: "Read a file".into(),
            input_schema: json!({"type": "object"}),
        }];
        let body = request_body(&request, MaxTokensParam::MaxCompletionTokens, true).unwrap();
        assert_eq!(
            body,
            json!({
                "model": "gpt-test",
                "stream": true,
                "stream_options": {"include_usage": true},
                "max_completion_tokens": 512,
                "temperature": 0.5,
                "tool_choice": "auto",
                "tools": [{"type": "function", "function": {
                    "name": "read_file",
                    "description": "Read a file",
                    "parameters": {"type": "object"},
                }}],
                "messages": [
                    {"role": "system", "content": "be brief"},
                    {"role": "user", "content": "hi"},
                    {"role": "assistant", "content": null, "tool_calls": [{
                        "id": "call_1",
                        "type": "function",
                        "function": {"name": "read_file", "arguments": "{\"path\":\"a.rs\"}"},
                    }]},
                    {"role": "tool", "content": "contents", "tool_call_id": "call_1"},
                ],
            })
        );

        let body = request_body(&request, MaxTokensParam::MaxTokens, false).unwrap();
        assert_eq!(body["max_tokens"], 512);
        assert!(body.get("max_completion_tokens").is_none());
        assert!(body.get("stream_options").is_none());
    }

    #[test]
    fn images_switch_user_content_to_parts() {
        let mut message = Message::user("look");
        message
            .content
            .push(ContentPart::Image { media_type: "image/png".into(), data: "AAAA".into() });
        assert_eq!(
            message_json(&message).unwrap()["content"],
            json!([
                {"type": "text", "text": "look"},
                {"type": "image_url", "image_url": {"url": "data:image/png;base64,AAAA"}},
            ])
        );
    }

    fn chunk(value: Value) -> String {
        format!("data: {value}\n\n")
    }

    fn tool_delta(calls: Value) -> String {
        chunk(json!({"choices": [{"delta": {"tool_calls": calls}, "finish_reason": null}]}))
    }

    fn finish(reason: &str) -> String {
        format!(
            "{}data: [DONE]\n\n",
            chunk(json!({"choices": [{"delta": {}, "finish_reason": reason}]}))
        )
    }

    async fn replay(sse: &str) -> Vec<Result<StreamEvent, ProviderError>> {
        let mut events = Vec::new();
        for size in [1, 13, 4096] {
            let chunks = sse
                .as_bytes()
                .chunks(size)
                .map(|bytes| Ok::<_, std::convert::Infallible>(bytes.to_vec()))
                .collect::<Vec<_>>();
            let replayed = openai_stream(
                futures::stream::iter(chunks),
                CancellationToken::new(),
                "openai".to_owned(),
            )
            .collect::<Vec<_>>()
            .await;
            // Local ids differ per run, so only compare when none were generated.
            if size != 1 && !sse.contains("NO_ID") {
                assert_eq!(replayed, events, "chunk size {size} changed the result");
            }
            events = replayed;
        }
        events
    }

    fn calls(events: &[Result<StreamEvent, ProviderError>]) -> Vec<ToolCall> {
        events
            .iter()
            .filter_map(|event| match event {
                Ok(StreamEvent::ToolCall(call)) => Some(call.clone()),
                _ => None,
            })
            .collect()
    }

    fn call(id: &str, name: &str, arguments: Value) -> ToolCall {
        ToolCall { id: id.into(), name: name.into(), arguments }
    }

    #[tokio::test]
    async fn assembles_interleaved_parallel_tool_calls_by_index() {
        let body = [
            tool_delta(json!([
                {"index": 0, "id": "call_a", "type": "function", "function": {"name": "read_file", "arguments": ""}},
            ])),
            tool_delta(json!([{"index": 0, "function": {"arguments": "{\"path\":"}}])),
            tool_delta(json!([
                {"index": 1, "id": "call_b", "type": "function", "function": {"name": "grep", "arguments": "{\"pat"}},
            ])),
            tool_delta(json!([
                {"index": 1, "function": {"arguments": "tern\":\"x\"}"}},
                {"index": 0, "function": {"arguments": "\"a.rs\"}"}},
            ])),
            tool_delta(json!([
                {"index": 2, "id": "call_c", "function": {"name": "list", "arguments": "{}"}},
            ])),
            finish("tool_calls"),
        ]
        .concat();
        let events = replay(&body).await;
        assert_eq!(
            calls(&events),
            vec![
                call("call_a", "read_file", json!({"path": "a.rs"})),
                call("call_b", "grep", json!({"pattern": "x"})),
                call("call_c", "list", json!({})),
            ]
        );
        assert_eq!(
            events.last().unwrap().as_ref().unwrap(),
            &StreamEvent::Done(StopReason::ToolUse)
        );
    }

    #[tokio::test]
    async fn out_of_order_indices_are_emitted_in_index_order() {
        let body = [
            tool_delta(json!([{"index": 4, "id": "call_late", "function": {"name": "b", "arguments": "{}"}}])),
            tool_delta(json!([{"index": 1, "id": "call_early", "function": {"name": "a", "arguments": "{}"}}])),
            finish("tool_calls"),
        ]
        .concat();
        assert_eq!(
            calls(&replay(&body).await),
            vec![call("call_early", "a", json!({})), call("call_late", "b", json!({}))]
        );
    }

    #[tokio::test]
    async fn repeated_ids_and_names_are_not_concatenated() {
        let body = [
            tool_delta(json!([{"index": 0, "id": "call_a", "function": {"name": "read_file", "arguments": "{\"path\":"}}])),
            tool_delta(json!([{"index": 0, "id": "call_a", "function": {"name": "read_file", "arguments": "\"a.rs\"}"}}])),
            finish("tool_calls"),
        ]
        .concat();
        assert_eq!(
            calls(&replay(&body).await),
            vec![call("call_a", "read_file", json!({"path": "a.rs"}))]
        );
    }

    #[tokio::test]
    async fn a_new_id_on_a_reused_index_starts_another_call() {
        let body = [
            tool_delta(json!([{"index": 0, "id": "call_a", "function": {"name": "one", "arguments": "{\"n\":1}"}}])),
            tool_delta(json!([{"index": 0, "id": "call_b", "function": {"name": "two", "arguments": "{\"n\":"}}])),
            tool_delta(json!([{"index": 0, "function": {"arguments": "2}"}}])),
            finish("stop"),
        ]
        .concat();
        let events = replay(&body).await;
        assert_eq!(
            calls(&events),
            vec![call("call_a", "one", json!({"n": 1})), call("call_b", "two", json!({"n": 2}))]
        );
        // `stop` with tool calls still asks the caller to run them.
        assert_eq!(
            events.last().unwrap().as_ref().unwrap(),
            &StreamEvent::Done(StopReason::ToolUse)
        );
    }

    #[tokio::test]
    async fn deltas_without_an_index_follow_the_id_or_the_latest_call() {
        let body = [
            tool_delta(
                json!([{"id": "call_a", "function": {"name": "one", "arguments": "{\"n\":"}}]),
            ),
            tool_delta(json!([{"function": {"arguments": "1}"}}])),
            tool_delta(json!([{"id": "call_b", "function": {"name": "two", "arguments": "{}"}}])),
            tool_delta(json!([{"id": "call_a", "function": {"arguments": " "}}])),
            finish("tool_calls"),
        ]
        .concat();
        assert_eq!(
            calls(&replay(&body).await),
            vec![call("call_a", "one", json!({"n": 1})), call("call_b", "two", json!({}))]
        );
    }

    #[tokio::test]
    async fn missing_call_id_gets_a_local_id_and_missing_name_is_an_error() {
        // The marker in the name keeps `replay` from comparing generated ids.
        let body = [
            tool_delta(json!([{"index": 0, "function": {"name": "NO_ID", "arguments": "{}"}}])),
            finish("tool_calls"),
        ]
        .concat();
        let found = calls(&replay(&body).await);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].name, "NO_ID");
        assert!(!found[0].id.0.is_empty());

        let body = [
            tool_delta(json!([{"index": 0, "id": "call_a", "function": {"arguments": "{}"}}])),
            finish("tool_calls"),
        ]
        .concat();
        let events = replay(&body).await;
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].as_ref().unwrap_err().kind, ProviderErrorKind::Protocol);
    }

    #[tokio::test]
    async fn malformed_arguments_become_an_invalid_tool_call() {
        let body = [
            tool_delta(json!([{"index": 0, "id": "call_a", "function": {"name": "write", "arguments": "{\"path\": \"a"}}])),
            finish("length"),
        ]
        .concat();
        let events = replay(&body).await;
        let found = calls(&events);
        assert_eq!(found.len(), 1);
        assert!(crate::invalid_tool_arguments(&found[0].arguments).unwrap().contains("incomplete"));
        assert_eq!(
            events.last().unwrap().as_ref().unwrap(),
            &StreamEvent::Done(StopReason::MaxTokens)
        );
    }

    #[tokio::test]
    async fn finish_reasons_map_to_stop_reasons() {
        for (reason, expected) in [
            ("stop", StopReason::EndTurn),
            ("length", StopReason::MaxTokens),
            // No call arrived, so there is nothing for the caller to run.
            ("tool_calls", StopReason::EndTurn),
            ("function_call", StopReason::EndTurn),
            ("some_future_reason", StopReason::EndTurn),
        ] {
            let body = format!(
                "{}{}",
                chunk(json!({"choices": [{"delta": {"content": "hi"}, "finish_reason": null}]})),
                finish(reason)
            );
            let events = replay(&body).await;
            assert_eq!(
                events.last().unwrap().as_ref().unwrap(),
                &StreamEvent::Done(expected),
                "{reason}"
            );
        }

        let filtered = replay(&finish("content_filter")).await;
        let error = filtered.last().unwrap().as_ref().unwrap_err();
        assert_eq!(error.kind, ProviderErrorKind::InvalidRequest);
        assert!(error.message.contains("content_filter"), "{error}");
    }

    #[tokio::test]
    async fn reasoning_and_refusal_fields_are_streamed() {
        let body = [
            chunk(json!({"choices": [{"delta": {"reasoning": "think"}}]})),
            chunk(
                json!({"choices": [{"delta": {"reasoning_content": "more", "reasoning": "dup"}}]}),
            ),
            chunk(json!({"choices": [{"delta": {"refusal": "I can't help with that."}}]})),
            finish("stop"),
        ]
        .concat();
        let events = replay(&body).await.into_iter().collect::<Result<Vec<_>, _>>().unwrap();
        assert_eq!(
            events,
            vec![
                StreamEvent::ReasoningDelta("think".into()),
                StreamEvent::ReasoningDelta("more".into()),
                StreamEvent::TextDelta("I can't help with that.".into()),
                StreamEvent::Done(StopReason::EndTurn),
            ]
        );
    }

    #[tokio::test]
    async fn truncated_stream_is_an_error_but_a_missing_terminator_is_tolerated() {
        let partial =
            chunk(json!({"choices": [{"delta": {"content": "par"}, "finish_reason": null}]}));
        let events = replay(&partial).await;
        assert_eq!(events[0].as_ref().unwrap(), &StreamEvent::TextDelta("par".into()));
        let error = events[1].as_ref().unwrap_err();
        assert_eq!(error.kind, ProviderErrorKind::Network);
        assert!(error.retryable());

        // Some servers close the stream after the finish reason without [DONE].
        let no_terminator = format!(
            "{partial}{}",
            chunk(json!({"choices": [{"delta": {}, "finish_reason": "stop"}]}))
        );
        let events = replay(&no_terminator).await;
        assert_eq!(
            events.last().unwrap().as_ref().unwrap(),
            &StreamEvent::Done(StopReason::EndTurn)
        );
    }

    #[tokio::test]
    async fn mid_stream_errors_map_to_typed_kinds() {
        for (error, kind) in [
            (
                json!({"message": "slow down", "type": "rate_limit_exceeded"}),
                ProviderErrorKind::RateLimited,
            ),
            (
                json!({"message": "no credit", "code": "insufficient_quota"}),
                ProviderErrorKind::Authentication,
            ),
            (
                json!({"message": "bad key", "code": "invalid_api_key"}),
                ProviderErrorKind::Authentication,
            ),
            (
                json!({"message": "too long", "code": "context_length_exceeded"}),
                ProviderErrorKind::InvalidRequest,
            ),
            (json!({"message": "oops", "type": "server_error"}), ProviderErrorKind::Server),
            (json!({"message": "busy", "type": "overloaded_error"}), ProviderErrorKind::Server),
            (json!({"message": "upstream", "code": 502}), ProviderErrorKind::Server),
            (json!({"message": "upstream", "code": 429}), ProviderErrorKind::RateLimited),
            (json!({"message": "mystery"}), ProviderErrorKind::Server),
        ] {
            let events = replay(&chunk(json!({"error": error}))).await;
            assert_eq!(events.len(), 1, "{error}");
            let found = events[0].as_ref().unwrap_err();
            assert_eq!(found.kind, kind, "{error}");
            assert!(found.message.starts_with("openai stream error: "), "{found}");
        }
    }

    #[test]
    fn http_errors_are_classified_by_status_and_quota_code() {
        let status = |code: u16| StatusCode::from_u16(code).unwrap();
        let body = |error: Value| json!({"error": error}).to_string();

        let limited = api_error(
            "groq",
            status(429),
            &body(
                json!({"message": "Rate limit reached", "type": "tokens", "code": "rate_limit_exceeded"}),
            ),
            Some(Duration::from_secs(4)),
        );
        assert_eq!(limited.kind, ProviderErrorKind::RateLimited);
        assert_eq!(limited.retry_after, Some(Duration::from_secs(4)));
        assert_eq!(limited.message, "groq HTTP 429: Rate limit reached");

        let quota = api_error(
            "openai",
            status(429),
            &body(
                json!({"message": "You exceeded your current quota", "code": "insufficient_quota"}),
            ),
            None,
        );
        assert_eq!(quota.kind, ProviderErrorKind::Authentication);
        assert!(!quota.retryable());

        assert_eq!(
            api_error("openai", status(401), "", None).kind,
            ProviderErrorKind::Authentication
        );
        assert_eq!(
            api_error("openai", status(404), "{}", None).kind,
            ProviderErrorKind::InvalidRequest
        );
        assert_eq!(api_error("openai", status(422), "nope", None).message, "openai HTTP 422: nope");
        assert_eq!(
            api_error("openai", status(503), "<html>", None).kind,
            ProviderErrorKind::Server
        );
        // A 400 stays a client error even if the body mentions a server type.
        assert_eq!(
            api_error("openai", status(400), &body(json!({"type": "server_error"})), None).kind,
            ProviderErrorKind::InvalidRequest
        );
    }

    #[test]
    fn usage_categories_are_disjoint() {
        let usage = parse_usage(&json!({
            "prompt_tokens": 100,
            "completion_tokens": 20,
            "prompt_tokens_details": {"cached_tokens": 60},
        }));
        assert_eq!(
            usage,
            Usage {
                input_tokens: 40,
                output_tokens: 20,
                cache_read_tokens: 60,
                cache_write_tokens: 0
            }
        );
        let deepseek = parse_usage(&json!({
            "prompt_tokens": 50, "completion_tokens": 1, "prompt_cache_hit_tokens": 30,
        }));
        assert_eq!(deepseek.input_tokens, 20);
        assert_eq!(deepseek.cache_read_tokens, 30);
        // A nonsensical report never underflows.
        let odd = parse_usage(
            &json!({"prompt_tokens": 5, "prompt_tokens_details": {"cached_tokens": 9}}),
        );
        assert_eq!((odd.input_tokens, odd.cache_read_tokens), (0, 5));
    }

    #[tokio::test]
    async fn parses_live_sse_shape_and_waits_for_final_usage() {
        use tokio::{
            io::{AsyncReadExt, AsyncWriteExt},
            net::TcpListener,
        };

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0_u8; 8192];
            let read = socket.read(&mut request).await.unwrap();
            assert!(String::from_utf8_lossy(&request[..read]).contains("POST /chat/completions"));
            let chunks = [
                r#"data: {"choices":[{"delta":{"content":"Hello"},"finish_reason":null}]}"#,
                r#"data: {"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call-1","function":{"name":"read_file","arguments":"{\"path\":"}}]},"finish_reason":null}]}"#,
                r#"data: {"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"\"a.rs\"}"}}]},"finish_reason":null}]}"#,
                r#"data: {"choices":[{"delta":{},"finish_reason":"tool_calls"}]}"#,
                r#"data: {"choices":[],"usage":{"prompt_tokens":11,"completion_tokens":4,"prompt_tokens_details":{"cached_tokens":3}}}"#,
            ];
            let mut response = String::from(
                "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n",
            );
            for chunk in chunks {
                response.push_str(chunk);
                response.push_str("\n\n");
            }
            response.push_str("data: [DONE]\n\n");
            socket.write_all(response.as_bytes()).await.unwrap();
        });

        let provider =
            OpenAiProvider::new(SecretString::from("secret"), format!("http://{address}")).unwrap();
        let stream = provider
            .complete(CompletionRequest::new("test-model", vec![]), CancellationToken::new())
            .await
            .unwrap();
        let events =
            stream.collect::<Vec<_>>().await.into_iter().collect::<Result<Vec<_>, _>>().unwrap();
        server.await.unwrap();
        assert_eq!(events[0], StreamEvent::TextDelta("Hello".into()));
        assert!(
            matches!(&events[1], StreamEvent::ToolCall(call) if call.arguments == json!({"path":"a.rs"}))
        );
        assert_eq!(
            events[2],
            StreamEvent::Usage(Usage {
                input_tokens: 8,
                output_tokens: 4,
                cache_read_tokens: 3,
                cache_write_tokens: 0
            })
        );
        assert_eq!(events[3], StreamEvent::Done(StopReason::ToolUse));
    }
}
