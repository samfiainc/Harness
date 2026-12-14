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
    CompletionRequest, ModelCatalog, ModelOption, ModelProvider, ModelSpec, ProviderError,
    ProviderErrorKind, ProviderId, ProviderStream, RateLimitTracker, ReasoningControl, StopReason,
    StreamEvent, TopEffort, http, image,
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
    /// Describes OpenAI's own models; absent for other servers.
    catalog: Option<ModelCatalog>,
    /// Whether the server is OpenAI's own API.
    official: bool,
    reasoning_effort: Option<bool>,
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
        let official = base_url.contains("://api.openai.com");
        let max_tokens_param =
            if official { MaxTokensParam::MaxCompletionTokens } else { MaxTokensParam::MaxTokens };
        Ok(Self {
            client,
            api_key,
            base_url,
            id: id.to_owned(),
            max_tokens_param,
            stream_usage: true,
            rate_limits: None,
            catalog: (official || id == "openai").then(ModelCatalog::built_in),
            official,
            reasoning_effort: None,
        })
    }

    /// Sets the catalog that describes the models this server offers under
    /// OpenAI's names: which reason, on what scale, and which reject a
    /// sampling temperature. `None` means the server's models are unknown.
    ///
    /// The default is the built-in catalog for OpenAI's own endpoint and
    /// `None` for every other server.
    #[must_use]
    pub fn with_catalog(mut self, catalog: Option<ModelCatalog>) -> Self {
        self.catalog = catalog;
        self
    }

    /// Forces `reasoning_effort` on or off for models the catalog does not
    /// describe.
    ///
    /// By default the field is sent to such a model only on OpenAI's own
    /// endpoint, because servers that do not know the field may reject the
    /// request. Pass `true` for a compatible server that documents it.
    #[must_use]
    pub fn with_reasoning_effort(mut self, enabled: bool) -> Self {
        self.reasoning_effort = Some(enabled);
        self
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

    /// The catalog entry of the requested model, when this server's models
    /// are described by a catalog.
    fn model_spec(&self, request: &CompletionRequest) -> Option<&ModelSpec> {
        self.catalog
            .as_ref()
            .and_then(|catalog| catalog.find_for_provider(ProviderId::OpenAi, &request.model))
    }

    /// The `X-Client-Request-Id` for a request. Only OpenAI documents the
    /// header, so other servers are not sent it.
    fn client_request_id(&self, request: &CompletionRequest) -> Option<String> {
        self.official.then(|| http::client_request_id(&request.metadata)).flatten()
    }

    fn body_options(&self, request: &CompletionRequest) -> BodyOptions {
        let spec = self.model_spec(request);
        let unknown_models_reason = self.reasoning_effort.unwrap_or(self.official);
        BodyOptions {
            max_tokens_param: self.max_tokens_param,
            stream_usage: self.stream_usage,
            reasoning_effort: reasoning_effort(request, spec, unknown_models_reason),
            send_temperature: spec.is_none_or(|spec| spec.supports(ModelOption::Temperature)),
        }
    }
}

/// How one request body is phrased for the server and model at hand.
#[derive(Clone, Copy, Debug)]
struct BodyOptions {
    max_tokens_param: MaxTokensParam,
    stream_usage: bool,
    /// The `reasoning_effort` value to send, if any.
    reasoning_effort: Option<&'static str>,
    /// Whether the model accepts a caller-chosen temperature.
    send_temperature: bool,
}

/// The `reasoning_effort` value for a request, or `None` to leave it out.
///
/// Chat Completions takes `reasoning_effort` at the top level; the accepted
/// values depend on the model.
/// <https://developers.openai.com/api/docs/guides/reasoning#reasoning-effort>
fn reasoning_effort(
    request: &CompletionRequest,
    spec: Option<&ModelSpec>,
    unknown_models_reason: bool,
) -> Option<&'static str> {
    let reasoning = request.reasoning?;
    let top = match spec.map(|spec| spec.reasoning_control) {
        Some(ReasoningControl::Effort { top, .. }) => top,
        // No OpenAI model takes a budget; treat one as the common scale.
        Some(ReasoningControl::Budget) => TopEffort::High,
        Some(ReasoningControl::None) => {
            tracing::debug!(
                model = %request.model,
                "model does not support reasoning; the reasoning option is ignored"
            );
            return None;
        }
        None if unknown_models_reason => TopEffort::High,
        None => {
            tracing::debug!(
                model = %request.model,
                "reasoning support of this model is unknown; the reasoning option is ignored \
                 (enable it with OpenAiProvider::with_reasoning_effort)"
            );
            return None;
        }
    };
    if reasoning.budget_tokens.is_some() {
        tracing::debug!(
            model = %request.model,
            "OpenAI models are steered by effort; the thinking budget is ignored"
        );
    }
    Some(top.wire_name(reasoning.effort))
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
        image::validate(&request, &image::OPENAI, self.model_spec(&request))?;
        let body = request_body(&request, self.body_options(&request))?;
        let mut builder =
            self.client.post(self.endpoint()).header(header::ACCEPT, "text/event-stream");
        if let Some(api_key) = &self.api_key {
            builder = builder.bearer_auth(api_key.expose_secret());
        }
        if let Some(request_id) = self.client_request_id(&request) {
            builder = builder.header(http::OPENAI_CLIENT_REQUEST_ID, request_id);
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
            let request_id = http::response_request_id(response.headers());
            let body = tokio::select! {
                biased;
                () = cancellation.cancelled() => return Err(ProviderError::cancelled()),
                body = http::read_error_body(response) => body,
            };
            let mut error = api_error(&self.id, status, &body, retry_after);
            if let Some(request_id) = request_id {
                error.message.push_str(&format!(" (request {request_id})"));
            }
            return Err(error);
        }
        Ok(Box::pin(openai_stream(response.bytes_stream(), cancellation, self.id.clone())))
    }
}

fn request_body(request: &CompletionRequest, options: BodyOptions) -> Result<Value, ProviderError> {
    let mut messages = Vec::with_capacity(request.messages.len());
    // A `tool` message carries text only. Images a tool returned follow the
    // run of tool messages in one user message, after every result of the
    // assistant turn, so the tool messages stay adjacent to their calls.
    let mut tool_images = Vec::new();
    for message in &request.messages {
        if message.role != Role::Tool && !tool_images.is_empty() {
            messages.push(json!({"role": "user", "content": std::mem::take(&mut tool_images)}));
        }
        messages.push(message_json(message)?);
        if message.role == Role::Tool && image::has_images(message) {
            tool_images.push(json!({
                "type": "text",
                "text": format!(
                    "Image output of tool `{}` (call {}):",
                    message.name.as_deref().unwrap_or("unknown"),
                    message.tool_call_id.as_ref().map_or("unknown", |id| id.0.as_str()),
                ),
            }));
            tool_images.extend(
                message
                    .content
                    .iter()
                    .filter(|part| matches!(part, ContentPart::Image { .. }))
                    .map(content_json),
            );
        }
    }
    if !tool_images.is_empty() {
        messages.push(json!({"role": "user", "content": tool_images}));
    }
    let tools = request.tools.iter().map(tool_json).collect::<Vec<_>>();
    let mut body = json!({
        "model": request.model,
        "messages": messages,
        "stream": true,
    });
    body[options.max_tokens_param.field()] = json!(request.max_output_tokens);
    if options.stream_usage {
        body["stream_options"] = json!({ "include_usage": true });
    }
    if let Some(effort) = options.reasoning_effort {
        body["reasoning_effort"] = json!(effort);
    }
    if let Some(temperature) = request.temperature {
        if options.send_temperature {
            body["temperature"] = json!(temperature);
        } else {
            tracing::debug!(
                model = %request.model,
                temperature,
                "model does not accept a sampling temperature; it is not sent"
            );
        }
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
    } else if message.role == Role::Tool && has_image && message.text().trim().is_empty() {
        // Servers reject an empty tool result; the image itself follows in a
        // user message.
        json!("The tool returned an image; it is attached in the next message.")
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
        // <https://developers.openai.com/api/docs/guides/images-vision>
        ContentPart::Image { media_type, data } => json!({
            "type": "image_url",
            "image_url": {
                "url": format!("data:{};base64,{data}", image::media_type(media_type, data))
            }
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
mod request_id_tests {
    use super::*;

    #[test]
    fn only_openais_own_endpoint_gets_a_client_request_id() {
        let mut request = CompletionRequest::new("gpt-5.5", vec![Message::user("hi")]);
        request.metadata = json!({"run_id": "run-1", "step": 2});
        let openai =
            OpenAiProvider::compatible("openai", None, "https://api.openai.com/v1").unwrap();
        assert_eq!(openai.client_request_id(&request).as_deref(), Some("harness-run-1-2"));
        let groq =
            OpenAiProvider::compatible("groq", None, "https://api.groq.com/openai/v1").unwrap();
        assert_eq!(groq.client_request_id(&request), None);

        request.metadata = Value::Null;
        assert_eq!(openai.client_request_id(&request), None);
    }
}

#[cfg(test)]
mod image_tests {
    use super::*;
    use crate::image::test_images::{JPEG, PNG};

    fn image(media_type: &str, data: &str) -> ContentPart {
        ContentPart::Image { media_type: media_type.into(), data: data.into() }
    }

    fn options() -> BodyOptions {
        BodyOptions {
            max_tokens_param: MaxTokensParam::MaxTokens,
            stream_usage: false,
            reasoning_effort: None,
            send_temperature: true,
        }
    }

    fn call(id: &str) -> ToolCall {
        ToolCall { id: id.into(), name: "screenshot".into(), arguments: json!({}) }
    }

    #[test]
    fn user_images_are_data_urls_and_tool_images_follow_the_tool_messages() {
        let mut user = Message::user("Compare these");
        user.content.push(image("image/jpg", JPEG));
        let mut first = Message::tool("call_1".into(), "screenshot", "left window");
        first.content.push(image("image/png", PNG));
        let mut second = Message::tool("call_2".into(), "screenshot", "");
        second.content.push(image("image/png", PNG));
        let request = CompletionRequest::new(
            "gpt-4.1",
            vec![
                user,
                Message::assistant("").with_tool_calls(vec![call("call_1"), call("call_2")]),
                first,
                second,
                Message::user("Which is wider?"),
            ],
        );
        let png_url = format!("data:image/png;base64,{PNG}");
        let body = request_body(&request, options()).unwrap();
        assert_eq!(
            body["messages"],
            json!([
                {"role": "user", "content": [
                    {"type": "text", "text": "Compare these"},
                    {"type": "image_url", "image_url": {"url": format!("data:image/jpeg;base64,{JPEG}")}},
                ]},
                {"role": "assistant", "content": null, "tool_calls": [
                    {"id": "call_1", "type": "function", "function": {"name": "screenshot", "arguments": "{}"}},
                    {"id": "call_2", "type": "function", "function": {"name": "screenshot", "arguments": "{}"}},
                ]},
                // Both tool messages stay adjacent to the assistant turn.
                {"role": "tool", "content": "left window", "tool_call_id": "call_1"},
                {
                    "role": "tool",
                    "content": "The tool returned an image; it is attached in the next message.",
                    "tool_call_id": "call_2",
                },
                {"role": "user", "content": [
                    {"type": "text", "text": "Image output of tool `screenshot` (call call_1):"},
                    {"type": "image_url", "image_url": {"url": png_url}},
                    {"type": "text", "text": "Image output of tool `screenshot` (call call_2):"},
                    {"type": "image_url", "image_url": {"url": png_url}},
                ]},
                {"role": "user", "content": "Which is wider?"},
            ])
        );
    }

    #[test]
    fn tool_images_at_the_end_of_the_conversation_are_still_sent() {
        let mut tool = Message::tool("call_1".into(), "screenshot", "done");
        tool.content.push(image("image/png", PNG));
        let request = CompletionRequest::new(
            "gpt-4.1",
            vec![Message::assistant("").with_tool_calls(vec![call("call_1")]), tool],
        );
        let body = request_body(&request, options()).unwrap();
        let messages = body["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 3);
        assert_eq!(messages[2]["role"], "user");
        assert_eq!(messages[2]["content"][1]["type"], "image_url");
    }

    #[tokio::test]
    async fn invalid_images_and_text_only_models_fail_before_the_network() {
        use crate::{ModelCapabilities, ModelLimits};
        // Nothing listens on this address; a request would be a network error.
        let provider = OpenAiProvider::compatible("openai", None, "http://127.0.0.1:9").unwrap();
        let complete = |provider: OpenAiProvider, model: &'static str, part: ContentPart| async move {
            let mut user = Message::user("look");
            user.content.push(part);
            let request = CompletionRequest::new(model, vec![user]);
            provider.complete(request, CancellationToken::new()).await.err().unwrap()
        };
        let text_only = ModelSpec::new(
            "gpt-text",
            ProviderId::OpenAi,
            "gpt-text",
            ModelCapabilities {
                tools: true,
                vision: false,
                reasoning: false,
                streaming_usage: true,
            },
            ModelLimits { context_tokens: 8_192, max_output_tokens: 1_024 },
        );
        let catalog = ModelCatalog::built_in().with_models([text_only]);

        let error =
            complete(provider.with_catalog(Some(catalog)), "gpt-text", image("image/png", PNG))
                .await;
        assert_eq!(error.kind, ProviderErrorKind::InvalidRequest);
        assert!(error.message.contains("does not accept image input"), "{error}");

        let provider = OpenAiProvider::compatible("openai", None, "http://127.0.0.1:9").unwrap();
        let error = complete(provider, "gpt-4.1", image("image/heic", "AAAA")).await;
        assert_eq!(error.kind, ProviderErrorKind::InvalidRequest);
        assert!(error.message.contains("OpenAI does not accept `image/heic`"), "{error}");
    }
}

#[cfg(test)]
mod reasoning_tests {
    use super::*;
    use crate::{ReasoningConfig, ReasoningEffort};

    fn provider(id: &str, base_url: &str) -> OpenAiProvider {
        OpenAiProvider::compatible(id, None, base_url).unwrap()
    }

    fn body(provider: &OpenAiProvider, model: &str, effort: Option<ReasoningEffort>) -> Value {
        let mut request = CompletionRequest::new(model, vec![Message::user("hi")]);
        request.reasoning = effort.map(Into::into);
        request.max_output_tokens = 256;
        request.temperature = Some(0.25);
        request_body(&request, provider.body_options(&request)).unwrap()
    }

    #[test]
    fn reasoning_models_get_reasoning_effort_and_no_temperature() {
        let openai = provider("openai", "https://api.openai.com/v1");
        assert_eq!(
            body(&openai, "gpt-5.5", Some(ReasoningEffort::Medium)),
            json!({
                "model": "gpt-5.5",
                "stream": true,
                "stream_options": {"include_usage": true},
                "max_completion_tokens": 256,
                "reasoning_effort": "medium",
                "messages": [{"role": "user", "content": "hi"}],
            })
        );
    }

    #[test]
    fn max_effort_is_clamped_to_each_models_scale() {
        let openai = provider("openai", "https://api.openai.com/v1");
        for (model, wire) in [
            ("gpt-6.3-astra", "max"),
            ("gpt-5.6-sol", "max"),
            ("gpt-5.4-mini", "xhigh"),
            ("gpt-5.1", "high"),
            // Newer than the catalog: the scale every model has.
            ("gpt-7", "high"),
        ] {
            let body = body(&openai, model, Some(ReasoningEffort::Max));
            assert_eq!(body["reasoning_effort"], wire, "{model}");
        }
        assert_eq!(body(&openai, "gpt-5.5", Some(ReasoningEffort::Low))["reasoning_effort"], "low");
    }

    #[test]
    fn models_without_reasoning_ignore_the_option_and_keep_temperature() {
        let openai = provider("openai", "https://api.openai.com/v1");
        let body = body(&openai, "gpt-4.1", Some(ReasoningEffort::High));
        assert!(body.get("reasoning_effort").is_none());
        assert_eq!(body["temperature"], 0.25);
        // No reasoning requested: nothing is sent, even to a reasoning model.
        assert!(self::body(&openai, "gpt-5.5", None).get("reasoning_effort").is_none());
    }

    #[test]
    fn other_servers_get_the_field_only_when_enabled() {
        let groq = provider("groq", "https://api.groq.com/openai/v1");
        let ignored = body(&groq, "qwen-qwq-32b", Some(ReasoningEffort::High));
        assert!(ignored.get("reasoning_effort").is_none());
        // Nothing is known about the model, so the temperature is passed on.
        assert_eq!(ignored["temperature"], 0.25);
        // An OpenAI model name on another server is not looked up in the catalog.
        assert!(
            body(&groq, "gpt-5.5", Some(ReasoningEffort::High)).get("reasoning_effort").is_none()
        );

        let enabled = groq.with_reasoning_effort(true);
        assert_eq!(
            body(&enabled, "qwen-qwq-32b", Some(ReasoningEffort::Max))["reasoning_effort"],
            "high"
        );

        let disabled = provider("openai", "https://api.openai.com/v1")
            .with_catalog(None)
            .with_reasoning_effort(false);
        assert!(
            body(&disabled, "gpt-5.5", Some(ReasoningEffort::High))
                .get("reasoning_effort")
                .is_none()
        );
    }

    #[test]
    fn a_budget_is_ignored_in_favour_of_the_effort() {
        let openai = provider("openai", "https://api.openai.com/v1");
        let mut request = CompletionRequest::new("gpt-5.5", vec![Message::user("hi")]);
        request.reasoning = Some(ReasoningConfig::new(ReasoningEffort::High).with_budget_tokens(1));
        let body = request_body(&request, openai.body_options(&request)).unwrap();
        assert_eq!(body["reasoning_effort"], "high");
        assert!(body.to_string().find("budget").is_none());
    }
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
        let options = BodyOptions {
            max_tokens_param: MaxTokensParam::MaxCompletionTokens,
            stream_usage: true,
            reasoning_effort: None,
            send_temperature: true,
        };
        let body = request_body(&request, options).unwrap();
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

        let options = BodyOptions {
            max_tokens_param: MaxTokensParam::MaxTokens,
            stream_usage: false,
            ..options
        };
        let body = request_body(&request, options).unwrap();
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
