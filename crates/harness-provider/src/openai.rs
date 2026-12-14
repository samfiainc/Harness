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

pub struct OpenAiProvider {
    client: Client,
    api_key: SecretString,
    base_url: String,
}

impl OpenAiProvider {
    pub fn new(api_key: SecretString, base_url: impl Into<String>) -> Result<Self, ProviderError> {
        let client = Client::builder()
            .connect_timeout(Duration::from_secs(15))
            .user_agent(concat!("harness/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|error| ProviderError::new(ProviderErrorKind::Network, error.to_string()))?;
        Ok(Self { client, api_key, base_url: base_url.into().trim_end_matches('/').to_owned() })
    }

    pub fn from_env() -> Result<Self, ProviderError> {
        let api_key = std::env::var("OPENAI_API_KEY").map_err(|_| {
            ProviderError::new(ProviderErrorKind::Authentication, "OPENAI_API_KEY is not set")
        })?;
        let base_url =
            std::env::var("OPENAI_BASE_URL").unwrap_or_else(|_| "https://api.openai.com/v1".into());
        Self::new(SecretString::from(api_key), base_url)
    }

    fn endpoint(&self) -> String {
        format!("{}/chat/completions", self.base_url)
    }
}

#[async_trait]
impl ModelProvider for OpenAiProvider {
    fn id(&self) -> &str {
        "openai"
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
        let response = self
            .client
            .post(self.endpoint())
            .bearer_auth(self.api_key.expose_secret())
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
        Ok(Box::pin(openai_stream(response, cancellation)))
    }
}

fn request_body(request: &CompletionRequest) -> Result<Value, ProviderError> {
    let messages = request.messages.iter().map(message_json).collect::<Result<Vec<_>, _>>()?;
    let tools = request.tools.iter().map(tool_json).collect::<Vec<_>>();
    let mut body = json!({
        "model": request.model,
        "messages": messages,
        "max_tokens": request.max_output_tokens,
        "stream": true,
        "stream_options": { "include_usage": true },
    });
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
    if message.role == Role::User || message.role == Role::System {
        value["content"] =
            Value::Array(message.content.iter().map(content_json).collect::<Result<_, _>>()?);
    } else {
        value["content"] = json!(message.text());
    }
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

fn content_json(part: &ContentPart) -> Result<Value, ProviderError> {
    match part {
        ContentPart::Text { text } => Ok(json!({"type":"text","text":text})),
        ContentPart::Image { media_type, data } => Ok(json!({
            "type": "image_url",
            "image_url": { "url": format!("data:{media_type};base64,{data}") }
        })),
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

fn openai_stream(
    response: reqwest::Response,
    cancellation: CancellationToken,
) -> impl futures::Stream<Item = Result<StreamEvent, ProviderError>> + Send {
    async_stream::stream! {
        let mut events = response.bytes_stream().eventsource();
        let mut pending = BTreeMap::<usize, PendingToolCall>::new();
        let mut finish_reason = None;
        let mut usage = None;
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
            if event.data == "[DONE]" {
                break;
            }
            let value: Value = match serde_json::from_str(&event.data) {
                Ok(value) => value,
                Err(error) => {
                    yield Err(ProviderError::new(ProviderErrorKind::Protocol, format!("invalid stream JSON: {error}")));
                    return;
                }
            };
            if let Some(error) = value.get("error") {
                yield Err(ProviderError::new(ProviderErrorKind::Server, error.to_string()));
                return;
            }
            if let Some(value) = value.get("usage").filter(|value| !value.is_null()) {
                usage = Some(parse_usage(value));
            }
            let Some(choice) = value.get("choices").and_then(Value::as_array).and_then(|choices| choices.first()) else {
                continue;
            };
            let delta = choice.get("delta").unwrap_or(&Value::Null);
            if let Some(text) = delta.get("content").and_then(Value::as_str) {
                if !text.is_empty() {
                    yield Ok(StreamEvent::TextDelta(text.to_owned()));
                }
            }
            if let Some(reasoning) = delta.get("reasoning_content").and_then(Value::as_str) {
                if !reasoning.is_empty() {
                    yield Ok(StreamEvent::ReasoningDelta(reasoning.to_owned()));
                }
            }
            if let Some(calls) = delta.get("tool_calls").and_then(Value::as_array) {
                for call in calls {
                    let Some(index) = call.get("index").and_then(Value::as_u64).and_then(|index| usize::try_from(index).ok()) else {
                        yield Err(ProviderError::new(ProviderErrorKind::Protocol, "tool call has no valid index"));
                        return;
                    };
                    let pending = pending.entry(index).or_default();
                    if let Some(id) = call.get("id").and_then(Value::as_str) {
                        pending.id.push_str(id);
                    }
                    if let Some(function) = call.get("function") {
                        if let Some(name) = function.get("name").and_then(Value::as_str) {
                            pending.name.push_str(name);
                        }
                        if let Some(arguments) = function.get("arguments").and_then(Value::as_str) {
                            pending.arguments.push_str(arguments);
                        }
                    }
                }
            }
            if let Some(reason) = choice.get("finish_reason").and_then(Value::as_str) {
                finish_reason = Some(map_finish_reason(reason));
            }
        }
        for (_, pending) in pending {
            match pending.finish() {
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
        yield Ok(StreamEvent::Done(finish_reason.unwrap_or(StopReason::EndTurn)));
    }
}

#[derive(Default)]
struct PendingToolCall {
    id: String,
    name: String,
    arguments: String,
}

impl PendingToolCall {
    fn finish(self) -> Result<ToolCall, ProviderError> {
        if self.id.is_empty() || self.name.is_empty() {
            return Err(ProviderError::new(
                ProviderErrorKind::Protocol,
                "incomplete tool call identity",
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

fn parse_usage(value: &Value) -> Usage {
    let details = value.get("prompt_tokens_details");
    Usage {
        input_tokens: value.get("prompt_tokens").and_then(Value::as_u64).unwrap_or(0),
        output_tokens: value.get("completion_tokens").and_then(Value::as_u64).unwrap_or(0),
        cache_read_tokens: details
            .and_then(|details| details.get("cached_tokens"))
            .and_then(Value::as_u64)
            .unwrap_or(0),
        cache_write_tokens: 0,
    }
}

fn map_finish_reason(reason: &str) -> StopReason {
    match reason {
        "tool_calls" | "function_call" => StopReason::ToolUse,
        "length" => StopReason::MaxTokens,
        "stop" | "content_filter" => StopReason::EndTurn,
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
    ProviderError::new(kind, format!("OpenAI HTTP {status}: {excerpt}"))
}

#[cfg(test)]
mod tests {
    use harness_core::{Message, ToolCall};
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
    fn fragmented_tool_call_is_assembled_once() {
        let mut pending = PendingToolCall::default();
        pending.id = "call-1".into();
        pending.name = "read_file".into();
        pending.arguments = "{\"path\":".into();
        pending.arguments.push_str("\"a.rs\"}");
        let call = pending.finish().unwrap();
        assert_eq!(call.arguments, json!({"path":"a.rs"}));
    }

    #[test]
    fn provider_can_be_constructed_without_debugging_secrets() {
        let provider =
            OpenAiProvider::new(SecretString::from("secret"), "http://localhost").unwrap();
        assert_eq!(provider.endpoint(), "http://localhost/chat/completions");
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
                input_tokens: 11,
                output_tokens: 4,
                cache_read_tokens: 3,
                cache_write_tokens: 0
            })
        );
        assert_eq!(events[3], StreamEvent::Done(StopReason::ToolUse));
    }
}
