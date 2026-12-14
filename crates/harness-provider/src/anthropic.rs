use std::{collections::BTreeMap, time::Duration};

use async_trait::async_trait;
use eventsource_stream::{EventStreamError, Eventsource};
use futures::{Stream, StreamExt};
use harness_core::{ContentPart, Message, Role, ToolCall, ToolSpec, Usage};
use reqwest::{Client, StatusCode, header};
use secrecy::{ExposeSecret, SecretString};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use crate::{
    CompletionRequest, ModelProvider, ProviderError, ProviderErrorKind, ProviderStream,
    RateLimitTracker, StopReason, StreamEvent, http,
    tool_args::{MAX_TOOL_ARGUMENT_BYTES, parse_tool_arguments},
};

/// How the adapter marks the request prefix for Anthropic prompt caching.
///
/// With caching enabled the adapter places `cache_control` breakpoints on the
/// last tool definition, the last system block, and the last content block of
/// the final message. An agent loop that appends to an unchanged prefix then
/// reads the previous step's prefix from the cache instead of paying for it
/// again. Prefixes shorter than the model's minimum are silently not cached.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum PromptCaching {
    /// Send no `cache_control` markers.
    Disabled,
    /// Cache entries live five minutes and are refreshed by every read.
    #[default]
    FiveMinutes,
    /// Cache entries live one hour; writes cost more than the five-minute tier.
    OneHour,
}

impl PromptCaching {
    fn cache_control(self) -> Option<Value> {
        match self {
            Self::Disabled => None,
            Self::FiveMinutes => Some(json!({"type": "ephemeral"})),
            Self::OneHour => Some(json!({"type": "ephemeral", "ttl": "1h"})),
        }
    }
}

pub struct AnthropicProvider {
    client: Client,
    api_key: SecretString,
    base_url: String,
    caching: PromptCaching,
    rate_limits: Option<RateLimitTracker>,
}

impl AnthropicProvider {
    pub fn new(api_key: SecretString, base_url: impl Into<String>) -> Result<Self, ProviderError> {
        let client = Client::builder()
            .connect_timeout(Duration::from_secs(15))
            .user_agent(concat!("harness/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|error| ProviderError::new(ProviderErrorKind::Network, error.to_string()))?;
        Ok(Self {
            client,
            api_key,
            base_url: base_url.into().trim_end_matches('/').to_owned(),
            caching: PromptCaching::default(),
            rate_limits: None,
        })
    }

    /// Selects the prompt-caching mode; the default is [`PromptCaching::FiveMinutes`].
    #[must_use]
    pub fn with_prompt_caching(mut self, caching: PromptCaching) -> Self {
        self.caching = caching;
        self
    }

    /// Records the rate-limit headers of every response into `rate_limits`.
    #[must_use]
    pub fn with_rate_limits(mut self, rate_limits: RateLimitTracker) -> Self {
        self.rate_limits = Some(rate_limits);
        self
    }

    pub fn from_env() -> Result<Self, ProviderError> {
        let api_key = std::env::var("ANTHROPIC_API_KEY").map_err(|_| {
            ProviderError::new(ProviderErrorKind::Authentication, "ANTHROPIC_API_KEY is not set")
        })?;
        let base_url = std::env::var("ANTHROPIC_BASE_URL")
            .unwrap_or_else(|_| "https://api.anthropic.com".into());
        Self::new(SecretString::from(api_key), base_url)
    }

    fn endpoint(&self) -> String {
        format!("{}/v1/messages", self.base_url)
    }
}

#[async_trait]
impl ModelProvider for AnthropicProvider {
    fn id(&self) -> &str {
        "anthropic"
    }

    async fn complete(
        &self,
        request: CompletionRequest,
        cancellation: CancellationToken,
    ) -> Result<ProviderStream, ProviderError> {
        if cancellation.is_cancelled() {
            return Err(ProviderError::cancelled());
        }
        let body = request_body(&request, self.caching)?;
        let send = self
            .client
            .post(self.endpoint())
            .header("x-api-key", self.api_key.expose_secret())
            .header("anthropic-version", "2023-06-01")
            .header(header::ACCEPT, "text/event-stream")
            .json(&body)
            .send();
        let response = tokio::select! {
            biased;
            () = cancellation.cancelled() => return Err(ProviderError::cancelled()),
            response = send => response.map_err(|error| http::transport_error(&error))?,
        };
        http::record_rate_limits(
            self.rate_limits.as_ref(),
            http::RateLimitHeaders::Anthropic,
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
            return Err(api_error(status, &body, retry_after));
        }
        Ok(Box::pin(anthropic_stream(response.bytes_stream(), cancellation)))
    }
}

fn request_body(
    request: &CompletionRequest,
    caching: PromptCaching,
) -> Result<Value, ProviderError> {
    let mut system = Vec::new();
    let mut messages: Vec<(&'static str, Vec<Value>)> = Vec::new();
    for message in &request.messages {
        if message.role == Role::System {
            let text = message.text();
            if !text.trim().is_empty() {
                system.push(json!({"type": "text", "text": text}));
            }
            continue;
        }
        let (role, blocks) = message_blocks(message)?;
        if blocks.is_empty() {
            continue;
        }
        // The Messages API wants every tool result of one assistant turn in a
        // single user message, so consecutive same-role messages are merged.
        match messages.last_mut() {
            Some((last_role, last_blocks)) if *last_role == role => last_blocks.extend(blocks),
            _ => messages.push((role, blocks)),
        }
    }
    let mut tools = request.tools.iter().map(tool_json).collect::<Vec<_>>();

    // Cache breakpoints, in render order (tools, then system, then messages):
    // the tool list, the system prompt, and the growing conversation tail. That
    // is three of the four breakpoints the API allows per request.
    if let Some(cache_control) = caching.cache_control() {
        if let Some(tool) = tools.last_mut() {
            tool["cache_control"] = cache_control.clone();
        }
        if let Some(block) = system.last_mut() {
            block["cache_control"] = cache_control.clone();
        }
        if let Some(block) = messages.last_mut().and_then(|(_, blocks)| blocks.last_mut()) {
            block["cache_control"] = cache_control;
        }
    }

    let messages = messages
        .into_iter()
        .map(|(role, content)| json!({"role": role, "content": content}))
        .collect::<Vec<_>>();
    let mut body = json!({
        "model": request.model,
        "messages": messages,
        "max_tokens": request.max_output_tokens,
        "stream": true,
    });
    if !system.is_empty() {
        body["system"] = Value::Array(system);
    }
    if let Some(temperature) = request.temperature {
        body["temperature"] = json!(temperature);
    }
    if !tools.is_empty() {
        body["tools"] = Value::Array(tools);
    }
    Ok(body)
}

/// Converts one non-system message into its wire role and content blocks.
fn message_blocks(message: &Message) -> Result<(&'static str, Vec<Value>), ProviderError> {
    match message.role {
        Role::System => Err(ProviderError::new(
            ProviderErrorKind::InvalidRequest,
            "system messages must be handled separately",
        )),
        Role::User => Ok(("user", message.content.iter().filter_map(content_json).collect())),
        Role::Assistant => {
            let mut content = Vec::new();
            let text = message.text();
            if !text.trim().is_empty() {
                content.push(json!({"type": "text", "text": text}));
            }
            content.extend(message.tool_calls.iter().map(|call| {
                json!({"type":"tool_use","id":call.id,"name":call.name,"input":call.arguments})
            }));
            Ok(("assistant", content))
        }
        Role::Tool => {
            let call_id = message.tool_call_id.as_ref().ok_or_else(|| {
                ProviderError::new(
                    ProviderErrorKind::InvalidRequest,
                    "tool message has no tool_call_id",
                )
            })?;
            let has_image =
                message.content.iter().any(|part| matches!(part, ContentPart::Image { .. }));
            let content = if has_image {
                Value::Array(message.content.iter().filter_map(content_json).collect())
            } else {
                json!(message.text())
            };
            Ok((
                "user",
                vec![json!({
                    "type": "tool_result",
                    "tool_use_id": call_id,
                    "content": content,
                    "is_error": message.metadata.get("is_error").and_then(Value::as_bool).unwrap_or(false),
                })],
            ))
        }
    }
}

/// Serializes a content part, dropping empty text blocks the API rejects.
fn content_json(part: &ContentPart) -> Option<Value> {
    match part {
        ContentPart::Text { text } if text.is_empty() => None,
        ContentPart::Text { text } => Some(json!({"type":"text","text":text})),
        ContentPart::Image { media_type, data } => Some(json!({
            "type": "image",
            "source": {"type":"base64","media_type":media_type,"data":data},
        })),
    }
}

fn tool_json(tool: &ToolSpec) -> Value {
    json!({
        "name": tool.name,
        "description": tool.description,
        "input_schema": tool.input_schema,
    })
}

/// Translates a Messages API server-sent-event byte stream into [`StreamEvent`]s.
///
/// Generic over the byte source so recorded fixtures can be replayed in tests
/// without a socket.
fn anthropic_stream<S, B, E>(
    bytes: S,
    cancellation: CancellationToken,
) -> impl Stream<Item = Result<StreamEvent, ProviderError>> + Send
where
    S: Stream<Item = Result<B, E>> + Send + 'static,
    B: AsRef<[u8]> + Send,
    E: std::fmt::Display + Send,
{
    async_stream::stream! {
        let mut events = Box::pin(bytes.eventsource());
        let mut pending = BTreeMap::<usize, PendingToolUse>::new();
        let mut usage = Usage::default();
        let mut usage_seen = false;
        let mut stop = Stop::Reason(StopReason::EndTurn);
        let mut message_stopped = false;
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
                        format!("Anthropic stream interrupted: {error}"),
                    ));
                    return;
                }
                Err(error) => {
                    yield Err(ProviderError::new(
                        ProviderErrorKind::Protocol,
                        format!("invalid Anthropic event stream: {error}"),
                    ));
                    return;
                }
            };
            // Keep-alives and event types this adapter does not know carry
            // nothing it needs; skip them without requiring a JSON payload.
            if event.event == "ping" || event.data.trim().is_empty() {
                continue;
            }
            let value: Value = match serde_json::from_str(&event.data) {
                Ok(value) => value,
                Err(error) if is_known_event(&event.event) => {
                    yield Err(ProviderError::new(ProviderErrorKind::Protocol, format!("invalid stream JSON: {error}")));
                    return;
                }
                Err(_) => continue,
            };
            let kind = value.get("type").and_then(Value::as_str).unwrap_or(event.event.as_str());
            match kind {
                "message_start" => {
                    if let Some(value) = value.pointer("/message/usage") {
                        merge_usage(&mut usage, value);
                        usage_seen = true;
                    }
                }
                "content_block_start" => {
                    let block = value.get("content_block").unwrap_or(&Value::Null);
                    if block.get("type").and_then(Value::as_str) == Some("tool_use") {
                        let Some(index) = block_index(&value) else {
                            yield Err(ProviderError::new(ProviderErrorKind::Protocol, "content block has no valid index"));
                            return;
                        };
                        let id = block.get("id").and_then(Value::as_str).unwrap_or_default().to_owned();
                        let name = block.get("name").and_then(Value::as_str).unwrap_or_default().to_owned();
                        // Without eager input streaming the whole input can
                        // arrive here instead of in deltas.
                        let arguments = match block.get("input") {
                            Some(Value::Object(input)) if !input.is_empty() => {
                                Value::Object(input.clone()).to_string()
                            }
                            _ => String::new(),
                        };
                        let prefilled = !arguments.is_empty();
                        pending.insert(index, PendingToolUse { id, name, arguments, prefilled });
                    }
                }
                "content_block_delta" => {
                    let delta = value.get("delta").unwrap_or(&Value::Null);
                    match delta.get("type").and_then(Value::as_str) {
                        Some("text_delta") => {
                            if let Some(text) = delta.get("text").and_then(Value::as_str).filter(|text| !text.is_empty()) {
                                yield Ok(StreamEvent::TextDelta(text.to_owned()));
                            }
                        }
                        Some("thinking_delta") => {
                            if let Some(text) = delta.get("thinking").and_then(Value::as_str).filter(|text| !text.is_empty()) {
                                yield Ok(StreamEvent::ReasoningDelta(text.to_owned()));
                            }
                        }
                        Some("input_json_delta") => {
                            // Deltas for blocks this adapter does not track
                            // (server tools, for example) are not ours to assemble.
                            let Some(call) = block_index(&value).and_then(|index| pending.get_mut(&index)) else {
                                continue;
                            };
                            if let Some(fragment) = delta.get("partial_json").and_then(Value::as_str) {
                                if call.prefilled {
                                    call.arguments.clear();
                                    call.prefilled = false;
                                }
                                if call.arguments.len().saturating_add(fragment.len()) > MAX_TOOL_ARGUMENT_BYTES {
                                    yield Err(ProviderError::new(
                                        ProviderErrorKind::Protocol,
                                        format!("tool `{}` input exceeds {MAX_TOOL_ARGUMENT_BYTES} bytes", call.name),
                                    ));
                                    return;
                                }
                                call.arguments.push_str(fragment);
                            }
                        }
                        _ => {}
                    }
                }
                "content_block_stop" => {
                    if let Some(call) = block_index(&value).and_then(|index| pending.remove(&index)) {
                        match call.finish() {
                            Ok(call) => yield Ok(StreamEvent::ToolCall(call)),
                            Err(error) => {
                                yield Err(error);
                                return;
                            }
                        }
                    }
                }
                "message_delta" => {
                    if let Some(reason) = value.pointer("/delta/stop_reason").and_then(Value::as_str) {
                        stop = map_stop_reason(reason, value.pointer("/delta/stop_details"));
                    }
                    if let Some(value) = value.get("usage") {
                        merge_usage(&mut usage, value);
                        usage_seen = true;
                    }
                }
                "message_stop" => {
                    message_stopped = true;
                    break;
                }
                "error" => {
                    yield Err(stream_error(&value));
                    return;
                }
                _ => {}
            }
        }
        if !message_stopped {
            // The connection closed mid-message. Reporting `Done` here would
            // present a truncated answer as a complete one.
            yield Err(ProviderError::new(
                ProviderErrorKind::Network,
                "Anthropic stream ended before message_stop; the response is incomplete",
            ));
            return;
        }
        // A tool_use block the server never closed: surface what arrived so the
        // model is told its call was unusable.
        for (_, call) in std::mem::take(&mut pending) {
            match call.finish() {
                Ok(call) => yield Ok(StreamEvent::ToolCall(call)),
                Err(error) => {
                    yield Err(error);
                    return;
                }
            }
        }
        if usage_seen {
            yield Ok(StreamEvent::Usage(usage));
        }
        match stop {
            Stop::Reason(reason) => yield Ok(StreamEvent::Done(reason)),
            Stop::Refusal(message) => {
                yield Err(ProviderError::new(ProviderErrorKind::InvalidRequest, message));
            }
        }
    }
}

fn is_known_event(event: &str) -> bool {
    matches!(
        event,
        "" | "message"
            | "message_start"
            | "content_block_start"
            | "content_block_delta"
            | "content_block_stop"
            | "message_delta"
            | "message_stop"
            | "error"
    )
}

fn block_index(value: &Value) -> Option<usize> {
    value.get("index").and_then(Value::as_u64).and_then(|index| usize::try_from(index).ok())
}

struct PendingToolUse {
    id: String,
    name: String,
    arguments: String,
    /// The arguments came from `content_block_start` and are replaced, not
    /// extended, by the first delta.
    prefilled: bool,
}

impl PendingToolUse {
    fn finish(self) -> Result<ToolCall, ProviderError> {
        if self.id.is_empty() || self.name.is_empty() {
            // Without an id the result cannot be correlated, so there is no
            // way to hand this call back to the model.
            return Err(ProviderError::new(
                ProviderErrorKind::Protocol,
                "incomplete tool-use identity",
            ));
        }
        Ok(ToolCall {
            id: self.id.into(),
            name: self.name,
            arguments: parse_tool_arguments(&self.arguments),
        })
    }
}

fn merge_usage(usage: &mut Usage, value: &Value) {
    if let Some(input) = value.get("input_tokens").and_then(Value::as_u64) {
        usage.input_tokens = input;
    }
    if let Some(output) = value.get("output_tokens").and_then(Value::as_u64) {
        usage.output_tokens = output;
    }
    if let Some(cache_read) = value.get("cache_read_input_tokens").and_then(Value::as_u64) {
        usage.cache_read_tokens = cache_read;
    }
    if let Some(cache_write) = value.get("cache_creation_input_tokens").and_then(Value::as_u64) {
        usage.cache_write_tokens = cache_write;
    }
}

/// How a message ended, before it is turned into the final stream item.
enum Stop {
    Reason(StopReason),
    /// The model declined; carried as an error because [`StopReason`] has no
    /// variant that would stop a caller from treating the turn as an answer.
    Refusal(String),
}

fn map_stop_reason(reason: &str, details: Option<&Value>) -> Stop {
    match reason {
        "end_turn" => Stop::Reason(StopReason::EndTurn),
        "tool_use" => Stop::Reason(StopReason::ToolUse),
        // Running out of context window ends the output early just as the
        // requested token limit does.
        "max_tokens" | "model_context_window_exceeded" => Stop::Reason(StopReason::MaxTokens),
        "stop_sequence" => Stop::Reason(StopReason::StopSequence),
        "refusal" => Stop::Refusal(refusal_message(details)),
        "pause_turn" => {
            // Only server-side tool loops pause, and this adapter declares
            // none. Treat it as the end of the turn rather than failing.
            tracing::warn!(stop_reason = reason, "Anthropic paused the turn; ending it");
            Stop::Reason(StopReason::EndTurn)
        }
        other => {
            tracing::debug!(stop_reason = other, "unknown Anthropic stop reason; ending the turn");
            Stop::Reason(StopReason::EndTurn)
        }
    }
}

fn refusal_message(details: Option<&Value>) -> String {
    let field = |name: &str| {
        details.and_then(|details| details.get(name)).and_then(Value::as_str).map(http::excerpt)
    };
    let mut message = String::from("the model declined this request (stop_reason: refusal");
    if let Some(category) = field("category") {
        message.push_str(", category: ");
        message.push_str(&category);
    }
    message.push(')');
    if let Some(explanation) = field("explanation") {
        message.push_str(": ");
        message.push_str(&explanation);
    }
    message.push_str("; any tool calls from this turn must not be executed");
    message
}

/// Maps an `error.type` from the API to a kind, when the type is recognised.
fn kind_for_error_type(error_type: &str) -> Option<ProviderErrorKind> {
    match error_type {
        "authentication_error" | "permission_error" | "billing_error" => {
            Some(ProviderErrorKind::Authentication)
        }
        "rate_limit_error" => Some(ProviderErrorKind::RateLimited),
        "overloaded_error" | "api_error" | "timeout_error" | "conflict_error" => {
            Some(ProviderErrorKind::Server)
        }
        "invalid_request_error" | "not_found_error" | "request_too_large" => {
            Some(ProviderErrorKind::InvalidRequest)
        }
        _ => None,
    }
}

fn error_text(error_type: Option<&str>, message: &str, request_id: Option<&str>) -> String {
    let mut text = error_type.unwrap_or("error").to_owned();
    if !message.is_empty() {
        text.push_str(": ");
        text.push_str(&http::excerpt(message));
    }
    if let Some(request_id) = request_id {
        text.push_str(" (request ");
        text.push_str(&http::excerpt(request_id));
        text.push(')');
    }
    text
}

/// Builds the error for a non-success HTTP response.
///
/// The body's `error.type` decides the kind when present, because it is more
/// precise than the status: an overloaded API answers 529 from the endpoint but
/// proxies in front of it often rewrite that to 500 or 503.
fn api_error(status: StatusCode, body: &str, retry_after: Option<Duration>) -> ProviderError {
    let parsed = serde_json::from_str::<Value>(body).ok();
    let pointer = |path: &str| parsed.as_ref().and_then(|value| value.pointer(path)?.as_str());
    let error_type = pointer("/error/type");
    let message = pointer("/error/message").unwrap_or(body);
    let kind =
        error_type.and_then(kind_for_error_type).unwrap_or_else(|| http::kind_for_status(status));
    let mut error = ProviderError::new(
        kind,
        format!(
            "Anthropic HTTP {}: {}",
            status.as_u16(),
            error_text(error_type, message.trim(), pointer("/request_id"))
        ),
    );
    error.retry_after = retry_after;
    error
}

/// Builds the error for an `error` event received after a 200 response.
fn stream_error(value: &Value) -> ProviderError {
    let error_type = value.pointer("/error/type").and_then(Value::as_str);
    let message = value.pointer("/error/message").and_then(Value::as_str).unwrap_or_default();
    let request_id = value.get("request_id").and_then(Value::as_str);
    // An unrecognised mid-stream failure is the server's, not the request's.
    let kind = error_type.and_then(kind_for_error_type).unwrap_or(ProviderErrorKind::Server);
    ProviderError::new(
        kind,
        format!("Anthropic stream error: {}", error_text(error_type, message, request_id)),
    )
}

#[cfg(test)]
mod tests {
    use secrecy::SecretString;

    use super::*;

    #[test]
    fn serializes_native_tool_use_and_tool_results() {
        let assistant = Message::assistant("checking")
            .with_tool_calls(vec![ToolCall::new("read_file", json!({"path":"a.rs"}))]);
        let (role, blocks) = message_blocks(&assistant).unwrap();
        assert_eq!(role, "assistant");
        assert_eq!(blocks[1]["type"], "tool_use");
        let tool = Message::tool("call-1".into(), "read_file", "contents");
        let (role, blocks) = message_blocks(&tool).unwrap();
        assert_eq!(role, "user");
        assert_eq!(blocks[0]["type"], "tool_result");
    }

    fn tool(name: &str) -> ToolSpec {
        ToolSpec {
            name: name.into(),
            description: format!("{name} tool"),
            input_schema: json!({"type": "object"}),
        }
    }

    fn agent_loop_request() -> CompletionRequest {
        let call = ToolCall {
            id: "toolu_1".into(),
            name: "read_file".into(),
            arguments: json!({"path": "a.rs"}),
        };
        let mut request = CompletionRequest::new(
            "claude-test",
            vec![
                Message::system("You are a coding agent."),
                Message::user("Fix the bug"),
                Message::assistant("Reading").with_tool_calls(vec![call]),
                Message::tool("toolu_1".into(), "read_file", "fn main() {}"),
            ],
        );
        request.max_output_tokens = 1024;
        request.tools = vec![tool("read_file"), tool("write_file")];
        request
    }

    #[test]
    fn places_cache_breakpoints_on_tools_system_and_conversation_tail() {
        let body = request_body(&agent_loop_request(), PromptCaching::FiveMinutes).unwrap();
        assert_eq!(
            body,
            json!({
                "model": "claude-test",
                "max_tokens": 1024,
                "stream": true,
                "system": [{
                    "type": "text",
                    "text": "You are a coding agent.",
                    "cache_control": {"type": "ephemeral"},
                }],
                "tools": [
                    {
                        "name": "read_file",
                        "description": "read_file tool",
                        "input_schema": {"type": "object"},
                    },
                    {
                        "name": "write_file",
                        "description": "write_file tool",
                        "input_schema": {"type": "object"},
                        "cache_control": {"type": "ephemeral"},
                    },
                ],
                "messages": [
                    {"role": "user", "content": [{"type": "text", "text": "Fix the bug"}]},
                    {"role": "assistant", "content": [
                        {"type": "text", "text": "Reading"},
                        {
                            "type": "tool_use",
                            "id": "toolu_1",
                            "name": "read_file",
                            "input": {"path": "a.rs"},
                        },
                    ]},
                    {"role": "user", "content": [{
                        "type": "tool_result",
                        "tool_use_id": "toolu_1",
                        "content": "fn main() {}",
                        "is_error": false,
                        "cache_control": {"type": "ephemeral"},
                    }]},
                ],
            })
        );
    }

    fn count_breakpoints(value: &Value) -> usize {
        match value {
            Value::Object(map) => {
                usize::from(map.contains_key("cache_control"))
                    + map.values().map(count_breakpoints).sum::<usize>()
            }
            Value::Array(items) => items.iter().map(count_breakpoints).sum(),
            _ => 0,
        }
    }

    #[test]
    fn never_exceeds_the_breakpoint_limit_and_moves_the_tail_marker() {
        let mut request = agent_loop_request();
        for step in 0..20 {
            request.messages.push(Message::assistant(format!("step {step}")));
            request.messages.push(Message::user("continue"));
            let body = request_body(&request, PromptCaching::FiveMinutes).unwrap();
            assert_eq!(count_breakpoints(&body), 3);
            let messages = body["messages"].as_array().unwrap();
            let last = messages.last().unwrap()["content"].as_array().unwrap().last().unwrap();
            assert_eq!(last["cache_control"], json!({"type": "ephemeral"}));
            // Only the final message carries a marker; earlier ones stay byte-stable.
            assert_eq!(count_breakpoints(&json!(messages[..messages.len() - 1])), 0);
        }
    }

    #[test]
    fn one_hour_caching_sets_the_ttl_and_disabled_sends_no_markers() {
        let body = request_body(&agent_loop_request(), PromptCaching::OneHour).unwrap();
        assert_eq!(body["system"][0]["cache_control"], json!({"type": "ephemeral", "ttl": "1h"}));
        assert_eq!(count_breakpoints(&body), 3);

        let body = request_body(&agent_loop_request(), PromptCaching::Disabled).unwrap();
        assert_eq!(count_breakpoints(&body), 0);
        assert_eq!(body["system"], json!([{"type": "text", "text": "You are a coding agent."}]));
    }

    #[test]
    fn caching_without_system_or_tools_marks_only_the_last_message() {
        let request = CompletionRequest::new("claude-test", vec![Message::user("hello")]);
        let body = request_body(&request, PromptCaching::FiveMinutes).unwrap();
        assert!(body.get("system").is_none());
        assert!(body.get("tools").is_none());
        assert_eq!(count_breakpoints(&body), 1);
        assert_eq!(
            body["messages"][0]["content"][0]["cache_control"],
            json!({"type": "ephemeral"})
        );

        let empty = CompletionRequest::new("claude-test", vec![]);
        assert_eq!(
            count_breakpoints(&request_body(&empty, PromptCaching::FiveMinutes).unwrap()),
            0
        );
    }

    #[test]
    fn parallel_tool_results_share_one_user_message() {
        let calls = vec![
            ToolCall { id: "toolu_1".into(), name: "read_file".into(), arguments: json!({}) },
            ToolCall { id: "toolu_2".into(), name: "read_file".into(), arguments: json!({}) },
        ];
        let mut failed = Message::tool("toolu_2".into(), "read_file", "no such file");
        failed.metadata = json!({"is_error": true});
        let request = CompletionRequest::new(
            "claude-test",
            vec![
                Message::user("go"),
                Message::assistant("").with_tool_calls(calls),
                Message::tool("toolu_1".into(), "read_file", "one"),
                failed,
            ],
        );
        let body = request_body(&request, PromptCaching::Disabled).unwrap();
        let messages = body["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 3);
        // An assistant turn without text sends only its tool_use blocks.
        assert_eq!(messages[1]["content"].as_array().unwrap().len(), 2);
        assert_eq!(
            messages[2],
            json!({"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "toolu_1", "content": "one", "is_error": false},
                {"type": "tool_result", "tool_use_id": "toolu_2", "content": "no such file", "is_error": true},
            ]})
        );
    }

    #[test]
    fn empty_text_blocks_and_empty_messages_are_not_sent() {
        let mut user = Message::user("");
        user.content
            .push(ContentPart::Image { media_type: "image/png".into(), data: "AAAA".into() });
        let request = CompletionRequest::new(
            "claude-test",
            vec![Message::system("  "), Message::assistant(""), user],
        );
        let body = request_body(&request, PromptCaching::Disabled).unwrap();
        assert!(body.get("system").is_none());
        assert_eq!(
            body["messages"],
            json!([{"role": "user", "content": [{
                "type": "image",
                "source": {"type": "base64", "media_type": "image/png", "data": "AAAA"},
            }]}])
        );
    }

    #[test]
    fn tool_message_without_a_call_id_is_rejected() {
        let mut message = Message::tool("toolu_1".into(), "read_file", "x");
        message.tool_call_id = None;
        let request = CompletionRequest::new("claude-test", vec![message]);
        let error = request_body(&request, PromptCaching::Disabled).unwrap_err();
        assert_eq!(error.kind, ProviderErrorKind::InvalidRequest);
    }

    const CACHED_TOOL_TURN: &str = include_str!("../tests/fixtures/anthropic/cached_tool_turn.sse");
    const OVERLOADED_MID_STREAM: &str =
        include_str!("../tests/fixtures/anthropic/overloaded_mid_stream.sse");
    const TRUNCATED_TOOL_INPUT: &str =
        include_str!("../tests/fixtures/anthropic/truncated_tool_input.sse");
    const REFUSAL: &str = include_str!("../tests/fixtures/anthropic/refusal.sse");

    /// Replays an SSE transcript through the parser in `chunk`-byte pieces.
    async fn replay_chunked(sse: &str, chunk: usize) -> Vec<Result<StreamEvent, ProviderError>> {
        let chunks = sse
            .as_bytes()
            .chunks(chunk)
            .map(|bytes| Ok::<_, std::convert::Infallible>(bytes.to_vec()))
            .collect::<Vec<_>>();
        anthropic_stream(futures::stream::iter(chunks), CancellationToken::new()).collect().await
    }

    async fn replay(sse: &str) -> Vec<Result<StreamEvent, ProviderError>> {
        replay_chunked(sse, 4096).await
    }

    fn event(value: Value) -> String {
        format!("data: {value}\n\n")
    }

    /// A minimal complete message that ends with the given stop reason.
    fn message_ending_with(stop_reason: &str) -> String {
        [
            json!({"type": "message_start", "message": {"usage": {"input_tokens": 1}}}),
            json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "ok"}}),
            json!({"type": "message_delta", "delta": {"stop_reason": stop_reason}, "usage": {"output_tokens": 2}}),
            json!({"type": "message_stop"}),
        ]
        .into_iter()
        .map(event)
        .collect()
    }

    #[tokio::test]
    async fn fixture_reports_cache_usage_and_ignores_pings_and_unknown_events() {
        for chunk in [1, 7, 64, 4096] {
            let events = replay_chunked(CACHED_TOOL_TURN, chunk)
                .await
                .into_iter()
                .collect::<Result<Vec<_>, _>>()
                .unwrap();
            assert_eq!(
                events,
                vec![
                    StreamEvent::ReasoningDelta("Need the file.".into()),
                    StreamEvent::TextDelta("I'll read ".into()),
                    StreamEvent::TextDelta("the file.".into()),
                    StreamEvent::ToolCall(ToolCall {
                        id: "toolu_01A".into(),
                        name: "read_file".into(),
                        arguments: json!({"path": "src/main.rs"}),
                    }),
                    StreamEvent::Usage(Usage {
                        input_tokens: 12,
                        output_tokens: 58,
                        cache_read_tokens: 9120,
                        cache_write_tokens: 340,
                    }),
                    StreamEvent::Done(StopReason::ToolUse),
                ],
                "chunk size {chunk}"
            );
        }
    }

    #[tokio::test]
    async fn fixture_mid_stream_overload_is_a_retryable_server_error() {
        let mut events = replay(OVERLOADED_MID_STREAM).await;
        assert_eq!(events.len(), 2);
        assert_eq!(events.remove(0).unwrap(), StreamEvent::TextDelta("Partial".into()));
        let error = events.remove(0).unwrap_err();
        assert_eq!(error.kind, ProviderErrorKind::Server);
        assert!(error.retryable());
        assert!(error.message.contains("overloaded_error: Overloaded"), "{error}");
        assert!(error.message.contains("req_011"), "{error}");
    }

    #[tokio::test]
    async fn fixture_truncated_tool_input_becomes_an_invalid_tool_call() {
        let events =
            replay(TRUNCATED_TOOL_INPUT).await.into_iter().collect::<Result<Vec<_>, _>>().unwrap();
        assert_eq!(events.len(), 3);
        let StreamEvent::ToolCall(call) = &events[0] else { panic!("expected a tool call") };
        assert_eq!(call.id, "toolu_01B".into());
        assert_eq!(call.name, "write_file");
        let error = crate::invalid_tool_arguments(&call.arguments).unwrap();
        assert!(error.contains("incomplete JSON"), "{error}");
        assert_eq!(
            events[1],
            StreamEvent::Usage(Usage { input_tokens: 40, output_tokens: 64, ..Usage::default() })
        );
        assert_eq!(events[2], StreamEvent::Done(StopReason::MaxTokens));
    }

    #[tokio::test]
    async fn fixture_refusal_reports_usage_then_a_non_retryable_error() {
        let mut events = replay(REFUSAL).await;
        assert_eq!(events.len(), 2);
        assert_eq!(
            events.remove(0).unwrap(),
            StreamEvent::Usage(Usage { input_tokens: 18, output_tokens: 3, ..Usage::default() })
        );
        let error = events.remove(0).unwrap_err();
        assert_eq!(error.kind, ProviderErrorKind::InvalidRequest);
        assert!(!error.retryable());
        assert!(error.message.contains("category: cyber"), "{error}");
        assert!(error.message.contains("This request was declined."), "{error}");
    }

    #[tokio::test]
    async fn maps_every_documented_stop_reason() {
        for (reason, expected) in [
            ("end_turn", StopReason::EndTurn),
            ("tool_use", StopReason::ToolUse),
            ("max_tokens", StopReason::MaxTokens),
            ("model_context_window_exceeded", StopReason::MaxTokens),
            ("stop_sequence", StopReason::StopSequence),
            ("pause_turn", StopReason::EndTurn),
            ("some_future_reason", StopReason::EndTurn),
        ] {
            let events = replay(&message_ending_with(reason)).await;
            assert_eq!(
                events.last().unwrap().as_ref().unwrap(),
                &StreamEvent::Done(expected),
                "stop reason {reason}"
            );
        }
        let refusal = replay(&message_ending_with("refusal")).await;
        let error = refusal.last().unwrap().as_ref().unwrap_err();
        assert_eq!(error.kind, ProviderErrorKind::InvalidRequest);
        assert!(error.message.contains("stop_reason: refusal)"), "{error}");
    }

    #[tokio::test]
    async fn stream_that_closes_before_message_stop_is_not_reported_as_done() {
        let complete = message_ending_with("end_turn");
        let truncated = complete.replace(&event(json!({"type": "message_stop"})), "");
        let events = replay(&truncated).await;
        assert_eq!(events[0].as_ref().unwrap(), &StreamEvent::TextDelta("ok".into()));
        let error = events.last().unwrap().as_ref().unwrap_err();
        assert_eq!(error.kind, ProviderErrorKind::Network);
        assert!(error.message.contains("before message_stop"), "{error}");
        assert!(!events.iter().any(|event| matches!(event, Ok(StreamEvent::Done(_)))));

        let empty = replay("").await;
        assert_eq!(empty.len(), 1);
        assert_eq!(empty[0].as_ref().unwrap_err().kind, ProviderErrorKind::Network);
    }

    #[tokio::test]
    async fn mid_stream_errors_map_to_typed_kinds() {
        for (error_type, kind) in [
            ("overloaded_error", ProviderErrorKind::Server),
            ("api_error", ProviderErrorKind::Server),
            ("timeout_error", ProviderErrorKind::Server),
            ("rate_limit_error", ProviderErrorKind::RateLimited),
            ("authentication_error", ProviderErrorKind::Authentication),
            ("permission_error", ProviderErrorKind::Authentication),
            ("billing_error", ProviderErrorKind::Authentication),
            ("invalid_request_error", ProviderErrorKind::InvalidRequest),
            ("not_found_error", ProviderErrorKind::InvalidRequest),
            ("request_too_large", ProviderErrorKind::InvalidRequest),
            ("some_future_error", ProviderErrorKind::Server),
        ] {
            let body = event(json!({
                "type": "error",
                "error": {"type": error_type, "message": "details"},
            }));
            let events = replay(&body).await;
            assert_eq!(events.len(), 1, "{error_type}");
            let error = events[0].as_ref().unwrap_err();
            assert_eq!(error.kind, kind, "{error_type}");
            assert!(error.message.contains(error_type), "{error}");
        }
    }

    #[tokio::test]
    async fn unknown_events_are_skipped_but_corrupt_known_events_fail() {
        let body = format!(
            "event: ping\ndata: not json\n\nevent: vendor_extension\ndata: also not json\n\n{}",
            message_ending_with("end_turn")
        );
        let events = replay(&body).await.into_iter().collect::<Result<Vec<_>, _>>().unwrap();
        assert_eq!(events.last(), Some(&StreamEvent::Done(StopReason::EndTurn)));

        let corrupt = replay("event: content_block_delta\ndata: {\"type\":\n\n").await;
        assert_eq!(corrupt.len(), 1);
        assert_eq!(corrupt[0].as_ref().unwrap_err().kind, ProviderErrorKind::Protocol);
    }

    #[tokio::test]
    async fn transport_failure_mid_stream_is_a_network_error() {
        let first = event(json!({
            "type": "content_block_delta",
            "index": 0,
            "delta": {"type": "text_delta", "text": "partial"},
        }));
        let chunks: Vec<Result<Vec<u8>, &str>> =
            vec![Ok(first.into_bytes()), Err("connection reset by peer")];
        let events = anthropic_stream(futures::stream::iter(chunks), CancellationToken::new())
            .collect::<Vec<_>>()
            .await;
        assert_eq!(events[0].as_ref().unwrap(), &StreamEvent::TextDelta("partial".into()));
        let error = events[1].as_ref().unwrap_err();
        assert_eq!(error.kind, ProviderErrorKind::Network);
        assert!(error.message.contains("connection reset by peer"), "{error}");
        assert_eq!(events.len(), 2);
    }

    #[tokio::test]
    async fn tool_blocks_are_assembled_across_interleaved_and_unusual_shapes() {
        let body: String = [
            // Whole input delivered with the block start, as without eager streaming.
            json!({"type": "content_block_start", "index": 0, "content_block": {
                "type": "tool_use", "id": "toolu_a", "name": "list", "input": {"dir": "."}}}),
            json!({"type": "content_block_start", "index": 1, "content_block": {
                "type": "tool_use", "id": "toolu_b", "name": "read", "input": {}}}),
            // A server-tool block this adapter does not assemble.
            json!({"type": "content_block_start", "index": 2, "content_block": {
                "type": "server_tool_use", "id": "srvtoolu_c", "name": "web_search"}}),
            json!({"type": "content_block_delta", "index": 2, "delta": {
                "type": "input_json_delta", "partial_json": "{\"query\":\"x\"}"}}),
            json!({"type": "content_block_delta", "index": 1, "delta": {
                "type": "input_json_delta", "partial_json": "{\"path\":"}}),
            json!({"type": "content_block_stop", "index": 0}),
            json!({"type": "content_block_stop", "index": 2}),
            json!({"type": "content_block_delta", "index": 1, "delta": {
                "type": "input_json_delta", "partial_json": "\"b.rs\"}"}}),
            // Block 1 is never closed; message_stop still surfaces it.
            json!({"type": "message_delta", "delta": {"stop_reason": "tool_use"}}),
            json!({"type": "message_stop"}),
        ]
        .into_iter()
        .map(event)
        .collect();
        let events = replay(&body).await.into_iter().collect::<Result<Vec<_>, _>>().unwrap();
        assert_eq!(
            events,
            vec![
                StreamEvent::ToolCall(ToolCall {
                    id: "toolu_a".into(),
                    name: "list".into(),
                    arguments: json!({"dir": "."}),
                }),
                StreamEvent::ToolCall(ToolCall {
                    id: "toolu_b".into(),
                    name: "read".into(),
                    arguments: json!({"path": "b.rs"}),
                }),
                StreamEvent::Done(StopReason::ToolUse),
            ]
        );
    }

    #[tokio::test]
    async fn tool_block_without_an_id_is_a_protocol_error() {
        let body: String = [
            json!({"type": "content_block_start", "index": 0, "content_block": {
                "type": "tool_use", "name": "read"}}),
            json!({"type": "content_block_stop", "index": 0}),
        ]
        .into_iter()
        .map(event)
        .collect();
        let events = replay(&body).await;
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].as_ref().unwrap_err().kind, ProviderErrorKind::Protocol);
    }

    #[test]
    fn http_errors_prefer_the_body_error_type_over_the_status() {
        let status = |code: u16| StatusCode::from_u16(code).unwrap();
        let body = |error_type: &str| {
            json!({
                "type": "error",
                "error": {"type": error_type, "message": "details"},
                "request_id": "req_42",
            })
            .to_string()
        };

        let overloaded = api_error(status(529), &body("overloaded_error"), None);
        assert_eq!(overloaded.kind, ProviderErrorKind::Server);
        assert!(overloaded.retryable());
        assert_eq!(
            overloaded.message,
            "Anthropic HTTP 529: overloaded_error: details (request req_42)"
        );

        // 529 from a proxy with no JSON body is still a retryable server error.
        let bare = api_error(status(529), "upstream overloaded", None);
        assert_eq!(bare.kind, ProviderErrorKind::Server);
        assert_eq!(bare.message, "Anthropic HTTP 529: error: upstream overloaded");

        // A gateway that rewrote the status does not hide the real cause.
        assert_eq!(
            api_error(status(400), &body("overloaded_error"), None).kind,
            ProviderErrorKind::Server
        );
        assert_eq!(
            api_error(status(500), &body("rate_limit_error"), None).kind,
            ProviderErrorKind::RateLimited
        );
        assert_eq!(
            api_error(status(401), &body("authentication_error"), None).kind,
            ProviderErrorKind::Authentication
        );
        assert_eq!(
            api_error(status(402), &body("billing_error"), None).kind,
            ProviderErrorKind::Authentication
        );
        assert_eq!(
            api_error(status(404), &body("not_found_error"), None).kind,
            ProviderErrorKind::InvalidRequest
        );
        assert_eq!(
            api_error(status(413), &body("request_too_large"), None).kind,
            ProviderErrorKind::InvalidRequest
        );
        // Unknown types fall back to the status.
        assert_eq!(
            api_error(status(429), &body("some_future_error"), None).kind,
            ProviderErrorKind::RateLimited
        );

        let limited =
            api_error(status(429), &body("rate_limit_error"), Some(Duration::from_secs(7)));
        assert_eq!(limited.retry_after, Some(Duration::from_secs(7)));
    }

    #[tokio::test]
    async fn overloaded_response_carries_retry_after_from_the_headers() {
        use tokio::{
            io::{AsyncReadExt, AsyncWriteExt},
            net::TcpListener,
        };

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0_u8; 8192];
            let _ = socket.read(&mut request).await.unwrap();
            let body =
                r#"{"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}"#;
            let response = format!(
                "HTTP/1.1 529 Overloaded\r\ncontent-type: application/json\r\nretry-after: 3\r\nanthropic-ratelimit-requests-remaining: 7\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            socket.write_all(response.as_bytes()).await.unwrap();
        });
        let tracker = RateLimitTracker::new();
        let provider =
            AnthropicProvider::new(SecretString::from("secret"), format!("http://{address}"))
                .unwrap()
                .with_rate_limits(tracker.clone());
        let error = match provider
            .complete(CompletionRequest::new("test-model", vec![]), CancellationToken::new())
            .await
        {
            Err(error) => error,
            Ok(_) => panic!("an overloaded response must not produce a stream"),
        };
        server.await.unwrap();
        let snapshot = tracker.snapshot("anthropic", "test-model").unwrap();
        assert_eq!(snapshot.requests.unwrap().remaining, Some(7));
        assert_eq!(snapshot.retry_after, Some(Duration::from_secs(3)));
        assert_eq!(error.kind, ProviderErrorKind::Server);
        assert_eq!(error.retry_after, Some(Duration::from_secs(3)));
        assert!(error.message.contains("HTTP 529: overloaded_error: Overloaded"), "{error}");
    }

    #[tokio::test]
    async fn connection_failure_is_a_retryable_network_error() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        drop(listener);
        let provider =
            AnthropicProvider::new(SecretString::from("secret"), format!("http://{address}"))
                .unwrap();
        let error = match provider
            .complete(CompletionRequest::new("test-model", vec![]), CancellationToken::new())
            .await
        {
            Err(error) => error,
            Ok(_) => panic!("a refused connection must not produce a stream"),
        };
        assert_eq!(error.kind, ProviderErrorKind::Network);
        assert!(error.retryable());
    }

    #[tokio::test]
    async fn parses_fragmented_tool_use_and_cache_usage() {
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
            assert!(String::from_utf8_lossy(&request[..read]).contains("POST /v1/messages"));
            let chunks = [
                r#"data: {"type":"message_start","message":{"usage":{"input_tokens":10,"cache_read_input_tokens":4,"cache_creation_input_tokens":2}}}"#,
                r#"data: {"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#,
                r#"data: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Checking"}}"#,
                r#"data: {"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"tool-1","name":"read_file"}}"#,
                r#"data: {"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"{\"path\":"}}"#,
                r#"data: {"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"\"a.rs\"}"}}"#,
                r#"data: {"type":"content_block_stop","index":1}"#,
                r#"data: {"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":7}}"#,
                r#"data: {"type":"message_stop"}"#,
            ];
            let mut response = String::from(
                "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n",
            );
            for chunk in chunks {
                response.push_str(chunk);
                response.push_str("\n\n");
            }
            socket.write_all(response.as_bytes()).await.unwrap();
        });
        let provider =
            AnthropicProvider::new(SecretString::from("secret"), format!("http://{address}"))
                .unwrap();
        let stream = provider
            .complete(CompletionRequest::new("test-model", vec![]), CancellationToken::new())
            .await
            .unwrap();
        let events =
            stream.collect::<Vec<_>>().await.into_iter().collect::<Result<Vec<_>, _>>().unwrap();
        server.await.unwrap();
        assert_eq!(events[0], StreamEvent::TextDelta("Checking".into()));
        assert!(
            matches!(&events[1], StreamEvent::ToolCall(call) if call.arguments == json!({"path":"a.rs"}))
        );
        assert_eq!(
            events[2],
            StreamEvent::Usage(Usage {
                input_tokens: 10,
                output_tokens: 7,
                cache_read_tokens: 4,
                cache_write_tokens: 2
            })
        );
        assert_eq!(events[3], StreamEvent::Done(StopReason::ToolUse));
    }
}
