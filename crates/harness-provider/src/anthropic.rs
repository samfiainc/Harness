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
    CompletionRequest, ModelCatalog, ModelOption, ModelProvider, ModelSpec, ProviderError,
    ProviderErrorKind, ProviderId, ProviderStateSink, ProviderStream, RateLimitTracker,
    ReasoningControl, StopReason, StreamEvent, TopEffort, http, image, provider_state,
    tool_args::{MAX_TOOL_ARGUMENT_BYTES, parse_tool_arguments},
};

/// Lets a model on manual extended thinking reason between tool calls.
/// Adaptive thinking interleaves without it.
/// <https://platform.claude.com/docs/en/build-with-claude/extended-thinking#interleaved-thinking>
const INTERLEAVED_THINKING_BETA: &str = "interleaved-thinking-2025-05-14";

/// Key of this adapter's entry in a message's provider state.
const STATE_API: &str = "anthropic";

/// Smallest `thinking.budget_tokens` the API accepts.
const MIN_THINKING_BUDGET: u32 = 1_024;

/// Output tokens kept free for the visible answer when a thinking budget has
/// to fit under `max_tokens`.
const MIN_ANSWER_TOKENS: u32 = 1_024;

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

/// What the API should do with a thinking block that fails the
/// history-editing ("prefix") check.
///
/// Current Claude models sign each thinking block against the conversation
/// that produced it: the system prompt, the tool set and every earlier
/// message. Sending a block back after any of those changed (a pruned tool
/// result, an edited system prompt, client-side compaction that keeps recent
/// turns) fails the check.
/// <https://platform.claude.com/docs/en/build-with-claude/preserved-thinking/prefix-checks>
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ThinkingMismatch {
    /// Send no preference. Depending on the model and account, a failing
    /// request is rejected with a 400 or the block is let through.
    #[default]
    Unset,
    /// Always reject the request, so that a transcript edit is noticed.
    Error,
    /// Drop the failing block and every thinking block after it, and answer
    /// the request without that reasoning. Choose this for a harness that
    /// rewrites history.
    DropBlock,
}

impl ThinkingMismatch {
    const fn wire_name(self) -> Option<&'static str> {
        match self {
            Self::Unset => None,
            Self::Error => Some("error"),
            Self::DropBlock => Some("drop_block"),
        }
    }
}

/// Beta that allows `thinking.block_binding` in a request.
const THINKING_BINDING_BETA: &str = "thinking-binding-controls-2026-08-01";

pub struct AnthropicProvider {
    client: Client,
    api_key: SecretString,
    base_url: String,
    caching: PromptCaching,
    rate_limits: Option<RateLimitTracker>,
    catalog: ModelCatalog,
    thinking_mismatch: ThinkingMismatch,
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
            catalog: ModelCatalog::built_in(),
            thinking_mismatch: ThinkingMismatch::default(),
        })
    }

    /// Chooses what happens to replayed thinking blocks whose conversation
    /// was edited; the default is [`ThinkingMismatch::Unset`].
    ///
    /// Any other value sends the `thinking-binding-controls-2026-08-01` beta
    /// header with requests to models that think adaptively. Endpoints that
    /// do not know the beta reject it, so leave this unset for those.
    #[must_use]
    pub fn with_thinking_mismatch(mut self, behavior: ThinkingMismatch) -> Self {
        self.thinking_mismatch = behavior;
        self
    }

    /// Replaces the catalog consulted for each model's thinking mode, sampling
    /// restrictions and vision support. The default is the built-in catalog.
    /// A model the catalog does not know is treated as a current one.
    #[must_use]
    pub fn with_catalog(mut self, catalog: ModelCatalog) -> Self {
        self.catalog = catalog;
        self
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
        let prepared = prepare(&request, self.caching, &self.catalog, self.thinking_mismatch)?;
        let mut builder = self
            .client
            .post(self.endpoint())
            .header("x-api-key", self.api_key.expose_secret())
            .header("anthropic-version", "2023-06-01")
            .header(header::ACCEPT, "text/event-stream");
        if !prepared.betas.is_empty() {
            builder = builder.header("anthropic-beta", prepared.betas.join(","));
        }
        let send = builder.json(&prepared.body).send();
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
        let capture = request.provider_state.map(|sink| StateCapture::new(sink, &request.model));
        Ok(Box::pin(anthropic_stream(response.bytes_stream(), cancellation, capture)))
    }
}

/// A request body and the `anthropic-beta` values it depends on.
#[derive(Debug)]
struct Prepared {
    body: Value,
    betas: Vec<&'static str>,
}

/// How the request asks the model to think.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Thinking {
    /// Send no `thinking` field; the model's default applies.
    Unchanged,
    /// Adaptive thinking steered by `output_config.effort`.
    Adaptive { effort: &'static str },
    /// Manual extended thinking with a token budget.
    Manual { budget_tokens: u32 },
}

/// Chooses the thinking mode the model accepts for the requested reasoning.
///
/// Per-model rules:
/// <https://platform.claude.com/docs/en/build-with-claude/thinking-troubleshooting>.
/// Models from Claude Opus 4.6 on take `{type: "adaptive"}` with an effort;
/// from 4.7 on they reject `budget_tokens` with a 400. Claude Haiku 4.5 takes
/// only `{type: "enabled", budget_tokens}`, and rejects `adaptive`.
fn thinking_for(request: &CompletionRequest, spec: Option<&ModelSpec>) -> Thinking {
    let Some(reasoning) = request.reasoning else { return Thinking::Unchanged };
    // A model newer than the catalog is assumed to work like the current ones.
    let control = spec
        .map_or(ReasoningControl::Effort { top: TopEffort::Max, on_by_default: true }, |spec| {
            spec.reasoning_control
        });
    match control {
        ReasoningControl::None => {
            tracing::debug!(
                model = %request.model,
                "model does not support reasoning; the reasoning option is ignored"
            );
            Thinking::Unchanged
        }
        ReasoningControl::Effort { top, .. } => {
            if reasoning.budget_tokens.is_some() {
                tracing::debug!(
                    model = %request.model,
                    "model is steered by effort and rejects a thinking budget; the budget is ignored"
                );
            }
            Thinking::Adaptive { effort: top.wire_name(reasoning.effort) }
        }
        ReasoningControl::Budget => {
            // The budget counts toward `max_tokens` and must be smaller than
            // it, so leave room for the answer.
            let room = request.max_output_tokens.saturating_sub(MIN_ANSWER_TOKENS);
            let budget_tokens = reasoning.budget().max(MIN_THINKING_BUDGET).min(room);
            if budget_tokens < MIN_THINKING_BUDGET {
                tracing::debug!(
                    model = %request.model,
                    max_output_tokens = request.max_output_tokens,
                    "max_output_tokens leaves no room for the minimum thinking budget; \
                     the reasoning option is ignored"
                );
                return Thinking::Unchanged;
            }
            Thinking::Manual { budget_tokens }
        }
    }
}

#[cfg(test)]
fn request_body(
    request: &CompletionRequest,
    caching: PromptCaching,
) -> Result<Value, ProviderError> {
    prepare(request, caching, &ModelCatalog::built_in(), ThinkingMismatch::Unset)
        .map(|prepared| prepared.body)
}

fn prepare(
    request: &CompletionRequest,
    caching: PromptCaching,
    catalog: &ModelCatalog,
    mismatch: ThinkingMismatch,
) -> Result<Prepared, ProviderError> {
    let spec = catalog.find_for_provider(ProviderId::Anthropic, &request.model);
    image::validate(request, &image::ANTHROPIC, spec)?;
    let thinking = thinking_for(request, spec);
    let mut betas = Vec::new();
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
        // Thinking blocks cannot carry `cache_control`; they are cached as
        // part of the prefix that ends at a later block.
        // <https://platform.claude.com/docs/en/build-with-claude/prompt-caching>
        if let Some(block) = messages
            .last_mut()
            .and_then(|(_, blocks)| blocks.iter_mut().rev().find(|block| !is_thinking_block(block)))
        {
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
    match thinking {
        Thinking::Unchanged => {}
        Thinking::Adaptive { effort } => {
            // Current models omit thinking text unless a summary is asked for;
            // without it no reasoning would be streamed at all.
            body["thinking"] = json!({"type": "adaptive", "display": "summarized"});
            body["output_config"] = json!({"effort": effort});
        }
        Thinking::Manual { budget_tokens } => {
            body["thinking"] = json!({"type": "enabled", "budget_tokens": budget_tokens});
            if !tools.is_empty() {
                betas.push(INTERLEAVED_THINKING_BETA);
            }
        }
    }
    if let Some(behavior) = mismatch.wire_name() {
        // `block_binding` lives in the `thinking` object and is accepted only
        // with adaptive thinking. Where the request does not ask for
        // reasoning, the object may be added only if the model thinks
        // adaptively by default, or it would switch thinking on.
        let adaptive_by_default = matches!(
            spec.map(|spec| spec.reasoning_control),
            Some(ReasoningControl::Effort { on_by_default: true, .. })
        );
        let adaptive = match thinking {
            Thinking::Adaptive { .. } => true,
            Thinking::Unchanged => adaptive_by_default,
            Thinking::Manual { .. } => false,
        };
        if adaptive {
            if body.get("thinking").is_none() {
                body["thinking"] = json!({"type": "adaptive"});
            }
            body["thinking"]["block_binding"] = json!({"prefix_mismatch_behavior": behavior});
            betas.push(THINKING_BINDING_BETA);
        }
    }
    if let Some(temperature) = request.temperature {
        // Models from Claude Opus 4.7 on reject a non-default temperature on
        // every request, and older ones reject it while thinking is on.
        // <https://platform.claude.com/docs/en/build-with-claude/thinking#sampling-parameters>
        let fixed = spec.is_some_and(|spec| !spec.supports(ModelOption::Temperature));
        if fixed || matches!(thinking, Thinking::Manual { .. }) {
            tracing::debug!(
                model = %request.model,
                temperature,
                "model does not accept a sampling temperature here; it is not sent"
            );
        } else {
            body["temperature"] = json!(temperature);
        }
    }
    if !tools.is_empty() {
        body["tools"] = Value::Array(tools);
    }
    Ok(Prepared { body, betas })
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
            if let Some(content) = replayed_assistant_blocks(message) {
                return Ok(("assistant", content));
            }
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

fn block_type(block: &Value) -> Option<&str> {
    block.get("type").and_then(Value::as_str)
}

fn is_thinking_block(block: &Value) -> bool {
    matches!(block_type(block), Some("thinking" | "redacted_thinking"))
}

/// Rebuilds an assistant turn in the block order the model produced, with its
/// thinking blocks, from the state [`StateCapture`] recorded.
///
/// The API requires the thinking blocks of a tool-use turn to come back
/// complete, unmodified and in their original positions.
/// <https://platform.claude.com/docs/en/build-with-claude/thinking#preserving-thinking-blocks>
///
/// Text and tool calls are taken from the message, which stays the source of
/// truth; the state contributes the thinking blocks and the order. If the
/// message no longer matches what the state describes (its text was edited,
/// a tool call was removed), the order cannot be trusted and `None` sends the
/// turn without thinking blocks.
fn replayed_assistant_blocks(message: &Message) -> Option<Vec<Value>> {
    let blocks = provider_state::for_api(message, STATE_API)?.get("content")?.as_array()?;
    let mut calls = message.tool_calls.iter();
    let mut text = String::new();
    let mut content = Vec::with_capacity(blocks.len());
    let mut consistent = true;
    for block in blocks {
        match block_type(block) {
            Some("thinking") if block.get("signature").is_some_and(Value::is_string) => {
                content.push(block.clone());
            }
            Some("redacted_thinking") if block.get("data").is_some_and(Value::is_string) => {
                content.push(block.clone());
            }
            Some("text") => {
                let part = block.get("text").and_then(Value::as_str).unwrap_or_default();
                text.push_str(part);
                // The API rejects text blocks without visible characters.
                if !part.trim().is_empty() {
                    content.push(json!({"type": "text", "text": part}));
                }
            }
            Some("tool_use") => match calls.next() {
                Some(call)
                    if block.get("id").and_then(Value::as_str) == Some(call.id.0.as_str()) =>
                {
                    content.push(json!({
                        "type": "tool_use",
                        "id": call.id,
                        "name": call.name,
                        "input": call.arguments,
                    }));
                }
                _ => consistent = false,
            },
            _ => consistent = false,
        }
    }
    if !consistent || calls.next().is_some() || text != message.text() {
        tracing::debug!(
            message = %message.id,
            "assistant message no longer matches its recorded thinking state; \
             sending it without thinking blocks"
        );
        return None;
    }
    Some(content)
}

/// Serializes a content part, dropping empty text blocks the API rejects.
fn content_json(part: &ContentPart) -> Option<Value> {
    match part {
        ContentPart::Text { text } if text.is_empty() => None,
        ContentPart::Text { text } => Some(json!({"type":"text","text":text})),
        // <https://platform.claude.com/docs/en/build-with-claude/vision>
        ContentPart::Image { media_type, data } => Some(json!({
            "type": "image",
            "source": {
                "type": "base64",
                "media_type": image::media_type(media_type, data),
                "data": data,
            },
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
    mut capture: Option<StateCapture>,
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
                    if let (Some(capture), Some(index)) = (capture.as_mut(), block_index(&value)) {
                        capture.start(index, block);
                    }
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
                    if let (Some(capture), Some(index)) = (capture.as_mut(), block_index(&value)) {
                        capture.delta(index, delta);
                    }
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
            Stop::Reason(reason) => {
                // Only a turn that completed has state worth sending back.
                if let Some(capture) = capture.take() {
                    capture.finish();
                }
                yield Ok(StreamEvent::Done(reason));
            }
            Stop::Refusal(message) => {
                yield Err(ProviderError::new(ProviderErrorKind::InvalidRequest, message));
            }
        }
    }
}

/// Records the content blocks of the streamed turn so that its thinking
/// blocks can be sent back unmodified.
///
/// A `thinking` block arrives as `thinking_delta` events followed by one
/// `signature_delta`; with the default `display: "omitted"` the text is empty
/// and the signature alone carries the reasoning. A `redacted_thinking` block
/// arrives whole in `content_block_start`.
/// <https://platform.claude.com/docs/en/build-with-claude/thinking#streaming-thinking>
struct StateCapture {
    sink: ProviderStateSink,
    model: String,
    blocks: BTreeMap<usize, CapturedBlock>,
}

enum CapturedBlock {
    Thinking { thinking: String, signature: String },
    Redacted(Value),
    Text(String),
    ToolUse { id: String },
}

impl StateCapture {
    fn new(sink: ProviderStateSink, model: &str) -> Self {
        Self { sink, model: model.to_owned(), blocks: BTreeMap::new() }
    }

    fn start(&mut self, index: usize, block: &Value) {
        let field =
            |name: &str| block.get(name).and_then(Value::as_str).unwrap_or_default().to_owned();
        let captured = match block_type(block) {
            Some("thinking") => CapturedBlock::Thinking {
                thinking: field("thinking"),
                signature: field("signature"),
            },
            Some("redacted_thinking") => CapturedBlock::Redacted(block.clone()),
            Some("text") => CapturedBlock::Text(field("text")),
            Some("tool_use") => CapturedBlock::ToolUse { id: field("id") },
            // Blocks this adapter does not send back (server tools) are not
            // part of the state.
            _ => return,
        };
        self.blocks.insert(index, captured);
    }

    fn delta(&mut self, index: usize, delta: &Value) {
        let field = |name: &str| delta.get(name).and_then(Value::as_str).unwrap_or_default();
        match delta.get("type").and_then(Value::as_str) {
            Some("text_delta") => {
                // Tolerate a server that sends text without opening a block.
                let block =
                    self.blocks.entry(index).or_insert_with(|| CapturedBlock::Text(String::new()));
                if let CapturedBlock::Text(text) = block {
                    text.push_str(field("text"));
                }
            }
            Some("thinking_delta") => {
                if let Some(CapturedBlock::Thinking { thinking, .. }) = self.blocks.get_mut(&index)
                {
                    thinking.push_str(field("thinking"));
                }
            }
            Some("signature_delta") => {
                if let Some(CapturedBlock::Thinking { signature, .. }) = self.blocks.get_mut(&index)
                {
                    signature.push_str(field("signature"));
                }
            }
            _ => {}
        }
    }

    /// Writes the state to the sink when the turn contained thinking.
    fn finish(self) {
        let mut has_thinking = false;
        let mut content = Vec::with_capacity(self.blocks.len());
        for block in self.blocks.into_values() {
            content.push(match block {
                CapturedBlock::Thinking { thinking, signature } => {
                    if signature.is_empty() {
                        // Without its signature the block would be rejected,
                        // and dropping one block out of a sequence is not
                        // allowed either: keep no state for this turn.
                        tracing::debug!("thinking block arrived without a signature; not recorded");
                        return;
                    }
                    has_thinking = true;
                    json!({"type": "thinking", "thinking": thinking, "signature": signature})
                }
                CapturedBlock::Redacted(block) => {
                    has_thinking = true;
                    block
                }
                CapturedBlock::Text(text) => json!({"type": "text", "text": text}),
                // The call itself lives in the message; the state only marks
                // its position among the other blocks.
                CapturedBlock::ToolUse { id } => json!({"type": "tool_use", "id": id}),
            });
        }
        if has_thinking {
            self.sink.set(provider_state::wrap(
                STATE_API,
                json!({"model": self.model, "content": content}),
            ));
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
mod image_tests {
    use super::*;
    use crate::image::test_images::{JPEG, PNG};

    fn image(media_type: &str, data: &str) -> ContentPart {
        ContentPart::Image { media_type: media_type.into(), data: data.into() }
    }

    #[test]
    fn user_and_tool_result_images_become_base64_source_blocks() {
        let mut user = Message::user("What is this?");
        user.content.push(image("image/png", PNG));
        let mut tool = Message::tool("toolu_1".into(), "screenshot", "captured");
        // Mislabelled by the tool: the bytes are a JPEG.
        tool.content.push(image("image/png", JPEG));
        let call =
            ToolCall { id: "toolu_1".into(), name: "screenshot".into(), arguments: json!({}) };
        let request = CompletionRequest::new(
            "claude-opus-5-5",
            vec![user, Message::assistant("").with_tool_calls(vec![call]), tool],
        );
        let body = request_body(&request, PromptCaching::Disabled).unwrap();
        assert_eq!(
            body["messages"],
            json!([
                {"role": "user", "content": [
                    {"type": "text", "text": "What is this?"},
                    {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": PNG}},
                ]},
                {"role": "assistant", "content": [
                    {"type": "tool_use", "id": "toolu_1", "name": "screenshot", "input": {}},
                ]},
                {"role": "user", "content": [{
                    "type": "tool_result",
                    "tool_use_id": "toolu_1",
                    "is_error": false,
                    "content": [
                        {"type": "text", "text": "captured"},
                        {"type": "image", "source": {"type": "base64", "media_type": "image/jpeg", "data": JPEG}},
                    ],
                }]},
            ])
        );
    }

    #[test]
    fn bad_images_fail_before_any_request_is_made() {
        let with = |part: ContentPart| {
            let mut user = Message::user("look");
            user.content.push(part);
            request_body(
                &CompletionRequest::new("claude-opus-5-5", vec![user]),
                PromptCaching::Disabled,
            )
        };
        let unsupported = with(image("image/bmp", "AAAA")).unwrap_err();
        assert_eq!(unsupported.kind, ProviderErrorKind::InvalidRequest);
        assert!(
            unsupported.message.contains("Anthropic does not accept `image/bmp`"),
            "{unsupported}"
        );

        let malformed = with(image("image/png", "not base64!")).unwrap_err();
        assert!(malformed.message.contains("base64 data"), "{malformed}");

        let oversized = with(image("image/png", &"A".repeat(11 * 1024 * 1024))).unwrap_err();
        assert!(oversized.message.contains("10.0 MB per image"), "{oversized}");
    }

    #[test]
    fn a_model_without_vision_is_refused() {
        use crate::{ModelCapabilities, ModelLimits};
        let text_only = ModelSpec::new(
            "claude-text",
            ProviderId::Anthropic,
            "claude-text",
            ModelCapabilities {
                tools: true,
                vision: false,
                reasoning: false,
                streaming_usage: true,
            },
            ModelLimits { context_tokens: 100_000, max_output_tokens: 4_096 },
        );
        let catalog = ModelCatalog::built_in().with_models([text_only]);
        let mut user = Message::user("look");
        user.content.push(image("image/png", PNG));
        let request = CompletionRequest::new("claude-text", vec![user]);
        let error = prepare(&request, PromptCaching::Disabled, &catalog, ThinkingMismatch::Unset)
            .unwrap_err();
        assert_eq!(error.kind, ProviderErrorKind::InvalidRequest);
        assert!(error.message.contains("`claude-text` does not accept image input"), "{error}");
    }
}

#[cfg(test)]
mod state_tests {
    use super::*;

    const CACHED_TOOL_TURN: &str = include_str!("../tests/fixtures/anthropic/cached_tool_turn.sse");

    fn event(value: Value) -> String {
        format!("data: {value}\n\n")
    }

    /// Replays an SSE transcript and returns its events and captured state.
    async fn capture(sse: &str) -> (Vec<Result<StreamEvent, ProviderError>>, Option<Value>) {
        let sink = ProviderStateSink::new();
        let chunks = vec![Ok::<_, std::convert::Infallible>(sse.as_bytes().to_vec())];
        let events = anthropic_stream(
            futures::stream::iter(chunks),
            CancellationToken::new(),
            Some(StateCapture::new(sink.clone(), "claude-test")),
        )
        .collect::<Vec<_>>()
        .await;
        (events, sink.take())
    }

    fn start(index: usize, block: Value) -> Value {
        json!({"type": "content_block_start", "index": index, "content_block": block})
    }

    fn delta(index: usize, delta: Value) -> Value {
        json!({"type": "content_block_delta", "index": index, "delta": delta})
    }

    fn finished(events: Vec<Value>, stop_reason: &str) -> String {
        events
            .into_iter()
            .chain([
                json!({"type": "message_delta", "delta": {"stop_reason": stop_reason}}),
                json!({"type": "message_stop"}),
            ])
            .map(event)
            .collect()
    }

    fn tool_turn_state() -> Value {
        json!({"anthropic": {
            "model": "claude-test",
            "content": [
                {"type": "thinking", "thinking": "Need the file.", "signature": "c2lnbmF0dXJl"},
                {"type": "text", "text": "I'll read the file."},
                {"type": "tool_use", "id": "toolu_01A"},
            ],
        }})
    }

    fn tool_turn_message() -> Message {
        Message::assistant("I'll read the file.")
            .with_tool_calls(vec![ToolCall {
                id: "toolu_01A".into(),
                name: "read_file".into(),
                arguments: json!({"path": "src/main.rs"}),
            }])
            .with_provider_state(tool_turn_state())
    }

    #[tokio::test]
    async fn a_thinking_turn_leaves_its_blocks_in_the_sink() {
        let (events, state) = capture(CACHED_TOOL_TURN).await;
        assert_eq!(
            events.last().unwrap().as_ref().unwrap(),
            &StreamEvent::Done(StopReason::ToolUse)
        );
        assert_eq!(state, Some(tool_turn_state()));
    }

    #[test]
    fn a_tool_turn_is_sent_back_with_its_thinking_block_first() {
        let request = CompletionRequest::new(
            "claude-test",
            vec![
                Message::user("Fix the bug"),
                tool_turn_message(),
                Message::tool("toolu_01A".into(), "read_file", "fn main() {}"),
            ],
        );
        let body = request_body(&request, PromptCaching::FiveMinutes).unwrap();
        assert_eq!(
            body["messages"],
            json!([
                {"role": "user", "content": [{"type": "text", "text": "Fix the bug"}]},
                {"role": "assistant", "content": [
                    {"type": "thinking", "thinking": "Need the file.", "signature": "c2lnbmF0dXJl"},
                    {"type": "text", "text": "I'll read the file."},
                    {
                        "type": "tool_use",
                        "id": "toolu_01A",
                        "name": "read_file",
                        "input": {"path": "src/main.rs"},
                    },
                ]},
                {"role": "user", "content": [{
                    "type": "tool_result",
                    "tool_use_id": "toolu_01A",
                    "content": "fn main() {}",
                    "is_error": false,
                    "cache_control": {"type": "ephemeral"},
                }]},
            ])
        );
    }

    #[tokio::test]
    async fn interleaved_redacted_and_omitted_blocks_keep_their_order_and_content() {
        let sse = finished(
            vec![
                // Omitted display: empty text, the signature carries the reasoning.
                start(0, json!({"type": "thinking", "thinking": "", "signature": ""})),
                delta(0, json!({"type": "thinking_delta", "thinking": ""})),
                delta(0, json!({"type": "signature_delta", "signature": "sig-a"})),
                start(1, json!({"type": "tool_use", "id": "toolu_1", "name": "list", "input": {}})),
                start(2, json!({"type": "redacted_thinking", "data": "opaque"})),
                start(3, json!({"type": "text", "text": ""})),
                delta(3, json!({"type": "text_delta", "text": "Then "})),
                delta(3, json!({"type": "text_delta", "text": "this."})),
                start(4, json!({"type": "tool_use", "id": "toolu_2", "name": "read", "input": {}})),
                delta(4, json!({"type": "input_json_delta", "partial_json": "{\"p\":1}"})),
                // A server-tool block is not ours to send back.
                start(5, json!({"type": "server_tool_use", "id": "srv_1", "name": "web_search"})),
            ],
            "tool_use",
        );
        let (events, state) = capture(&sse).await;
        assert!(events.iter().all(Result::is_ok));
        let state = state.unwrap();
        assert_eq!(
            state["anthropic"]["content"],
            json!([
                {"type": "thinking", "thinking": "", "signature": "sig-a"},
                {"type": "tool_use", "id": "toolu_1"},
                {"type": "redacted_thinking", "data": "opaque"},
                {"type": "text", "text": "Then this."},
                {"type": "tool_use", "id": "toolu_2"},
            ])
        );

        let message = Message::assistant("Then this.")
            .with_tool_calls(vec![
                ToolCall { id: "toolu_1".into(), name: "list".into(), arguments: json!({}) },
                ToolCall { id: "toolu_2".into(), name: "read".into(), arguments: json!({"p": 1}) },
            ])
            .with_provider_state(state);
        let (role, blocks) = message_blocks(&message).unwrap();
        assert_eq!(role, "assistant");
        assert_eq!(
            json!(blocks),
            json!([
                {"type": "thinking", "thinking": "", "signature": "sig-a"},
                {"type": "tool_use", "id": "toolu_1", "name": "list", "input": {}},
                {"type": "redacted_thinking", "data": "opaque"},
                {"type": "text", "text": "Then this."},
                {"type": "tool_use", "id": "toolu_2", "name": "read", "input": {"p": 1}},
            ])
        );
    }

    #[tokio::test]
    async fn turns_without_thinking_or_without_an_ending_leave_no_state() {
        let plain = finished(
            vec![
                start(0, json!({"type": "text", "text": ""})),
                delta(0, json!({"type": "text_delta", "text": "hello"})),
            ],
            "end_turn",
        );
        assert_eq!(capture(&plain).await.1, None);

        let thinking = vec![
            start(0, json!({"type": "thinking", "thinking": "", "signature": ""})),
            delta(0, json!({"type": "signature_delta", "signature": "sig"})),
        ];
        // Cut off before message_stop.
        let truncated: String = thinking.iter().cloned().map(event).collect();
        let (events, state) = capture(&truncated).await;
        assert!(events.last().unwrap().is_err());
        assert_eq!(state, None);

        // A refusal ends in an error, and its blocks must not be reused.
        let (events, state) = capture(&finished(thinking.clone(), "refusal")).await;
        assert!(events.last().unwrap().is_err());
        assert_eq!(state, None);

        // The same blocks in a completed turn are recorded.
        assert!(capture(&finished(thinking, "end_turn")).await.1.is_some());

        // A thinking block that never got its signature cannot be replayed.
        let unsigned = finished(
            vec![
                start(0, json!({"type": "thinking", "thinking": "", "signature": ""})),
                delta(0, json!({"type": "thinking_delta", "thinking": "hm"})),
                start(1, json!({"type": "redacted_thinking", "data": "opaque"})),
            ],
            "end_turn",
        );
        assert_eq!(capture(&unsigned).await.1, None);
    }

    #[test]
    fn a_message_that_no_longer_matches_its_state_is_sent_without_thinking() {
        let without_thinking = json!([
            {"type": "text", "text": "I'll read the file."},
            {"type": "tool_use", "id": "toolu_01A", "name": "read_file", "input": {"path": "src/main.rs"}},
        ]);
        let blocks = |message: &Message| json!(message_blocks(message).unwrap().1);

        let mut edited = tool_turn_message();
        edited.content = vec![ContentPart::text("I'll read the file. [truncated]")];
        assert_eq!(blocks(&edited)[0]["type"], "text");
        assert!(blocks(&edited).as_array().unwrap().iter().all(|block| !is_thinking_block(block)));

        let mut dropped_call = tool_turn_message();
        dropped_call.tool_calls.clear();
        assert_eq!(blocks(&dropped_call), json!([{"type": "text", "text": "I'll read the file."}]));

        let mut extra_call = tool_turn_message();
        extra_call.tool_calls.push(ToolCall::new("other", json!({})));
        assert_eq!(blocks(&extra_call).as_array().unwrap().len(), 3);
        assert!(!is_thinking_block(&blocks(&extra_call)[0]));

        let mut other_id = tool_turn_message();
        other_id.tool_calls[0].id = "toolu_other".into();
        assert!(!is_thinking_block(&blocks(&other_id)[0]));

        for broken in [
            json!({"anthropic": {"content": [{"type": "mystery"}]}}),
            json!({"anthropic": {"content": [{"type": "thinking", "thinking": "no signature"}]}}),
            json!({"anthropic": {"content": "not an array"}}),
            json!({"anthropic": null}),
            json!({"openai_responses": {"output": []}}),
            json!("garbage"),
        ] {
            let mut message = tool_turn_message();
            message.set_provider_state(broken.clone());
            assert_eq!(blocks(&message), without_thinking, "{broken}");
        }
    }

    #[test]
    fn whitespace_only_text_from_the_state_is_not_sent() {
        let message = Message::assistant("\n")
            .with_tool_calls(vec![ToolCall {
                id: "toolu_1".into(),
                name: "list".into(),
                arguments: json!({}),
            }])
            .with_provider_state(json!({"anthropic": {"content": [
                {"type": "thinking", "thinking": "", "signature": "sig"},
                {"type": "text", "text": "\n"},
                {"type": "tool_use", "id": "toolu_1"},
            ]}}));
        let blocks = json!(message_blocks(&message).unwrap().1);
        assert_eq!(
            blocks,
            json!([
                {"type": "thinking", "thinking": "", "signature": "sig"},
                {"type": "tool_use", "id": "toolu_1", "name": "list", "input": {}},
            ])
        );
    }

    #[test]
    fn the_cache_breakpoint_never_lands_on_a_thinking_block() {
        let trailing_thinking = Message::assistant("Done.").with_provider_state(json!({
            "anthropic": {"content": [
                {"type": "text", "text": "Done."},
                {"type": "thinking", "thinking": "", "signature": "sig"},
            ]},
        }));
        let request =
            CompletionRequest::new("claude-test", vec![Message::user("go"), trailing_thinking]);
        let body = request_body(&request, PromptCaching::FiveMinutes).unwrap();
        assert_eq!(
            body["messages"][1]["content"],
            json!([
                {"type": "text", "text": "Done.", "cache_control": {"type": "ephemeral"}},
                {"type": "thinking", "thinking": "", "signature": "sig"},
            ])
        );

        // A message of thinking blocks only gets no marker at all.
        let only_thinking = Message::assistant("").with_provider_state(json!({
            "anthropic": {"content": [{"type": "redacted_thinking", "data": "x"}]},
        }));
        let request =
            CompletionRequest::new("claude-test", vec![Message::user("go"), only_thinking]);
        let body = request_body(&request, PromptCaching::FiveMinutes).unwrap();
        assert_eq!(
            body["messages"][1]["content"],
            json!([{"type": "redacted_thinking", "data": "x"}])
        );
    }

    #[tokio::test]
    async fn state_travels_from_the_wire_through_the_sink_into_the_next_request() {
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
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n{CACHED_TOOL_TURN}"
            );
            socket.write_all(response.as_bytes()).await.unwrap();
        });
        let provider =
            AnthropicProvider::new(SecretString::from("secret"), format!("http://{address}"))
                .unwrap();
        let sink = ProviderStateSink::new();
        let request = CompletionRequest::new("claude-test", vec![Message::user("Fix the bug")])
            .with_provider_state(sink.clone());
        let events = provider
            .complete(request, CancellationToken::new())
            .await
            .unwrap()
            .collect::<Vec<_>>()
            .await;
        server.await.unwrap();

        // Build the assistant message the way an agent loop does.
        let mut text = String::new();
        let mut calls = Vec::new();
        for event in events {
            match event.unwrap() {
                StreamEvent::TextDelta(delta) => text.push_str(&delta),
                StreamEvent::ToolCall(call) => calls.push(call),
                _ => {}
            }
        }
        let mut assistant = Message::assistant(text).with_tool_calls(calls);
        assert!(sink.attach(&mut assistant));

        let (_, blocks) = message_blocks(&assistant).unwrap();
        assert_eq!(blocks[0]["type"], "thinking");
        assert_eq!(blocks[0]["signature"], "c2lnbmF0dXJl");
        assert_eq!(blocks[1]["text"], "I'll read the file.");
        assert_eq!(blocks[2]["id"], "toolu_01A");
    }
}

#[cfg(test)]
mod reasoning_tests {
    use super::*;
    use crate::{ReasoningConfig, ReasoningEffort};

    fn request(model: &str, effort: ReasoningEffort) -> CompletionRequest {
        let mut request =
            CompletionRequest::new(model, vec![Message::user("hi")]).with_reasoning(effort);
        request.max_output_tokens = 20_000;
        request
    }

    fn prepared(request: &CompletionRequest) -> Prepared {
        prepare(
            request,
            PromptCaching::Disabled,
            &ModelCatalog::built_in(),
            ThinkingMismatch::Unset,
        )
        .unwrap()
    }

    fn tool() -> ToolSpec {
        ToolSpec {
            name: "read_file".into(),
            description: "Reads a file".into(),
            input_schema: json!({"type": "object"}),
        }
    }

    #[test]
    fn adaptive_models_get_adaptive_thinking_and_an_effort() {
        let prepared = prepared(&request("claude-opus-5-5", ReasoningEffort::High));
        assert_eq!(
            prepared.body,
            json!({
                "model": "claude-opus-5-5",
                "max_tokens": 20_000,
                "stream": true,
                "messages": [{"role": "user", "content": [{"type": "text", "text": "hi"}]}],
                "thinking": {"type": "adaptive", "display": "summarized"},
                "output_config": {"effort": "high"},
            })
        );
        assert!(prepared.betas.is_empty());
    }

    #[test]
    fn every_effort_maps_to_its_wire_name_and_max_is_max() {
        for (effort, wire) in [
            (ReasoningEffort::Low, "low"),
            (ReasoningEffort::Medium, "medium"),
            (ReasoningEffort::High, "high"),
            (ReasoningEffort::Max, "max"),
        ] {
            for model in ["claude-fable-5-2", "claude-sonnet-4-6", "claude-haiku-5-5"] {
                let body = prepared(&request(model, effort)).body;
                assert_eq!(body["output_config"], json!({"effort": wire}), "{model}");
                assert_eq!(body["thinking"]["type"], "adaptive", "{model}");
            }
        }
    }

    #[test]
    fn adaptive_models_ignore_an_explicit_budget() {
        let mut request = request("claude-sonnet-5-5", ReasoningEffort::Medium);
        request.reasoning =
            Some(ReasoningConfig::new(ReasoningEffort::Medium).with_budget_tokens(9_000));
        let body = prepared(&request).body;
        assert_eq!(body["thinking"], json!({"type": "adaptive", "display": "summarized"}));
        assert_eq!(body["output_config"], json!({"effort": "medium"}));
    }

    #[test]
    fn budget_models_get_manual_thinking_below_max_tokens() {
        let prepared = prepared(&request("claude-haiku-4-5", ReasoningEffort::Medium));
        assert_eq!(
            prepared.body,
            json!({
                "model": "claude-haiku-4-5",
                "max_tokens": 20_000,
                "stream": true,
                "messages": [{"role": "user", "content": [{"type": "text", "text": "hi"}]}],
                "thinking": {"type": "enabled", "budget_tokens": 8_192},
            })
        );
        assert!(prepared.body.get("output_config").is_none());
        // No tools, so nothing to interleave with.
        assert!(prepared.betas.is_empty());
    }

    #[test]
    fn manual_budget_is_explicit_clamped_or_dropped() {
        let budget = |max_tokens: u32, config: ReasoningConfig| {
            let mut request = request("claude-haiku-4-5-20251001", config.effort);
            request.reasoning = Some(config);
            request.max_output_tokens = max_tokens;
            prepared(&request).body.get("thinking").cloned()
        };
        let high = ReasoningConfig::new(ReasoningEffort::High);
        assert_eq!(
            budget(64_000, high.with_budget_tokens(30_000)),
            Some(json!({"type": "enabled", "budget_tokens": 30_000}))
        );
        // An explicit budget under the API minimum is raised to it.
        assert_eq!(
            budget(64_000, high.with_budget_tokens(10)),
            Some(json!({"type": "enabled", "budget_tokens": 1_024}))
        );
        // The budget must stay below max_tokens with room for the answer.
        assert_eq!(budget(4_096, high), Some(json!({"type": "enabled", "budget_tokens": 3_072})));
        assert_eq!(budget(2_048, high), Some(json!({"type": "enabled", "budget_tokens": 1_024})));
        // No room for the minimum budget: thinking is not requested.
        assert_eq!(budget(2_047, high), None);
        assert_eq!(budget(0, high), None);
    }

    #[test]
    fn manual_thinking_with_tools_asks_for_interleaved_thinking() {
        let mut request = request("claude-haiku-4-5", ReasoningEffort::Low);
        request.tools = vec![tool()];
        assert_eq!(prepared(&request).betas, vec![INTERLEAVED_THINKING_BETA]);

        // Adaptive thinking interleaves by itself.
        let mut request = self::request("claude-opus-5-5", ReasoningEffort::Low);
        request.tools = vec![tool()];
        assert!(prepared(&request).betas.is_empty());
    }

    #[test]
    fn temperature_is_dropped_where_the_model_rejects_it() {
        let temperature = |model: &str, reasoning: Option<ReasoningEffort>| {
            let mut request = CompletionRequest::new(model, vec![Message::user("hi")]);
            request.reasoning = reasoning.map(Into::into);
            request.temperature = Some(0.5);
            prepared(&request).body.get("temperature").cloned()
        };
        // Rejected on every request from Opus 4.7 on.
        assert_eq!(temperature("claude-opus-5-5", None), None);
        assert_eq!(temperature("claude-opus-4-7", Some(ReasoningEffort::Low)), None);
        // Allowed on the 4.6 models, with or without adaptive thinking.
        assert_eq!(temperature("claude-sonnet-4-6", None), Some(json!(0.5)));
        assert_eq!(temperature("claude-sonnet-4-6", Some(ReasoningEffort::Low)), Some(json!(0.5)));
        // Allowed on Haiku 4.5 until manual thinking is on.
        assert_eq!(temperature("claude-haiku-4-5", None), Some(json!(0.5)));
        assert_eq!(temperature("claude-haiku-4-5", Some(ReasoningEffort::Low)), None);
        // A model the catalog does not know gets what the caller asked for.
        assert_eq!(temperature("claude-next", None), Some(json!(0.5)));
    }

    #[test]
    fn unknown_models_are_treated_as_adaptive_and_no_reasoning_sends_nothing() {
        let body = prepared(&request("claude-next-9", ReasoningEffort::Max)).body;
        assert_eq!(body["thinking"]["type"], "adaptive");
        assert_eq!(body["output_config"], json!({"effort": "max"}));

        let plain = CompletionRequest::new("claude-opus-5-5", vec![Message::user("hi")]);
        let body = prepared(&plain).body;
        assert!(body.get("thinking").is_none());
        assert!(body.get("output_config").is_none());
    }

    #[test]
    fn a_model_without_reasoning_ignores_the_option() {
        use crate::{ModelCapabilities, ModelLimits};
        let plain = ModelSpec::new(
            "claude-plain",
            ProviderId::Anthropic,
            "claude-plain",
            ModelCapabilities {
                tools: true,
                vision: true,
                reasoning: false,
                streaming_usage: true,
            },
            ModelLimits { context_tokens: 200_000, max_output_tokens: 8_192 },
        );
        let catalog = ModelCatalog::built_in().with_models([plain]);
        let request = request("claude-plain", ReasoningEffort::High);
        let prepared =
            prepare(&request, PromptCaching::Disabled, &catalog, ThinkingMismatch::Unset).unwrap();
        assert!(prepared.body.get("thinking").is_none());
        assert!(prepared.body.get("output_config").is_none());
        assert!(prepared.betas.is_empty());
    }

    #[test]
    fn mismatch_behavior_is_sent_only_where_thinking_is_adaptive() {
        let prepared = |model: &str, effort: Option<ReasoningEffort>, mismatch| {
            let mut request = CompletionRequest::new(model, vec![Message::user("hi")]);
            request.reasoning = effort.map(Into::into);
            prepare(&request, PromptCaching::Disabled, &ModelCatalog::built_in(), mismatch).unwrap()
        };
        let drop = ThinkingMismatch::DropBlock;

        // Requested reasoning: the binding joins the adaptive thinking object.
        let asked = prepared("claude-opus-5-5", Some(ReasoningEffort::Low), drop);
        assert_eq!(
            asked.body["thinking"],
            json!({
                "type": "adaptive",
                "display": "summarized",
                "block_binding": {"prefix_mismatch_behavior": "drop_block"},
            })
        );
        assert_eq!(asked.betas, vec![THINKING_BINDING_BETA]);

        // No reasoning requested, model thinks by default: adaptive is what
        // omitting the field means, so stating it changes nothing else.
        let default_on = prepared("claude-fable-5-2", None, ThinkingMismatch::Error);
        assert_eq!(
            default_on.body["thinking"],
            json!({"type": "adaptive", "block_binding": {"prefix_mismatch_behavior": "error"}})
        );
        assert!(default_on.body.get("output_config").is_none());
        assert_eq!(default_on.betas, vec![THINKING_BINDING_BETA]);

        // Thinking is off by default: adding the object would switch it on.
        for model in ["claude-opus-4-8", "claude-sonnet-4-6", "claude-next-unknown"] {
            let off = prepared(model, None, drop);
            assert!(off.body.get("thinking").is_none(), "{model}");
            assert!(off.betas.is_empty(), "{model}");
        }
        // Manual thinking does not take the object.
        let manual = prepared("claude-haiku-4-5", Some(ReasoningEffort::Low), drop);
        assert_eq!(manual.body["thinking"], json!({"type": "enabled", "budget_tokens": 2_048}));
        assert!(manual.betas.is_empty());
        // Unset sends nothing.
        let unset = prepared("claude-opus-5-5", None, ThinkingMismatch::Unset);
        assert!(unset.body.get("thinking").is_none());
        assert!(unset.betas.is_empty());
    }

    #[tokio::test]
    async fn beta_header_reaches_the_wire() {
        use tokio::{
            io::{AsyncReadExt, AsyncWriteExt},
            net::TcpListener,
        };

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut received = Vec::new();
            let mut buffer = [0_u8; 4096];
            // Read until the JSON body has arrived in full.
            loop {
                let read = socket.read(&mut buffer).await.unwrap();
                received.extend_from_slice(&buffer[..read]);
                let text = String::from_utf8_lossy(&received);
                if read == 0 || text.contains("\"stream\":true") {
                    break;
                }
            }
            let body =
                r#"{"type":"error","error":{"type":"invalid_request_error","message":"stop"}}"#;
            let response = format!(
                "HTTP/1.1 400 Bad Request\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            socket.write_all(response.as_bytes()).await.unwrap();
            String::from_utf8_lossy(&received).to_ascii_lowercase()
        });
        let provider =
            AnthropicProvider::new(SecretString::from("secret"), format!("http://{address}"))
                .unwrap();
        let mut request = request("claude-haiku-4-5", ReasoningEffort::Low);
        request.tools = vec![tool()];
        let error = provider.complete(request, CancellationToken::new()).await.err().unwrap();
        assert_eq!(error.kind, ProviderErrorKind::InvalidRequest);
        let received = server.await.unwrap();
        assert!(received.contains("anthropic-beta: interleaved-thinking-2025-05-14"), "{received}");
        assert!(received.contains("\"budget_tokens\":2048"), "{received}");
    }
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
        anthropic_stream(futures::stream::iter(chunks), CancellationToken::new(), None)
            .collect()
            .await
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
        let events =
            anthropic_stream(futures::stream::iter(chunks), CancellationToken::new(), None)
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
