//! OpenAI Responses API streaming support.
//!
//! Reasoning models return opaque `reasoning` output items that must be sent
//! back, with the other output items of the turn and in their original order,
//! for the model to continue its reasoning after a tool call. The adapter
//! records a turn's output items in the request's
//! [`ProviderStateSink`](crate::ProviderStateSink) and replays them from the
//! assistant message's provider state.
//! <https://developers.openai.com/api/docs/guides/reasoning#keeping-reasoning-items-in-context>
//!
//! The older `metadata.openai_responses.reasoning_items` on an assistant
//! message is still honoured: those items are sent before the message and its
//! function calls.

use std::{
    collections::{BTreeMap, BTreeSet},
    time::Duration,
};

use async_trait::async_trait;
use eventsource_stream::Eventsource;
use futures::StreamExt;
use harness_core::{ContentPart, Message, Role, ToolCall, ToolSpec, Usage};
use reqwest::{Client, StatusCode, header};
use secrecy::{ExposeSecret, SecretString};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use crate::{
    CompletionRequest, ModelCatalog, ModelOption, ModelProvider, ProviderError, ProviderErrorKind,
    ProviderId, ProviderStateSink, ProviderStream, RateLimitTracker, ReasoningControl, StopReason,
    StreamEvent, TopEffort, http, image, provider_state,
};

/// Key of this adapter's entry in a message's provider state.
const STATE_API: &str = "openai_responses";

pub struct OpenAiResponsesProvider {
    client: Client,
    api_key: SecretString,
    base_url: String,
    rate_limits: Option<RateLimitTracker>,
    catalog: ModelCatalog,
}

impl OpenAiResponsesProvider {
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
            rate_limits: None,
            catalog: ModelCatalog::built_in(),
        })
    }

    /// Replaces the catalog consulted for each model's reasoning scale and
    /// sampling restrictions. The default is the built-in catalog. A model
    /// the catalog does not know is treated as a reasoning model.
    #[must_use]
    pub fn with_catalog(mut self, catalog: ModelCatalog) -> Self {
        self.catalog = catalog;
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

    /// Records the rate-limit headers of every response into `rate_limits`.
    #[must_use]
    pub fn with_rate_limits(mut self, rate_limits: RateLimitTracker) -> Self {
        self.rate_limits = Some(rate_limits);
        self
    }

    fn endpoint(&self) -> String {
        format!("{}/responses", self.base_url)
    }
}

#[async_trait]
impl ModelProvider for OpenAiResponsesProvider {
    fn id(&self) -> &str {
        "openai-responses"
    }

    async fn complete(
        &self,
        request: CompletionRequest,
        cancellation: CancellationToken,
    ) -> Result<ProviderStream, ProviderError> {
        if cancellation.is_cancelled() {
            return Err(ProviderError::cancelled());
        }
        let body = request_body(&request, &self.catalog)?;
        let mut builder = self
            .client
            .post(self.endpoint())
            .bearer_auth(self.api_key.expose_secret())
            .header(header::ACCEPT, "text/event-stream");
        if let Some(request_id) = http::client_request_id(&request.metadata) {
            builder = builder.header(http::OPENAI_CLIENT_REQUEST_ID, request_id);
        }
        let response = tokio::select! {
            biased;
            () = cancellation.cancelled() => return Err(ProviderError::cancelled()),
            response = builder.json(&body).send() => {
                response.map_err(|error| http::transport_error(&error))?
            }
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
            let message = tokio::select! {
                biased;
                () = cancellation.cancelled() => return Err(ProviderError::cancelled()),
                message = http::read_error_body(response) => message,
            };
            let mut error = api_error(status, &message, retry_after);
            if let Some(request_id) = request_id {
                error.message.push_str(&format!(" (request {request_id})"));
            }
            return Err(error);
        }
        let capture = request.provider_state.map(|sink| (sink, request.model));
        Ok(Box::pin(responses_stream(response, cancellation, capture)))
    }
}

fn request_body(
    request: &CompletionRequest,
    catalog: &ModelCatalog,
) -> Result<Value, ProviderError> {
    let spec = catalog.find_for_provider(ProviderId::OpenAi, &request.model);
    image::validate(request, &image::OPENAI, spec)?;
    let mut input = Vec::new();
    for message in &request.messages {
        append_message(&mut input, message)?;
    }
    let mut body = json!({
        "model": request.model,
        "input": input,
        "max_output_tokens": request.max_output_tokens,
        "stream": true,
        "include": ["reasoning.encrypted_content"],
    });
    if let Some(reasoning) = request.reasoning {
        // `reasoning.effort` values are model-dependent; `summary: "auto"`
        // asks for the most detailed summary the model offers, which is what
        // the adapter streams as reasoning text.
        // <https://developers.openai.com/api/docs/guides/reasoning#reasoning-effort>
        // <https://developers.openai.com/api/docs/guides/reasoning#reasoning-summaries>
        let top = match spec.map(|spec| spec.reasoning_control) {
            Some(ReasoningControl::Effort { top, .. }) => Some(top),
            Some(ReasoningControl::None) => None,
            // No OpenAI model takes a budget, and a model newer than the
            // catalog is assumed to reason: both get the common scale.
            Some(ReasoningControl::Budget) | None => Some(TopEffort::High),
        };
        match top {
            Some(top) => {
                if reasoning.budget_tokens.is_some() {
                    tracing::debug!(
                        model = %request.model,
                        "OpenAI models are steered by effort; the thinking budget is ignored"
                    );
                }
                body["reasoning"] =
                    json!({"effort": top.wire_name(reasoning.effort), "summary": "auto"});
            }
            None => tracing::debug!(
                model = %request.model,
                "model does not support reasoning; the reasoning option is ignored"
            ),
        }
    }
    if let Some(temperature) = request.temperature {
        if spec.is_none_or(|spec| spec.supports(ModelOption::Temperature)) {
            body["temperature"] = json!(temperature);
        } else {
            tracing::debug!(
                model = %request.model,
                temperature,
                "model does not accept a sampling temperature; it is not sent"
            );
        }
    }
    if !request.tools.is_empty() {
        body["tools"] = request.tools.iter().map(tool_json).collect();
        body["tool_choice"] = json!("auto");
    }
    if !request.metadata.is_null() {
        body["metadata"] = request_metadata(&request.metadata)?;
    }
    Ok(body)
}

fn request_metadata(value: &Value) -> Result<Value, ProviderError> {
    let object = value.as_object().ok_or_else(|| {
        ProviderError::new(ProviderErrorKind::InvalidRequest, "request metadata must be an object")
    })?;
    let mut metadata = serde_json::Map::with_capacity(object.len());
    for (key, value) in object {
        let value = match value {
            Value::String(value) => value.clone(),
            Value::Number(_) | Value::Bool(_) => value.to_string(),
            _ => {
                return Err(ProviderError::new(
                    ProviderErrorKind::InvalidRequest,
                    format!("request metadata value for {key:?} must be a scalar"),
                ));
            }
        };
        metadata.insert(key.clone(), Value::String(value));
    }
    Ok(Value::Object(metadata))
}

fn append_message(input: &mut Vec<Value>, message: &Message) -> Result<(), ProviderError> {
    match message.role {
        Role::System | Role::User => {
            let role = if message.role == Role::System { "system" } else { "user" };
            input.push(json!({
                "role": role,
                "content": message.content.iter().map(|part| input_content_json(part, message.role)).collect::<Result<Vec<_>, _>>()?,
            }));
        }
        Role::Assistant => {
            if let Some(items) = replayed_output_items(message) {
                input.extend(items);
                return Ok(());
            }
            input.extend(reasoning_replay_items(message)?);
            let content = message
                .content
                .iter()
                .filter(|part| !matches!(part, ContentPart::Text { text } if text.is_empty()))
                .map(assistant_content_json)
                .collect::<Result<Vec<_>, _>>()?;
            if !content.is_empty() {
                input.push(json!({"type": "message", "role": "assistant", "content": content}));
            }
            input.extend(message.tool_calls.iter().map(|call| {
                json!({
                    "type": "function_call",
                    "call_id": call.id,
                    "name": call.name,
                    "arguments": call.arguments.to_string(),
                })
            }));
        }
        Role::Tool => {
            let call_id = message.tool_call_id.as_ref().ok_or_else(|| {
                ProviderError::new(
                    ProviderErrorKind::InvalidRequest,
                    "tool message has no tool_call_id",
                )
            })?;
            // The output of a function call is a string or, for functions
            // that return images, an array of `input_text` and `input_image`.
            // <https://developers.openai.com/api/docs/guides/function-calling>
            let output = if image::has_images(message) {
                message
                    .content
                    .iter()
                    .filter(|part| !matches!(part, ContentPart::Text { text } if text.is_empty()))
                    .map(|part| input_content_json(part, Role::User))
                    .collect::<Result<Value, _>>()?
            } else {
                json!(message.text())
            };
            input.push(json!({
                "type": "function_call_output",
                "call_id": call_id,
                "output": output,
            }));
        }
    }
    Ok(())
}

/// The turn's output items as OpenAI returned them, from the provider state.
///
/// They are replayed verbatim, which keeps each reasoning item next to the
/// function call it led to and preserves fields such as a message's `phase`.
/// If the message no longer matches the items (its text was edited, a call
/// was removed), `None` falls back to rebuilding the turn from the message,
/// without reasoning.
fn replayed_output_items(message: &Message) -> Option<Vec<Value>> {
    let items = provider_state::for_api(message, STATE_API)?.get("output")?.as_array()?;
    let mut calls = message.tool_calls.iter();
    let mut text = String::new();
    let mut consistent = true;
    for item in items {
        match item_type(item) {
            Some("reasoning") => {}
            Some("message") => {
                for part in item.get("content").and_then(Value::as_array).into_iter().flatten() {
                    if part.get("type").and_then(Value::as_str) == Some("output_text") {
                        text.push_str(part.get("text").and_then(Value::as_str).unwrap_or_default());
                    }
                }
            }
            Some("function_call") => {
                let field = |name: &str| item.get(name).and_then(Value::as_str);
                consistent &= calls.next().is_some_and(|call| {
                    field("call_id") == Some(call.id.0.as_str())
                        && field("name") == Some(call.name.as_str())
                });
            }
            _ => consistent = false,
        }
    }
    if !consistent || calls.next().is_some() || text != message.text() {
        tracing::debug!(
            message = %message.id,
            "assistant message no longer matches its recorded output items; \
             sending it without reasoning items"
        );
        return None;
    }
    Some(items.clone())
}

fn reasoning_replay_items(message: &Message) -> Result<Vec<Value>, ProviderError> {
    let Some(metadata) = message.metadata.get("openai_responses") else {
        return Ok(Vec::new());
    };
    if metadata.is_null() {
        return Ok(Vec::new());
    }
    let metadata = metadata.as_object().ok_or_else(|| {
        ProviderError::new(
            ProviderErrorKind::InvalidRequest,
            "openai_responses message metadata must be an object",
        )
    })?;
    if metadata.contains_key("reasoning_items") && metadata.contains_key("reasoning") {
        return Err(ProviderError::new(
            ProviderErrorKind::InvalidRequest,
            "openai_responses metadata contains duplicate reasoning item fields",
        ));
    }
    let Some(items) = metadata.get("reasoning_items").or_else(|| metadata.get("reasoning")) else {
        return Ok(Vec::new());
    };
    let items = items.as_array().ok_or_else(|| {
        ProviderError::new(
            ProviderErrorKind::InvalidRequest,
            "openai_responses reasoning items must be an array",
        )
    })?;
    items
        .iter()
        .map(|item| {
            let object = item.as_object().ok_or_else(|| {
                ProviderError::new(
                    ProviderErrorKind::InvalidRequest,
                    "reasoning replay item must be an object",
                )
            })?;
            if object.get("type").and_then(Value::as_str) != Some("reasoning") {
                return Err(ProviderError::new(
                    ProviderErrorKind::InvalidRequest,
                    "reasoning replay item has an invalid type",
                ));
            }
            Ok(item.clone())
        })
        .collect()
}

fn input_content_json(part: &ContentPart, role: Role) -> Result<Value, ProviderError> {
    match part {
        ContentPart::Text { text } => Ok(json!({"type": "input_text", "text": text})),
        ContentPart::Image { media_type, data } if role == Role::User => Ok(json!({
            "type": "input_image",
            "image_url": format!("data:{};base64,{data}", image::media_type(media_type, data)),
        })),
        ContentPart::Image { .. } => Err(ProviderError::new(
            ProviderErrorKind::InvalidRequest,
            "only user messages can contain images",
        )),
    }
}

fn assistant_content_json(part: &ContentPart) -> Result<Value, ProviderError> {
    match part {
        ContentPart::Text { text } => Ok(json!({"type": "output_text", "text": text})),
        ContentPart::Image { .. } => Err(ProviderError::new(
            ProviderErrorKind::InvalidRequest,
            "assistant messages cannot replay images",
        )),
    }
}

fn tool_json(tool: &ToolSpec) -> Value {
    json!({
        "type": "function",
        "name": tool.name,
        "description": tool.description,
        "parameters": tool.input_schema,
    })
}

#[derive(Default)]
struct ResponseState {
    pending_calls: BTreeMap<String, PendingFunctionCall>,
    completed_call_items: BTreeSet<String>,
    text_delta_items: BTreeSet<String>,
    reasoning_delta_items: BTreeSet<String>,
    emitted_tool_call: bool,
    /// Completed output items by position, kept for the provider state.
    output_items: BTreeMap<u64, Value>,
    has_reasoning_item: bool,
}

struct EventBatch {
    events: Vec<StreamEvent>,
    terminal: Option<TerminalResponse>,
}

impl EventBatch {
    fn events(events: Vec<StreamEvent>) -> Self {
        Self { events, terminal: None }
    }

    fn empty() -> Self {
        Self::events(Vec::new())
    }
}

struct TerminalResponse {
    usage: Option<Usage>,
    stop_reason: StopReason,
}

impl ResponseState {
    fn handle(&mut self, value: &Value) -> Result<EventBatch, ProviderError> {
        match value.get("type").and_then(Value::as_str).unwrap_or("") {
            "response.output_item.added" => {
                let item = required_item(value)?;
                if item_type(item) == Some("function_call") {
                    let pending = PendingFunctionCall::from_item(item)?;
                    if self.pending_calls.insert(pending.item_id.clone(), pending).is_some() {
                        return Err(protocol_error("duplicate function call output item"));
                    }
                }
                Ok(EventBatch::empty())
            }
            "response.output_item.done" => self.output_item_done(value),
            "response.output_text.delta" => {
                let delta = required_string(value, "delta", "text delta")?;
                if let Some(item_id) = value.get("item_id").and_then(Value::as_str) {
                    self.text_delta_items.insert(item_id.to_owned());
                }
                Ok(nonempty_delta(delta, false))
            }
            "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => {
                let delta = required_string(value, "delta", "reasoning delta")?;
                if let Some(item_id) = value.get("item_id").and_then(Value::as_str) {
                    self.reasoning_delta_items.insert(item_id.to_owned());
                }
                Ok(nonempty_delta(delta, true))
            }
            "response.function_call_arguments.delta" => {
                let item_id = required_string(value, "item_id", "function argument delta")?;
                let delta = required_string(value, "delta", "function argument delta")?;
                let pending = self
                    .pending_calls
                    .get_mut(item_id)
                    .ok_or_else(|| protocol_error("function argument delta has no output item"))?;
                pending.arguments.push_str(delta);
                Ok(EventBatch::empty())
            }
            "response.function_call_arguments.done" => {
                let item_id = required_string(value, "item_id", "function argument completion")?;
                if self.completed_call_items.contains(item_id) {
                    return Ok(EventBatch::empty());
                }
                let pending = self.pending_calls.remove(item_id).ok_or_else(|| {
                    protocol_error("function argument completion has no output item")
                })?;
                let arguments = value.get("arguments").and_then(Value::as_str);
                self.finish_call(pending, arguments).map(|call| EventBatch::events(vec![call]))
            }
            "response.completed" | "response.incomplete" => {
                if !self.pending_calls.is_empty() {
                    return Err(protocol_error("response ended with an incomplete function call"));
                }
                let response = value.get("response").ok_or_else(|| {
                    protocol_error("terminal response event has no response object")
                })?;
                let usage = response.get("usage").filter(|usage| !usage.is_null()).map(parse_usage);
                let stop_reason = if value.get("type").and_then(Value::as_str)
                    == Some("response.incomplete")
                    || response.get("status").and_then(Value::as_str) == Some("incomplete")
                {
                    match response.pointer("/incomplete_details/reason").and_then(Value::as_str) {
                        Some("max_output_tokens") | Some("max_tokens") => StopReason::MaxTokens,
                        _ => StopReason::EndTurn,
                    }
                } else if self.emitted_tool_call {
                    StopReason::ToolUse
                } else {
                    StopReason::EndTurn
                };
                Ok(EventBatch {
                    events: Vec::new(),
                    terminal: Some(TerminalResponse { usage, stop_reason }),
                })
            }
            "response.failed" | "response.error" => Err(stream_api_error(value)),
            _ => Ok(EventBatch::empty()),
        }
    }

    /// Keeps a completed output item for the provider state.
    fn record_output_item(&mut self, value: &Value, item: &Value) {
        if !matches!(item_type(item), Some("reasoning" | "message" | "function_call")) {
            return;
        }
        self.has_reasoning_item |= item_type(item) == Some("reasoning");
        let next = self.output_items.keys().next_back().map_or(0, |last| last + 1);
        let index = value.get("output_index").and_then(Value::as_u64).unwrap_or(next);
        self.output_items.insert(index, item.clone());
    }

    /// The provider state of a finished turn, when it contains reasoning.
    fn provider_state(&mut self, model: &str) -> Option<Value> {
        if !self.has_reasoning_item {
            return None;
        }
        let output = std::mem::take(&mut self.output_items).into_values().collect::<Vec<_>>();
        Some(provider_state::wrap(STATE_API, json!({"model": model, "output": output})))
    }

    fn output_item_done(&mut self, value: &Value) -> Result<EventBatch, ProviderError> {
        let item = required_item(value)?;
        self.record_output_item(value, item);
        match item_type(item) {
            Some("function_call") => {
                let item_id = required_string(item, "id", "function call output item")?;
                if self.completed_call_items.contains(item_id) {
                    return Ok(EventBatch::empty());
                }
                let pending = self
                    .pending_calls
                    .remove(item_id)
                    .map_or_else(|| PendingFunctionCall::from_item(item), Ok)?;
                let arguments = item.get("arguments").and_then(Value::as_str);
                self.finish_call(pending, arguments).map(|call| EventBatch::events(vec![call]))
            }
            Some("message") => {
                let item_id = item.get("id").and_then(Value::as_str).unwrap_or_default();
                if self.text_delta_items.contains(item_id) {
                    return Ok(EventBatch::empty());
                }
                let mut events = Vec::new();
                for part in item.get("content").and_then(Value::as_array).into_iter().flatten() {
                    if part.get("type").and_then(Value::as_str) == Some("output_text")
                        && let Some(text) = part.get("text").and_then(Value::as_str)
                        && !text.is_empty()
                    {
                        events.push(StreamEvent::TextDelta(text.to_owned()));
                    }
                }
                Ok(EventBatch::events(events))
            }
            Some("reasoning") => {
                let item_id = item.get("id").and_then(Value::as_str).unwrap_or_default();
                if self.reasoning_delta_items.contains(item_id) {
                    return Ok(EventBatch::empty());
                }
                let mut events = Vec::new();
                for field in ["summary", "content"] {
                    for part in item.get(field).and_then(Value::as_array).into_iter().flatten() {
                        if let Some(text) = part.get("text").and_then(Value::as_str)
                            && !text.is_empty()
                        {
                            events.push(StreamEvent::ReasoningDelta(text.to_owned()));
                        }
                    }
                }
                Ok(EventBatch::events(events))
            }
            _ => Ok(EventBatch::empty()),
        }
    }

    fn finish_call(
        &mut self,
        pending: PendingFunctionCall,
        final_arguments: Option<&str>,
    ) -> Result<StreamEvent, ProviderError> {
        let item_id = pending.item_id.clone();
        let call = pending.finish(final_arguments)?;
        self.completed_call_items.insert(item_id);
        self.emitted_tool_call = true;
        Ok(StreamEvent::ToolCall(call))
    }
}

fn nonempty_delta(delta: &str, reasoning: bool) -> EventBatch {
    if delta.is_empty() {
        return EventBatch::empty();
    }
    let event = if reasoning {
        StreamEvent::ReasoningDelta(delta.to_owned())
    } else {
        StreamEvent::TextDelta(delta.to_owned())
    };
    EventBatch::events(vec![event])
}

fn required_item(value: &Value) -> Result<&Value, ProviderError> {
    value
        .get("item")
        .filter(|item| item.is_object())
        .ok_or_else(|| protocol_error("response output item event has no item object"))
}

fn item_type(item: &Value) -> Option<&str> {
    item.get("type").and_then(Value::as_str)
}

fn required_string<'a>(
    value: &'a Value,
    field: &str,
    context: &str,
) -> Result<&'a str, ProviderError> {
    value
        .get(field)
        .and_then(Value::as_str)
        .ok_or_else(|| protocol_error(format!("{context} has no valid {field} field")))
}

fn protocol_error(message: impl Into<String>) -> ProviderError {
    ProviderError::new(ProviderErrorKind::Protocol, message)
}

struct PendingFunctionCall {
    item_id: String,
    call_id: String,
    name: String,
    arguments: String,
}

impl PendingFunctionCall {
    fn from_item(item: &Value) -> Result<Self, ProviderError> {
        Ok(Self {
            item_id: required_string(item, "id", "function call output item")?.to_owned(),
            call_id: item.get("call_id").and_then(Value::as_str).unwrap_or_default().to_owned(),
            name: item.get("name").and_then(Value::as_str).unwrap_or_default().to_owned(),
            arguments: item.get("arguments").and_then(Value::as_str).unwrap_or_default().to_owned(),
        })
    }

    fn finish(mut self, final_arguments: Option<&str>) -> Result<ToolCall, ProviderError> {
        if self.call_id.is_empty() || self.name.is_empty() {
            return Err(protocol_error("incomplete function call identity"));
        }
        if let Some(arguments) = final_arguments.filter(|arguments| !arguments.is_empty()) {
            self.arguments = arguments.to_owned();
        }
        let arguments = if self.arguments.trim().is_empty() {
            json!({})
        } else {
            serde_json::from_str(&self.arguments).map_err(|error| {
                protocol_error(format!("malformed function call arguments: {error}"))
            })?
        };
        Ok(ToolCall { id: self.call_id.into(), name: self.name, arguments })
    }
}

fn responses_stream(
    response: reqwest::Response,
    cancellation: CancellationToken,
    capture: Option<(ProviderStateSink, String)>,
) -> impl futures::Stream<Item = Result<StreamEvent, ProviderError>> + Send {
    async_stream::stream! {
        let mut events = response.bytes_stream().eventsource();
        let mut state = ResponseState::default();
        let terminal = loop {
            let next = tokio::select! {
                biased;
                () = cancellation.cancelled() => {
                    yield Err(ProviderError::cancelled());
                    return;
                }
                next = events.next() => next,
            };
            let Some(next) = next else { break None; };
            let event = match next {
                Ok(event) => event,
                Err(error) => {
                    yield Err(ProviderError::new(ProviderErrorKind::Network, error.to_string()));
                    return;
                }
            };
            if event.data == "[DONE]" {
                break None;
            }
            let value: Value = match serde_json::from_str(&event.data) {
                Ok(value) => value,
                Err(error) => {
                    yield Err(protocol_error(format!("invalid stream JSON: {error}")));
                    return;
                }
            };
            let batch = match state.handle(&value) {
                Ok(batch) => batch,
                Err(error) => {
                    yield Err(error);
                    return;
                }
            };
            for event in batch.events {
                yield Ok(event);
            }
            if let Some(terminal) = batch.terminal {
                break Some(terminal);
            }
        };
        let Some(terminal) = terminal else {
            yield Err(protocol_error("response stream ended without a terminal response event"));
            return;
        };
        if let Some(usage) = terminal.usage {
            yield Ok(StreamEvent::Usage(usage));
        }
        if let Some((sink, model)) = capture
            && let Some(provider_state) = state.provider_state(&model)
        {
            sink.set(provider_state);
        }
        yield Ok(StreamEvent::Done(terminal.stop_reason));
    }
}

/// Converts provider usage into Harness usage, whose categories are disjoint:
/// `input_tokens` excludes the tokens also counted as cache reads or writes.
///
/// `usage.input_tokens` is the whole prompt; `input_tokens_details` breaks
/// out `cached_tokens` and `cache_write_tokens`, which do not overlap.
/// <https://developers.openai.com/api/docs/guides/prompt-caching>
fn parse_usage(value: &Value) -> Usage {
    let prompt_tokens = value.get("input_tokens").and_then(Value::as_u64).unwrap_or(0);
    let cache_read_tokens = value
        .pointer("/input_tokens_details/cached_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0)
        .min(prompt_tokens);
    let cache_write_tokens = value
        .pointer("/input_tokens_details/cache_write_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0)
        .min(prompt_tokens - cache_read_tokens);
    Usage {
        input_tokens: prompt_tokens - cache_read_tokens - cache_write_tokens,
        output_tokens: value.get("output_tokens").and_then(Value::as_u64).unwrap_or(0),
        cache_read_tokens,
        cache_write_tokens,
    }
}

fn stream_api_error(value: &Value) -> ProviderError {
    let error = value.pointer("/response/error").or_else(|| value.get("error")).unwrap_or(value);
    let code = error.get("code").and_then(Value::as_str).unwrap_or("unknown_error");
    let message = error
        .get("message")
        .and_then(Value::as_str)
        .map_or_else(|| error.to_string(), str::to_owned);
    let kind = match code {
        "invalid_api_key" | "authentication_error" => ProviderErrorKind::Authentication,
        "rate_limit_exceeded" | "rate_limit_error" => ProviderErrorKind::RateLimited,
        "invalid_request_error" => ProviderErrorKind::InvalidRequest,
        _ => ProviderErrorKind::Server,
    };
    ProviderError::new(kind, format!("OpenAI Responses {code}: {message}"))
}

fn api_error(status: StatusCode, body: &str, retry_after: Option<Duration>) -> ProviderError {
    let mut error = ProviderError::new(
        http::kind_for_status(status),
        format!("OpenAI Responses HTTP {}: {}", status.as_u16(), http::excerpt(body.trim())),
    );
    error.retry_after = retry_after;
    error
}

#[cfg(test)]
mod request_id_tests {
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };

    use super::*;

    /// Answers each connection with HTTP 400 and returns the request heads.
    async fn rejecting_server(
        connections: usize,
    ) -> (String, tokio::task::JoinHandle<Vec<String>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let mut heads = Vec::new();
            for _ in 0..connections {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut received = Vec::new();
                let mut buffer = [0_u8; 4096];
                loop {
                    let read = socket.read(&mut buffer).await.unwrap();
                    received.extend_from_slice(&buffer[..read]);
                    if read == 0 || String::from_utf8_lossy(&received).contains("\"stream\":true") {
                        break;
                    }
                }
                let body = r#"{"error":{"message":"bad request"}}"#;
                let response = format!(
                    "HTTP/1.1 400 Bad Request\r\nx-request-id: req_server_1\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                socket.write_all(response.as_bytes()).await.unwrap();
                heads.push(String::from_utf8_lossy(&received).to_ascii_lowercase());
            }
            heads
        });
        (format!("http://{address}"), server)
    }

    #[tokio::test]
    async fn every_attempt_of_a_step_carries_the_same_client_request_id() {
        let (base_url, server) = rejecting_server(3).await;
        let provider =
            OpenAiResponsesProvider::new(SecretString::from("secret"), base_url).unwrap();
        let request = |step: u32, run: Option<&str>| {
            let mut request = CompletionRequest::new("gpt-4.1", vec![Message::user("hi")]);
            request.metadata = match run {
                Some(run) => json!({"run_id": run, "step": step}),
                None => Value::Null,
            };
            request
        };
        let mut errors = Vec::new();
        for request in [request(4, Some("run-9")), request(4, Some("run-9")), request(1, None)] {
            errors.push(provider.complete(request, CancellationToken::new()).await.err().unwrap());
        }
        let heads = server.await.unwrap();
        assert!(heads[0].contains("x-client-request-id: harness-run-9-4"), "{}", heads[0]);
        assert!(heads[1].contains("x-client-request-id: harness-run-9-4"), "{}", heads[1]);
        assert!(!heads[2].contains("x-client-request-id"), "{}", heads[2]);
        // The provider's own request ID is reported with the failure.
        assert_eq!(errors[0].kind, ProviderErrorKind::InvalidRequest);
        assert!(errors[0].message.ends_with("(request req_server_1)"), "{}", errors[0]);
    }
}

#[cfg(test)]
mod image_tests {
    use super::*;
    use crate::image::test_images::{JPEG, PNG};

    fn image(media_type: &str, data: &str) -> ContentPart {
        ContentPart::Image { media_type: media_type.into(), data: data.into() }
    }

    #[test]
    fn user_images_are_input_images_and_tool_images_join_the_function_output() {
        let mut user = Message::user("What changed?");
        user.content.push(image("image/png", PNG));
        let mut tool = Message::tool("call_1".into(), "screenshot", "after the click");
        tool.content.push(image("image/png", JPEG));
        let mut image_only = Message::tool("call_2".into(), "screenshot", "");
        image_only.content.push(image("image/png", PNG));
        let request = CompletionRequest::new("gpt-6.2-sol", vec![user, tool, image_only]);
        let body = request_body(&request, &ModelCatalog::built_in()).unwrap();
        assert_eq!(
            body["input"],
            json!([
                {"role": "user", "content": [
                    {"type": "input_text", "text": "What changed?"},
                    {"type": "input_image", "image_url": format!("data:image/png;base64,{PNG}")},
                ]},
                {"type": "function_call_output", "call_id": "call_1", "output": [
                    {"type": "input_text", "text": "after the click"},
                    {"type": "input_image", "image_url": format!("data:image/jpeg;base64,{JPEG}")},
                ]},
                {"type": "function_call_output", "call_id": "call_2", "output": [
                    {"type": "input_image", "image_url": format!("data:image/png;base64,{PNG}")},
                ]},
            ])
        );
    }

    #[test]
    fn text_only_tool_output_stays_a_string_and_bad_images_are_rejected() {
        let tool = Message::tool("call_1".into(), "read_file", "contents");
        let body =
            request_body(&CompletionRequest::new("gpt-4.1", vec![tool]), &ModelCatalog::built_in())
                .unwrap();
        assert_eq!(body["input"][0]["output"], "contents");

        let mut user = Message::user("look");
        user.content.push(image("image/tiff", "AAAA"));
        let error =
            request_body(&CompletionRequest::new("gpt-4.1", vec![user]), &ModelCatalog::built_in())
                .unwrap_err();
        assert_eq!(error.kind, ProviderErrorKind::InvalidRequest);
        assert!(error.message.contains("OpenAI does not accept `image/tiff`"), "{error}");
    }
}

#[cfg(test)]
mod state_tests {
    use super::*;

    fn reasoning_item() -> Value {
        json!({
            "type": "reasoning",
            "id": "rs_1",
            "summary": [{"type": "summary_text", "text": "Need the file."}],
            "encrypted_content": "gAAAA-opaque",
        })
    }

    fn message_item() -> Value {
        json!({
            "type": "message",
            "id": "msg_1",
            "role": "assistant",
            "status": "completed",
            "phase": "commentary",
            "content": [{"type": "output_text", "text": "Reading.", "annotations": []}],
        })
    }

    fn call_item() -> Value {
        json!({
            "type": "function_call",
            "id": "fc_1",
            "call_id": "call_1",
            "name": "read_file",
            "arguments": "{\"path\":\"a.rs\"}",
            "status": "completed",
        })
    }

    fn done(index: u64, item: Value) -> Value {
        json!({"type": "response.output_item.done", "output_index": index, "item": item})
    }

    fn assistant(state: Value) -> Message {
        Message::assistant("Reading.")
            .with_tool_calls(vec![ToolCall {
                id: "call_1".into(),
                name: "read_file".into(),
                arguments: json!({"path": "a.rs"}),
            }])
            .with_provider_state(state)
    }

    fn turn_state() -> Value {
        json!({"openai_responses": {
            "model": "gpt-6.2-sol",
            "output": [reasoning_item(), message_item(), call_item()],
        }})
    }

    #[test]
    fn completed_output_items_become_the_turn_state_in_output_order() {
        let mut state = ResponseState::default();
        // Items may complete out of order; `output_index` decides.
        for event in [done(1, message_item()), done(0, reasoning_item()), done(2, call_item())] {
            state.handle(&event).unwrap();
        }
        // Items this adapter never sends back are left out.
        state.handle(&done(3, json!({"type": "web_search_call", "id": "ws_1"}))).unwrap();
        assert_eq!(state.provider_state("gpt-6.2-sol"), Some(turn_state()));
    }

    #[test]
    fn a_turn_without_reasoning_items_has_no_state() {
        let mut state = ResponseState::default();
        state.handle(&done(0, message_item())).unwrap();
        state.handle(&done(1, call_item())).unwrap();
        assert_eq!(state.provider_state("gpt-4.1"), None);
    }

    #[test]
    fn the_recorded_items_are_replayed_verbatim_before_the_tool_output() {
        let request = CompletionRequest::new(
            "gpt-6.2-sol",
            vec![
                Message::user("Fix it"),
                assistant(turn_state()),
                Message::tool("call_1".into(), "read_file", "fn main() {}"),
            ],
        );
        let body = request_body(&request, &ModelCatalog::built_in()).unwrap();
        assert_eq!(
            body["input"],
            json!([
                {"role": "user", "content": [{"type": "input_text", "text": "Fix it"}]},
                reasoning_item(),
                message_item(),
                call_item(),
                {"type": "function_call_output", "call_id": "call_1", "output": "fn main() {}"},
            ])
        );
    }

    #[test]
    fn a_message_that_no_longer_matches_is_rebuilt_without_reasoning() {
        let rebuilt = |message: Message| {
            let mut input = Vec::new();
            append_message(&mut input, &message).unwrap();
            json!(input)
        };
        let plain = json!([
            {"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "Reading."}]},
            {"type": "function_call", "call_id": "call_1", "name": "read_file", "arguments": "{\"path\":\"a.rs\"}"},
        ]);

        let mut renamed = assistant(turn_state());
        renamed.tool_calls[0].name = "other".into();
        assert_eq!(rebuilt(renamed)[1]["name"], "other");

        let mut edited = assistant(turn_state());
        edited.content = vec![ContentPart::text("Reading. [pruned]")];
        assert_eq!(rebuilt(edited)[0]["content"][0]["text"], "Reading. [pruned]");

        let mut extra = assistant(turn_state());
        extra.tool_calls.push(ToolCall::new("list", json!({})));
        assert_eq!(rebuilt(extra).as_array().unwrap().len(), 3);

        for broken in [
            json!({"openai_responses": {"output": [{"type": "web_search_call"}]}}),
            json!({"openai_responses": {"output": "nope"}}),
            json!({"anthropic": {"content": []}}),
        ] {
            assert_eq!(rebuilt(assistant(broken.clone())), plain, "{broken}");
        }
    }

    #[test]
    fn legacy_reasoning_metadata_still_precedes_the_rebuilt_turn() {
        let mut message = Message::assistant("Reading.");
        message.metadata = json!({"openai_responses": {"reasoning_items": [reasoning_item()]}});
        let mut input = Vec::new();
        append_message(&mut input, &message).unwrap();
        assert_eq!(input[0], reasoning_item());
        assert_eq!(input[1]["type"], "message");
    }

    #[tokio::test]
    async fn state_reaches_the_sink_before_done() {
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
            let events = [
                done(0, reasoning_item()),
                json!({"type": "response.output_text.delta", "item_id": "msg_1", "delta": "Reading."}),
                done(1, message_item()),
                done(2, call_item()),
                json!({"type": "response.completed", "response": {
                    "status": "completed",
                    "usage": {"input_tokens": 10, "output_tokens": 5},
                }}),
            ];
            let mut response = String::from(
                "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n",
            );
            for event in events {
                response.push_str(&format!("data: {event}\n\n"));
            }
            socket.write_all(response.as_bytes()).await.unwrap();
        });
        let provider =
            OpenAiResponsesProvider::new(SecretString::from("secret"), format!("http://{address}"))
                .unwrap();
        let sink = ProviderStateSink::new();
        let request = CompletionRequest::new("gpt-6.2-sol", vec![Message::user("Fix it")])
            .with_provider_state(sink.clone());
        let events = provider
            .complete(request, CancellationToken::new())
            .await
            .unwrap()
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        server.await.unwrap();
        assert_eq!(events.last(), Some(&StreamEvent::Done(StopReason::ToolUse)));
        // The summary of a reasoning item that streamed no deltas is still shown.
        assert!(events.contains(&StreamEvent::ReasoningDelta("Need the file.".into())));
        assert_eq!(sink.take(), Some(turn_state()));
    }
}

#[cfg(test)]
mod reasoning_tests {
    use super::*;
    use crate::{ReasoningConfig, ReasoningEffort};

    fn body(model: &str, reasoning: Option<ReasoningConfig>) -> Value {
        let mut request = CompletionRequest::new(model, vec![Message::user("hi")]);
        request.reasoning = reasoning;
        request.max_output_tokens = 300;
        request.temperature = Some(0.5);
        request_body(&request, &ModelCatalog::built_in()).unwrap()
    }

    #[test]
    fn reasoning_models_get_an_effort_and_a_summary() {
        assert_eq!(
            body("gpt-6.2-sol", Some(ReasoningEffort::High.into())),
            json!({
                "model": "gpt-6.2-sol",
                "input": [{"role": "user", "content": [{"type": "input_text", "text": "hi"}]}],
                "max_output_tokens": 300,
                "stream": true,
                "include": ["reasoning.encrypted_content"],
                "reasoning": {"effort": "high", "summary": "auto"},
            })
        );
    }

    #[test]
    fn max_effort_is_clamped_and_budgets_are_ignored() {
        let max = Some(ReasoningConfig::new(ReasoningEffort::Max).with_budget_tokens(50_000));
        for (model, wire) in
            [("gpt-6.3-astra", "max"), ("gpt-5.5", "xhigh"), ("gpt-5.1", "high"), ("gpt-9", "high")]
        {
            assert_eq!(
                body(model, max)["reasoning"],
                json!({"effort": wire, "summary": "auto"}),
                "{model}"
            );
        }
    }

    #[test]
    fn models_without_reasoning_ignore_the_option() {
        let body = body("gpt-4.1", Some(ReasoningEffort::High.into()));
        assert!(body.get("reasoning").is_none());
        assert_eq!(body["temperature"], 0.5);
    }

    #[test]
    fn no_option_sends_no_reasoning_and_fixed_sampling_models_get_no_temperature() {
        let body = body("gpt-6.2-sol", None);
        assert!(body.get("reasoning").is_none());
        assert!(body.get("temperature").is_none());
        // Unknown models get what the caller asked for.
        assert_eq!(self::body("gpt-9", None)["temperature"], 0.5);
    }
}

#[cfg(test)]
mod usage_tests {
    use super::*;

    #[test]
    fn cache_reads_and_writes_are_subtracted_from_the_prompt() {
        // The worked example from the prompt-caching guide.
        let usage = parse_usage(&json!({
            "input_tokens": 12_000,
            "output_tokens": 300,
            "input_tokens_details": {"cached_tokens": 4_000, "cache_write_tokens": 7_000},
        }));
        assert_eq!(
            usage,
            Usage {
                input_tokens: 1_000,
                output_tokens: 300,
                cache_read_tokens: 4_000,
                cache_write_tokens: 7_000,
            }
        );
        let odd = parse_usage(&json!({
            "input_tokens": 10,
            "input_tokens_details": {"cached_tokens": 50, "cache_write_tokens": 50},
        }));
        assert_eq!((odd.input_tokens, odd.cache_read_tokens, odd.cache_write_tokens), (0, 10, 0));
    }
}

#[cfg(test)]
mod tests {
    use harness_core::{ContentPart, Message, ToolCall};
    use secrecy::SecretString;

    use super::*;

    #[test]
    fn serializes_native_messages_tools_and_reasoning_replay() {
        let mut user = Message::user("inspect this");
        user.content
            .push(ContentPart::Image { media_type: "image/png".into(), data: "AAAA".into() });
        let mut assistant = Message::assistant("checking").with_tool_calls(vec![ToolCall {
            id: "call-1".into(),
            name: "read_file".into(),
            arguments: json!({"path": "a.rs"}),
        }]);
        assistant.metadata = json!({
            "openai_responses": {
                "reasoning_items": [{
                    "id": "rs_1",
                    "type": "reasoning",
                    "encrypted_content": "encrypted"
                }]
            }
        });
        let request = CompletionRequest {
            model: "gpt-test".into(),
            messages: vec![
                Message::system("be careful"),
                user,
                assistant,
                Message::tool("call-1".into(), "read_file", "contents"),
            ],
            tools: vec![ToolSpec {
                name: "read_file".into(),
                description: "Read a file".into(),
                input_schema: json!({"type": "object"}),
            }],
            max_output_tokens: 123,
            temperature: Some(0.2),
            metadata: json!({"run_id": "run-1", "step": 2}),
            ..CompletionRequest::default()
        };

        let body = request_body(&request, &ModelCatalog::built_in()).unwrap();
        assert_eq!(body["include"], json!(["reasoning.encrypted_content"]));
        assert_eq!(body["metadata"], json!({"run_id": "run-1", "step": "2"}));
        assert_eq!(body["input"][0]["role"], "system");
        assert_eq!(body["input"][1]["content"][1]["type"], "input_image");
        assert_eq!(body["input"][2]["type"], "reasoning");
        assert_eq!(body["input"][2]["encrypted_content"], "encrypted");
        assert_eq!(body["input"][3]["content"][0]["type"], "output_text");
        assert_eq!(body["input"][4]["type"], "function_call");
        assert_eq!(body["input"][4]["call_id"], "call-1");
        assert_eq!(body["input"][4]["arguments"], "{\"path\":\"a.rs\"}");
        assert_eq!(body["input"][5]["type"], "function_call_output");
        assert_eq!(body["input"][5]["output"], "contents");
        assert_eq!(body["tools"][0]["name"], "read_file");
        assert_eq!(body["tools"][0]["parameters"]["type"], "object");
    }

    #[test]
    fn rejects_non_reasoning_replay_items() {
        let mut message = Message::assistant("answer");
        message.metadata = json!({
            "openai_responses": {"reasoning_items": [{"type": "message"}]}
        });
        let error =
            request_body(&CompletionRequest::new("test", vec![message]), &ModelCatalog::built_in())
                .unwrap_err();
        assert_eq!(error.kind, ProviderErrorKind::InvalidRequest);
    }

    #[test]
    fn provider_uses_responses_endpoint() {
        let provider =
            OpenAiResponsesProvider::new(SecretString::from("secret"), "http://localhost/")
                .unwrap();
        assert_eq!(provider.endpoint(), "http://localhost/responses");
        assert_eq!(provider.id(), "openai-responses");
    }

    #[tokio::test]
    async fn streams_sse_deltas_tool_calls_and_final_usage() {
        let chunks = [
            r#"data: {"type":"response.output_item.added","item":{"id":"rs_1","type":"reasoning","summary":[]}}"#,
            r#"data: {"type":"response.reasoning_summary_text.delta","item_id":"rs_1","delta":"Thinking"}"#,
            r#"data: {"type":"response.output_item.done","item":{"id":"rs_1","type":"reasoning","summary":[{"type":"summary_text","text":"Thinking"}],"encrypted_content":"encrypted"}}"#,
            r#"data: {"type":"response.output_item.added","item":{"id":"msg_1","type":"message","role":"assistant","content":[]}}"#,
            r#"data: {"type":"response.output_text.delta","item_id":"msg_1","delta":"Hello"}"#,
            r#"data: {"type":"response.output_item.done","item":{"id":"msg_1","type":"message","role":"assistant","content":[{"type":"output_text","text":"Hello"}]}}"#,
            r#"data: {"type":"response.output_item.added","item":{"id":"fc_1","type":"function_call","call_id":"call_1","name":"read_file","arguments":""}}"#,
            r#"data: {"type":"response.function_call_arguments.delta","item_id":"fc_1","delta":"{\"path\":"}"#,
            r#"data: {"type":"response.function_call_arguments.delta","item_id":"fc_1","delta":"\"a.rs\"}"}"#,
            r#"data: {"type":"response.function_call_arguments.done","item_id":"fc_1","arguments":"{\"path\":\"a.rs\"}"}"#,
            r#"data: {"type":"response.output_item.done","item":{"id":"fc_1","type":"function_call","call_id":"call_1","name":"read_file","arguments":"{\"path\":\"a.rs\"}"}}"#,
            r#"data: {"type":"response.completed","response":{"status":"completed","usage":{"input_tokens":20,"output_tokens":8,"input_tokens_details":{"cached_tokens":5}}}}"#,
        ];
        let (base_url, server) = sse_server(&chunks).await;
        let provider =
            OpenAiResponsesProvider::new(SecretString::from("secret"), base_url).unwrap();
        let stream = provider
            .complete(
                CompletionRequest::new("test-model", vec![Message::user("hello")]),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        let events =
            stream.collect::<Vec<_>>().await.into_iter().collect::<Result<Vec<_>, _>>().unwrap();
        let request = server.await.unwrap();

        assert!(request.starts_with("POST /responses HTTP/1.1\r\n"));
        assert!(request.contains("authorization: Bearer secret\r\n"));
        let body: Value = serde_json::from_str(request.split("\r\n\r\n").nth(1).unwrap()).unwrap();
        assert_eq!(body["model"], "test-model");
        assert_eq!(body["input"][0]["content"][0]["type"], "input_text");
        assert_eq!(
            events,
            vec![
                StreamEvent::ReasoningDelta("Thinking".into()),
                StreamEvent::TextDelta("Hello".into()),
                StreamEvent::ToolCall(ToolCall {
                    id: "call_1".into(),
                    name: "read_file".into(),
                    arguments: json!({"path": "a.rs"}),
                }),
                StreamEvent::Usage(Usage {
                    input_tokens: 15,
                    output_tokens: 8,
                    cache_read_tokens: 5,
                    cache_write_tokens: 0,
                }),
                StreamEvent::Done(StopReason::ToolUse),
            ]
        );
    }

    #[tokio::test]
    async fn output_item_done_is_a_complete_event_fallback() {
        let chunks = [
            r#"data: {"type":"response.output_item.done","item":{"id":"msg_1","type":"message","content":[{"type":"output_text","text":"Complete"}]}}"#,
            r#"data: {"type":"response.output_item.done","item":{"id":"fc_1","type":"function_call","call_id":"call_1","name":"ping","arguments":"{}"}}"#,
            r#"data: {"type":"response.incomplete","response":{"status":"incomplete","incomplete_details":{"reason":"max_output_tokens"},"usage":{"input_tokens":3,"output_tokens":2}}}"#,
        ];
        let (base_url, server) = sse_server(&chunks).await;
        let provider =
            OpenAiResponsesProvider::new(SecretString::from("secret"), base_url).unwrap();
        let stream = provider
            .complete(CompletionRequest::new("test-model", vec![]), CancellationToken::new())
            .await
            .unwrap();
        let events =
            stream.collect::<Vec<_>>().await.into_iter().collect::<Result<Vec<_>, _>>().unwrap();
        server.await.unwrap();

        assert_eq!(events[0], StreamEvent::TextDelta("Complete".into()));
        assert!(matches!(events[1], StreamEvent::ToolCall(_)));
        assert_eq!(events[3], StreamEvent::Done(StopReason::MaxTokens));
    }

    #[tokio::test]
    async fn terminal_api_failure_is_a_stream_error() {
        let chunks = [
            r#"data: {"type":"response.failed","response":{"status":"failed","error":{"code":"server_error","message":"model unavailable"}}}"#,
        ];
        let (base_url, server) = sse_server(&chunks).await;
        let provider =
            OpenAiResponsesProvider::new(SecretString::from("secret"), base_url).unwrap();
        let stream = provider
            .complete(CompletionRequest::new("test-model", vec![]), CancellationToken::new())
            .await
            .unwrap();
        let events = stream.collect::<Vec<_>>().await;
        server.await.unwrap();

        assert_eq!(events.len(), 1);
        let error = events.into_iter().next().unwrap().unwrap_err();
        assert_eq!(error.kind, ProviderErrorKind::Server);
        assert!(error.message.contains("model unavailable"));
    }

    #[tokio::test]
    async fn cancellation_interrupts_an_open_sse_stream() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            read_request(&mut socket).await;
            socket
                .write_all(
                    b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\r\ndata: {\"type\":\"response.created\",\"response\":{\"status\":\"in_progress\"}}\n\n",
                )
                .await
                .unwrap();
            let mut byte = [0_u8; 1];
            assert_eq!(socket.read(&mut byte).await.unwrap(), 0);
        });
        let provider =
            OpenAiResponsesProvider::new(SecretString::from("secret"), format!("http://{address}"))
                .unwrap();
        let cancellation = CancellationToken::new();
        let mut stream = provider
            .complete(CompletionRequest::new("test-model", vec![]), cancellation.clone())
            .await
            .unwrap();
        cancellation.cancel();
        let error = stream.next().await.unwrap().unwrap_err();
        assert_eq!(error.kind, ProviderErrorKind::Cancelled);
        drop(stream);
        server.await.unwrap();
    }

    async fn sse_server(chunks: &[&str]) -> (String, tokio::task::JoinHandle<String>) {
        use tokio::io::AsyncWriteExt;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let mut response = String::from(
            "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n",
        );
        for chunk in chunks {
            response.push_str(chunk);
            response.push_str("\n\n");
        }
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let request = read_request(&mut socket).await;
            socket.write_all(response.as_bytes()).await.unwrap();
            request
        });
        (format!("http://{address}"), server)
    }

    async fn read_request(socket: &mut tokio::net::TcpStream) -> String {
        use tokio::io::AsyncReadExt;

        let mut request = Vec::new();
        let mut buffer = [0_u8; 1024];
        loop {
            let read = socket.read(&mut buffer).await.unwrap();
            assert_ne!(read, 0, "client closed before sending a complete request");
            request.extend_from_slice(&buffer[..read]);
            if let Some(headers_end) = request.windows(4).position(|window| window == b"\r\n\r\n") {
                let body_start = headers_end + 4;
                let headers = String::from_utf8_lossy(&request[..headers_end]);
                let content_length = headers
                    .lines()
                    .find_map(|line| {
                        line.strip_prefix("content-length: ")
                            .or_else(|| line.strip_prefix("Content-Length: "))
                    })
                    .and_then(|value| value.parse::<usize>().ok())
                    .unwrap_or(0);
                if request.len() >= body_start + content_length {
                    return String::from_utf8(request).unwrap();
                }
            }
        }
    }
}
