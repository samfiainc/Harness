use std::{collections::BTreeMap, time::Duration};

use async_trait::async_trait;
use eventsource_stream::Eventsource;
use futures::StreamExt;
use harness_core::{ContentPart, Message, Role, ToolCall, ToolSpec, Usage};
use reqwest::{Client, StatusCode, header};
use secrecy::{ExposeSecret, SecretString};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use crate::{
    CompletionRequest, ModelProvider, ProviderError, ProviderErrorKind, ProviderStream, StopReason,
    StreamEvent,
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
        })
    }

    /// Selects the prompt-caching mode; the default is [`PromptCaching::FiveMinutes`].
    #[must_use]
    pub fn with_prompt_caching(mut self, caching: PromptCaching) -> Self {
        self.caching = caching;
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
        let response = self
            .client
            .post(self.endpoint())
            .header("x-api-key", self.api_key.expose_secret())
            .header("anthropic-version", "2023-06-01")
            .header(header::ACCEPT, "text/event-stream")
            .json(&body)
            .send()
            .await
            .map_err(|error| ProviderError::new(ProviderErrorKind::Network, error.to_string()))?;
        let status = response.status();
        if !status.is_success() {
            let message = response.text().await.unwrap_or_else(|_| "unknown API error".into());
            return Err(api_error(status, &message));
        }
        Ok(Box::pin(anthropic_stream(response, cancellation)))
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

fn anthropic_stream(
    response: reqwest::Response,
    cancellation: CancellationToken,
) -> impl futures::Stream<Item = Result<StreamEvent, ProviderError>> + Send {
    async_stream::stream! {
        let mut events = response.bytes_stream().eventsource();
        let mut pending = BTreeMap::<usize, PendingToolUse>::new();
        let mut usage = Usage::default();
        let mut usage_seen = false;
        let mut stop_reason = StopReason::EndTurn;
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
                Err(error) => {
                    yield Err(ProviderError::new(ProviderErrorKind::Network, error.to_string()));
                    return;
                }
            };
            let value: Value = match serde_json::from_str(&event.data) {
                Ok(value) => value,
                Err(error) => {
                    yield Err(ProviderError::new(ProviderErrorKind::Protocol, format!("invalid stream JSON: {error}")));
                    return;
                }
            };
            match value.get("type").and_then(Value::as_str).unwrap_or("") {
                "message_start" => {
                    if let Some(value) = value.pointer("/message/usage") {
                        merge_usage(&mut usage, value);
                        usage_seen = true;
                    }
                }
                "content_block_start" => {
                    let Some(index) = value.get("index").and_then(Value::as_u64).and_then(|index| usize::try_from(index).ok()) else {
                        yield Err(ProviderError::new(ProviderErrorKind::Protocol, "content block has no valid index"));
                        return;
                    };
                    let block = value.get("content_block").unwrap_or(&Value::Null);
                    if block.get("type").and_then(Value::as_str) == Some("tool_use") {
                        let id = block.get("id").and_then(Value::as_str).unwrap_or_default().to_owned();
                        let name = block.get("name").and_then(Value::as_str).unwrap_or_default().to_owned();
                        pending.insert(index, PendingToolUse { id, name, arguments: String::new() });
                    }
                }
                "content_block_delta" => {
                    let index = value.get("index").and_then(Value::as_u64).and_then(|index| usize::try_from(index).ok());
                    let delta = value.get("delta").unwrap_or(&Value::Null);
                    match delta.get("type").and_then(Value::as_str) {
                        Some("text_delta") => {
                            if let Some(text) = delta.get("text").and_then(Value::as_str) {
                                yield Ok(StreamEvent::TextDelta(text.to_owned()));
                            }
                        }
                        Some("thinking_delta") => {
                            if let Some(text) = delta.get("thinking").and_then(Value::as_str) {
                                yield Ok(StreamEvent::ReasoningDelta(text.to_owned()));
                            }
                        }
                        Some("input_json_delta") => {
                            let Some(index) = index else {
                                yield Err(ProviderError::new(ProviderErrorKind::Protocol, "tool delta has no valid index"));
                                return;
                            };
                            let Some(call) = pending.get_mut(&index) else {
                                yield Err(ProviderError::new(ProviderErrorKind::Protocol, "tool delta has no start block"));
                                return;
                            };
                            if let Some(fragment) = delta.get("partial_json").and_then(Value::as_str) {
                                call.arguments.push_str(fragment);
                            }
                        }
                        _ => {}
                    }
                }
                "content_block_stop" => {
                    if let Some(index) = value.get("index").and_then(Value::as_u64).and_then(|index| usize::try_from(index).ok()) {
                        if let Some(call) = pending.remove(&index) {
                            match call.finish() {
                                Ok(call) => yield Ok(StreamEvent::ToolCall(call)),
                                Err(error) => {
                                    yield Err(error);
                                    return;
                                }
                            }
                        }
                    }
                }
                "message_delta" => {
                    if let Some(reason) = value.pointer("/delta/stop_reason").and_then(Value::as_str) {
                        stop_reason = map_stop_reason(reason);
                    }
                    if let Some(value) = value.get("usage") {
                        merge_usage(&mut usage, value);
                        usage_seen = true;
                    }
                }
                "message_stop" => break,
                "error" => {
                    yield Err(ProviderError::new(ProviderErrorKind::Server, value.to_string()));
                    return;
                }
                _ => {}
            }
        }
        if !pending.is_empty() {
            yield Err(ProviderError::new(ProviderErrorKind::Protocol, "stream ended with an incomplete tool call"));
            return;
        }
        if usage_seen {
            yield Ok(StreamEvent::Usage(usage));
        }
        yield Ok(StreamEvent::Done(stop_reason));
    }
}

struct PendingToolUse {
    id: String,
    name: String,
    arguments: String,
}

impl PendingToolUse {
    fn finish(self) -> Result<ToolCall, ProviderError> {
        if self.id.is_empty() || self.name.is_empty() {
            return Err(ProviderError::new(
                ProviderErrorKind::Protocol,
                "incomplete tool-use identity",
            ));
        }
        let arguments = if self.arguments.trim().is_empty() {
            json!({})
        } else {
            serde_json::from_str(&self.arguments).map_err(|error| {
                ProviderError::new(
                    ProviderErrorKind::Protocol,
                    format!("malformed tool arguments: {error}"),
                )
            })?
        };
        Ok(ToolCall { id: self.id.into(), name: self.name, arguments })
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

fn map_stop_reason(reason: &str) -> StopReason {
    match reason {
        "tool_use" => StopReason::ToolUse,
        "max_tokens" => StopReason::MaxTokens,
        "stop_sequence" => StopReason::StopSequence,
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
    ProviderError::new(
        kind,
        format!("Anthropic HTTP {status}: {}", body.chars().take(4096).collect::<String>()),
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
