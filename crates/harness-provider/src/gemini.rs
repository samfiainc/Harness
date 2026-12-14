use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
};

use async_trait::async_trait;
use eventsource_stream::Eventsource;
use futures::StreamExt;
use harness_core::{ContentPart, Message, Role, ToolCall, ToolCallId, ToolSpec, Usage};
use reqwest::{Client, StatusCode, header};
use secrecy::{ExposeSecret, SecretString};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use crate::{
    CompletionRequest, ModelCatalog, ModelProvider, ModelSpec, ProviderError, ProviderErrorKind,
    ProviderId, ProviderStateSink, ProviderStream, ReasoningControl, StopReason, StreamEvent,
    TopEffort, http, image, provider_state,
};

/// Key of this adapter's entry in a message's provider state.
const STATE_API: &str = "gemini";

/// Documented stand-in for the thought signature of a function call that the
/// API did not produce, such as one from another provider's turn. Gemini 3 and
/// 4 reject the first function call of a step without a signature.
/// <https://aistudio.google.com/docs/thought-signatures?generate-content=true#faqs>
const SKIP_SIGNATURE_VALIDATION: &str = "skip_thought_signature_validator";

pub(crate) const DEFAULT_BASE_URL: &str = "https://generativelanguage.googleapis.com/v1beta";
const MAX_RETAINED_THOUGHT_SIGNATURES: usize = 1024;

type ThoughtSignatures = Arc<Mutex<BTreeMap<String, String>>>;

pub struct GeminiProvider {
    client: Client,
    api_key: SecretString,
    base_url: String,
    thought_signatures: ThoughtSignatures,
    catalog: ModelCatalog,
}

impl GeminiProvider {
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
            thought_signatures: ThoughtSignatures::default(),
            catalog: ModelCatalog::built_in(),
        })
    }

    /// Replaces the catalog consulted for each model's thinking control and
    /// vision support. The default is the built-in catalog. A model the
    /// catalog does not know is treated as a current one.
    #[must_use]
    pub fn with_catalog(mut self, catalog: ModelCatalog) -> Self {
        self.catalog = catalog;
        self
    }

    pub fn from_env() -> Result<Self, ProviderError> {
        let api_key = std::env::var("GEMINI_API_KEY")
            .or_else(|_| std::env::var("GOOGLE_API_KEY"))
            .map_err(|_| {
                ProviderError::new(
                    ProviderErrorKind::Authentication,
                    "GEMINI_API_KEY or GOOGLE_API_KEY is not set",
                )
            })?;
        let base_url = std::env::var("GEMINI_BASE_URL").unwrap_or_else(|_| DEFAULT_BASE_URL.into());
        Self::new(SecretString::from(api_key), base_url)
    }

    fn endpoint(&self, model: &str) -> String {
        let resource = if model.starts_with("models/") || model.starts_with("tunedModels/") {
            model.to_owned()
        } else {
            format!("models/{model}")
        };
        format!("{}/{}:streamGenerateContent?alt=sse", self.base_url, resource)
    }

    fn request_body(&self, request: &CompletionRequest) -> Result<Value, ProviderError> {
        let signatures =
            self.thought_signatures.lock().unwrap_or_else(PoisonError::into_inner).clone();
        request_body(request, &signatures, &self.catalog)
    }
}

/// The model's catalog entry; the `models/` resource prefix is not part of
/// the name the catalog knows.
fn model_spec<'a>(catalog: &'a ModelCatalog, model: &str) -> Option<&'a ModelSpec> {
    catalog.find_for_provider(ProviderId::Gemini, model.strip_prefix("models/").unwrap_or(model))
}

/// The `generationConfig.thinkingConfig` for a request, if any.
///
/// Gemini 3 and 4 are steered by `thinkingLevel`; the 2.5 series only by
/// `thinkingBudget`, which the newer models deprecate and reject when sent
/// together with a level. `includeThoughts` returns thought summaries, which
/// the adapter streams as reasoning text.
/// <https://aistudio.google.com/docs/thinking?generate-content=true#levels-budgets>
fn thinking_config(request: &CompletionRequest, spec: Option<&ModelSpec>) -> Option<Value> {
    let reasoning = request.reasoning?;
    let bare = request.model.strip_prefix("models/").unwrap_or(&request.model);
    let control = match spec {
        Some(spec) => spec.reasoning_control,
        // Not in the catalog: the 2.5 series takes a budget, anything newer
        // a level on the scale every current model has.
        None if bare.starts_with("gemini-2.") => ReasoningControl::Budget,
        None => ReasoningControl::Effort { top: TopEffort::High, on_by_default: true },
    };
    match control {
        ReasoningControl::None => {
            tracing::debug!(
                model = %request.model,
                "model does not support thinking; the reasoning option is ignored"
            );
            None
        }
        ReasoningControl::Effort { top, .. } => {
            if reasoning.budget_tokens.is_some() {
                tracing::debug!(
                    model = %request.model,
                    "model is steered by thinkingLevel; the thinking budget is ignored"
                );
            }
            Some(json!({
                "thinkingLevel": top.wire_name(reasoning.effort),
                "includeThoughts": true,
            }))
        }
        ReasoningControl::Budget => {
            Some(json!({ "thinkingBudget": reasoning.budget(), "includeThoughts": true }))
        }
    }
}

#[async_trait]
impl ModelProvider for GeminiProvider {
    fn id(&self) -> &str {
        "gemini"
    }

    async fn complete(
        &self,
        request: CompletionRequest,
        cancellation: CancellationToken,
    ) -> Result<ProviderStream, ProviderError> {
        if cancellation.is_cancelled() {
            return Err(ProviderError::cancelled());
        }
        let body = self.request_body(&request)?;
        let response = self
            .client
            .post(self.endpoint(&request.model))
            .header("x-goog-api-key", self.api_key.expose_secret())
            .header(header::ACCEPT, "text/event-stream")
            .json(&body);
        let response = tokio::select! {
            biased;
            () = cancellation.cancelled() => return Err(ProviderError::cancelled()),
            response = response.send() => response.map_err(|error| {
                ProviderError::new(ProviderErrorKind::Network, error.to_string())
            })?,
        };
        let status = response.status();
        if !status.is_success() {
            let retry_after = http::retry_after(response.headers());
            let message = tokio::select! {
                biased;
                () = cancellation.cancelled() => return Err(ProviderError::cancelled()),
                message = http::read_error_body(response) => message,
            };
            return Err(api_error(status, &message, retry_after));
        }
        let capture = request.provider_state.map(|sink| (sink, request.model));
        Ok(Box::pin(gemini_stream(
            response,
            cancellation,
            Arc::clone(&self.thought_signatures),
            capture,
        )))
    }
}

fn request_body(
    request: &CompletionRequest,
    thought_signatures: &BTreeMap<String, String>,
    catalog: &ModelCatalog,
) -> Result<Value, ProviderError> {
    let spec = model_spec(catalog, &request.model);
    image::validate(request, &image::GEMINI, spec)?;
    // Function responses can carry images from Gemini 3 on. A model the
    // catalog does not know is assumed to be current unless its name says 2.x.
    let bare_model = request.model.strip_prefix("models/").unwrap_or(&request.model);
    let multimodal_responses = match spec.map(|spec| spec.reasoning_control) {
        Some(ReasoningControl::Effort { .. }) => true,
        Some(_) => false,
        None => !bare_model.starts_with("gemini-2.") && !bare_model.starts_with("gemini-1."),
    };
    let mut system = Vec::new();
    let mut contents: Vec<Value> = Vec::new();
    // Whether the newest content holds nothing but function responses.
    let mut responses_open = false;
    for message in &request.messages {
        if message.role == Role::System {
            system.push(message.text());
        } else if message.role == Role::Tool {
            // The results of one model turn's parallel calls belong in a
            // single user content, after all of the calls; interleaving them
            // is rejected.
            // <https://aistudio.google.com/docs/thought-signatures?generate-content=true#faqs>
            let part = function_response_json(message, multimodal_responses)?;
            match contents.last_mut().and_then(|content| content.get_mut("parts")) {
                Some(Value::Array(parts)) if responses_open => parts.push(part),
                _ => contents.push(json!({ "role": "user", "parts": [part] })),
            }
            responses_open = true;
        } else {
            responses_open = false;
            // Gemini 3 and 4 validate thought signatures on function calls.
            let signatures_required = matches!(
                spec.map(|spec| spec.reasoning_control),
                Some(ReasoningControl::Effort { .. })
            );
            contents.push(message_json(message, thought_signatures, signatures_required)?);
        }
    }
    let mut generation_config = json!({ "maxOutputTokens": request.max_output_tokens });
    if let Some(temperature) = request.temperature {
        generation_config["temperature"] = json!(temperature);
    }
    if let Some(thinking_config) = thinking_config(request, spec) {
        generation_config["thinkingConfig"] = thinking_config;
    }
    let mut body = json!({
        "contents": contents,
        "generationConfig": generation_config,
    });
    if !system.is_empty() {
        body["systemInstruction"] = json!({ "parts": [{ "text": system.join("\n\n") }] });
    }
    if !request.tools.is_empty() {
        body["tools"] = json!([{
            "functionDeclarations": request.tools.iter().map(tool_json).collect::<Vec<_>>()
        }]);
    }
    Ok(body)
}

/// The model turn's parts as Gemini returned them, from the provider state.
///
/// Gemini attaches thought signatures to parts and wants every part back in
/// place: signatures on function calls are validated, parts with a signature
/// must not be merged with others.
/// <https://aistudio.google.com/docs/thought-signatures?generate-content=true>
///
/// Text parts come from the state; function calls come from the message, in
/// the recorded positions and with the recorded signatures. `None` when the
/// message no longer matches the state.
fn replayed_parts(message: &Message) -> Option<Vec<Value>> {
    let recorded = provider_state::for_api(message, STATE_API)?.get("parts")?.as_array()?;
    let mut calls = message.tool_calls.iter();
    let mut text = String::new();
    let mut parts = Vec::with_capacity(recorded.len());
    let mut consistent = true;
    for part in recorded {
        if let Some(call) = part.get("functionCall") {
            match calls.next() {
                Some(actual)
                    if call.get("name").and_then(Value::as_str) == Some(actual.name.as_str()) =>
                {
                    let mut replayed = json!({
                        "functionCall": {
                            "id": actual.id,
                            "name": actual.name,
                            "args": actual.arguments,
                        }
                    });
                    if let Some(signature) = part.get("thoughtSignature") {
                        replayed["thoughtSignature"] = signature.clone();
                    }
                    parts.push(replayed);
                }
                _ => consistent = false,
            }
        } else if let Some(part_text) = part.get("text").and_then(Value::as_str) {
            if part.get("thought").and_then(Value::as_bool) != Some(true) {
                text.push_str(part_text);
            }
            parts.push(part.clone());
        } else {
            consistent = false;
        }
    }
    if !consistent || calls.next().is_some() || text != message.text() {
        tracing::debug!(
            message = %message.id,
            "model message no longer matches its recorded parts; \
             sending it without their thought signatures"
        );
        return None;
    }
    Some(parts)
}

fn message_json(
    message: &Message,
    thought_signatures: &BTreeMap<String, String>,
    signatures_required: bool,
) -> Result<Value, ProviderError> {
    match message.role {
        Role::System => Err(ProviderError::new(
            ProviderErrorKind::InvalidRequest,
            "system messages must be handled separately",
        )),
        Role::User => Ok(json!({
            "role": "user",
            "parts": message.content.iter().map(content_json).collect::<Vec<_>>(),
        })),
        Role::Assistant => {
            if let Some(parts) = replayed_parts(message) {
                return Ok(json!({ "role": "model", "parts": parts }));
            }
            let mut parts = Vec::new();
            let text = message.text();
            if !text.is_empty() {
                let mut part = json!({ "text": text });
                if let Some(signature) =
                    message.metadata.pointer("/gemini/thought_signature").and_then(Value::as_str)
                {
                    part["thoughtSignature"] = json!(signature);
                }
                parts.push(part);
            }
            parts.extend(message.tool_calls.iter().map(|call| {
                let mut part = json!({
                    "functionCall": {
                        "id": call.id,
                        "name": call.name,
                        "args": call.arguments,
                    }
                });
                let signature = message
                    .metadata
                    .pointer("/gemini/thought_signatures")
                    .and_then(Value::as_object)
                    .and_then(|signatures| signatures.get(&call.id.0))
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                    .or_else(|| thought_signatures.get(&call.id.0).cloned());
                if let Some(signature) = signature {
                    part["thoughtSignature"] = json!(signature);
                }
                part
            }));
            // A turn that did not come from this API has no signature to
            // return. Mark its first function call so the request is not
            // rejected for the missing one.
            if signatures_required
                && let Some(first_call) =
                    parts.iter_mut().find(|part| part.get("functionCall").is_some())
                && first_call.get("thoughtSignature").is_none()
            {
                first_call["thoughtSignature"] = json!(SKIP_SIGNATURE_VALIDATION);
            }
            Ok(json!({ "role": "model", "parts": parts }))
        }
        Role::Tool => Ok(json!({
            "role": "user",
            "parts": [function_response_json(message, false)?],
        })),
    }
}

/// The `functionResponse` part for one tool message.
///
/// Images go in the response's nested `parts` as `inlineData`, which Gemini
/// 3 and later accept for PNG, JPEG and WebP. Where the model or the format
/// does not allow that, the image is left out and the response says so,
/// because a failed request would lose the whole tool result.
/// <https://aistudio.google.com/docs/function-calling?generate-content=true#multimodal>
fn function_response_json(message: &Message, multimodal: bool) -> Result<Value, ProviderError> {
    let call_id = message.tool_call_id.as_ref().ok_or_else(|| {
        ProviderError::new(ProviderErrorKind::InvalidRequest, "tool message has no tool_call_id")
    })?;
    let name = message.name.as_deref().filter(|name| !name.is_empty()).ok_or_else(|| {
        ProviderError::new(ProviderErrorKind::InvalidRequest, "tool message has no name")
    })?;
    let mut images = Vec::new();
    let mut omitted = 0_usize;
    for part in &message.content {
        if let ContentPart::Image { media_type, data } = part {
            let media_type = image::media_type(media_type, data);
            if multimodal && image::GEMINI_FUNCTION_RESPONSE_TYPES.contains(&media_type.as_str()) {
                images.push(json!({ "inlineData": { "mimeType": media_type, "data": data } }));
            } else {
                omitted += 1;
            }
        }
    }
    let mut response = json!({ "result": message.text() });
    if omitted > 0 {
        tracing::warn!(
            tool = name,
            omitted,
            "model does not accept these images in a function response; they were left out"
        );
        response["omitted_images"] =
            json!(format!("{omitted} image(s) from this tool could not be passed to the model"));
    }
    let mut function_response = json!({ "id": call_id, "name": name, "response": response });
    if !images.is_empty() {
        function_response["parts"] = Value::Array(images);
    }
    Ok(json!({ "functionResponse": function_response }))
}

fn content_json(part: &ContentPart) -> Value {
    match part {
        ContentPart::Text { text } => json!({ "text": text }),
        // <https://aistudio.google.com/docs/image-understanding?generate-content=true>
        ContentPart::Image { media_type, data } => json!({
            "inlineData": { "mimeType": image::media_type(media_type, data), "data": data }
        }),
    }
}

fn tool_json(tool: &ToolSpec) -> Value {
    json!({
        "name": tool.name,
        "description": tool.description,
        "parameters": tool.input_schema,
    })
}

/// The parts of a streamed model turn, kept for the provider state.
#[derive(Default)]
struct RecordedParts {
    parts: Vec<Value>,
    has_signature: bool,
}

impl RecordedParts {
    fn push(&mut self, part: &Value) {
        let signature = part
            .get("thoughtSignature")
            .and_then(Value::as_str)
            .filter(|signature| !signature.is_empty());
        self.has_signature |= signature.is_some();
        if let Some(call) = part.get("functionCall") {
            let id = call.get("id").and_then(Value::as_str);
            let name = call.get("name").and_then(Value::as_str).filter(|name| !name.is_empty());
            // A fragment that continues an earlier call adds no position of
            // its own. The rule mirrors `PendingFunctionCall::push_or_merge`:
            // a known id continues that call, and a fragment without an id
            // continues the newest call if that call has an id or the
            // fragment names no function.
            let recorded_id = |recorded: &Value| {
                recorded.pointer("/functionCall/id").and_then(Value::as_str).map(str::to_owned)
            };
            let is_call = |recorded: &&mut Value| recorded.get("functionCall").is_some();
            let continued = match id {
                Some(id) => self
                    .parts
                    .iter_mut()
                    .filter(is_call)
                    .find(|recorded| recorded_id(recorded).as_deref() == Some(id)),
                None => self
                    .parts
                    .iter_mut()
                    .rev()
                    .find(is_call)
                    .filter(|newest| recorded_id(newest).is_some() || name.is_none()),
            };
            match continued {
                Some(recorded) => {
                    if let Some(signature) = signature {
                        recorded["thoughtSignature"] = json!(signature);
                    }
                    if recorded["functionCall"].get("name").is_none()
                        && let Some(name) = name
                    {
                        recorded["functionCall"]["name"] = json!(name);
                    }
                }
                None => {
                    let mut recorded = json!({ "functionCall": {} });
                    if let Some(id) = id {
                        recorded["functionCall"]["id"] = json!(id);
                    }
                    if let Some(name) = name {
                        recorded["functionCall"]["name"] = json!(name);
                    }
                    if let Some(signature) = signature {
                        recorded["thoughtSignature"] = json!(signature);
                    }
                    self.parts.push(recorded);
                }
            }
        } else if let Some(text) = part.get("text").and_then(Value::as_str) {
            let thought = part.get("thought").and_then(Value::as_bool).unwrap_or(false);
            // Streaming splits one text into many parts. Joining them is
            // allowed only where neither side carries a signature.
            if signature.is_none()
                && let Some(last) = self.parts.last_mut()
                && last.get("thoughtSignature").is_none()
                && last.get("thought").and_then(Value::as_bool).unwrap_or(false) == thought
                && let Some(Value::String(last_text)) = last.get_mut("text")
            {
                last_text.push_str(text);
                return;
            }
            if text.is_empty() && signature.is_none() {
                return;
            }
            let mut recorded = json!({ "text": text });
            if thought {
                recorded["thought"] = json!(true);
            }
            if let Some(signature) = signature {
                recorded["thoughtSignature"] = json!(signature);
            }
            self.parts.push(recorded);
        }
    }

    /// The provider state, when a signature makes the parts worth keeping.
    fn into_state(self, model: &str) -> Option<Value> {
        self.has_signature
            .then(|| provider_state::wrap(STATE_API, json!({"model": model, "parts": self.parts})))
    }
}

fn gemini_stream(
    response: reqwest::Response,
    cancellation: CancellationToken,
    thought_signatures: ThoughtSignatures,
    capture: Option<(ProviderStateSink, String)>,
) -> impl futures::Stream<Item = Result<StreamEvent, ProviderError>> + Send {
    async_stream::stream! {
        let mut recorded = RecordedParts::default();
        let mut events = response.bytes_stream().eventsource();
        let mut pending = Vec::<PendingFunctionCall>::new();
        let mut deferred_thought_signature = None;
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
            if let Some(value) = value.get("usageMetadata").filter(|value| !value.is_null()) {
                usage = Some(parse_usage(value));
            }
            let Some(candidate) = value
                .get("candidates")
                .and_then(Value::as_array)
                .and_then(|candidates| candidates.first())
            else {
                continue;
            };
            if let Some(parts) = candidate.pointer("/content/parts").and_then(Value::as_array) {
                for part in parts {
                    recorded.push(part);
                    if let Some(text) = part.get("text").and_then(Value::as_str)
                        && !text.is_empty() {
                            if part.get("thought").and_then(Value::as_bool).unwrap_or(false) {
                                yield Ok(StreamEvent::ReasoningDelta(text.to_owned()));
                            } else {
                                yield Ok(StreamEvent::TextDelta(text.to_owned()));
                            }
                        }
                    let signature = part
                        .get("thoughtSignature")
                        .and_then(Value::as_str)
                        .filter(|signature| !signature.is_empty());
                    if let Some(call) = part.get("functionCall") {
                        PendingFunctionCall::push_or_merge(&mut pending, call, signature);
                    } else if let Some(signature) = signature {
                        deferred_thought_signature = Some(signature.to_owned());
                    }
                }
            }
            if let Some(reason) = candidate.get("finishReason").and_then(Value::as_str) {
                if reason == "MALFORMED_FUNCTION_CALL" {
                    yield Err(ProviderError::new(
                        ProviderErrorKind::Protocol,
                        "Gemini returned MALFORMED_FUNCTION_CALL",
                    ));
                    return;
                }
                finish_reason = Some(reason.to_owned());
            }
        }
        if let Some(signature) = deferred_thought_signature
            && pending.iter().all(|call| call.thought_signature.is_none())
                && let Some(call) = pending.first_mut() {
                    call.thought_signature = Some(signature);
                }
        let has_tool_calls = !pending.is_empty();
        for call in pending {
            match call.finish() {
                Ok((call, signature)) => {
                    if let Some(signature) = signature {
                        let mut signatures = thought_signatures
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner);
                        if signatures.len() >= MAX_RETAINED_THOUGHT_SIGNATURES
                            && let Some(key) = signatures.keys().next().cloned() {
                                signatures.remove(&key);
                            }
                        signatures.insert(call.id.0.clone(), signature);
                    }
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
        if let Some((sink, model)) = capture
            && let Some(state) = recorded.into_state(&model)
        {
            sink.set(state);
        }
        yield Ok(StreamEvent::Done(map_finish_reason(
            finish_reason.as_deref(),
            has_tool_calls,
        )));
    }
}

struct PendingFunctionCall {
    id: Option<String>,
    name: String,
    arguments: Value,
    thought_signature: Option<String>,
}

impl PendingFunctionCall {
    fn new(call: &Value, thought_signature: Option<&str>) -> Self {
        Self {
            id: call.get("id").and_then(Value::as_str).map(str::to_owned),
            name: call.get("name").and_then(Value::as_str).unwrap_or_default().to_owned(),
            arguments: call.get("args").cloned().unwrap_or_else(|| json!({})),
            thought_signature: thought_signature.map(str::to_owned),
        }
    }

    fn push_or_merge(pending: &mut Vec<Self>, call: &Value, signature: Option<&str>) {
        let id = call.get("id").and_then(Value::as_str);
        if let Some(id) = id {
            if let Some(existing) =
                pending.iter_mut().find(|existing| existing.id.as_deref() == Some(id))
            {
                existing.merge(call, signature);
                return;
            }
        } else if let Some(existing) = pending.last_mut() {
            let is_continuation =
                existing.id.is_some() || call.get("name").and_then(Value::as_str).is_none();
            if is_continuation {
                existing.merge(call, signature);
                return;
            }
        }
        pending.push(Self::new(call, signature));
    }

    fn merge(&mut self, call: &Value, signature: Option<&str>) {
        if self.id.is_none() {
            self.id = call.get("id").and_then(Value::as_str).map(str::to_owned);
        }
        if self.name.is_empty() {
            self.name = call.get("name").and_then(Value::as_str).unwrap_or_default().to_owned();
        }
        if let Some(arguments) = call.get("args") {
            match (&mut self.arguments, arguments) {
                (Value::String(current), Value::String(fragment)) => current.push_str(fragment),
                (Value::Object(current), Value::Object(fragment)) => {
                    current.extend(fragment.clone());
                }
                (current @ Value::Object(_), arguments)
                    if current.as_object().is_some_and(|object| object.is_empty()) =>
                {
                    *current = arguments.clone();
                }
                (current, arguments) => *current = arguments.clone(),
            }
        }
        if let Some(signature) = signature {
            self.thought_signature = Some(signature.to_owned());
        }
    }

    fn finish(self) -> Result<(ToolCall, Option<String>), ProviderError> {
        if self.name.is_empty() {
            return Err(ProviderError::new(
                ProviderErrorKind::Protocol,
                "function call has no name",
            ));
        }
        let arguments = match self.arguments {
            Value::Null => json!({}),
            Value::Object(_) => self.arguments,
            Value::String(arguments) if arguments.trim().is_empty() => json!({}),
            Value::String(arguments) => serde_json::from_str(&arguments).map_err(|error| {
                ProviderError::new(
                    ProviderErrorKind::Protocol,
                    format!("malformed function-call arguments: {error}"),
                )
            })?,
            _ => {
                return Err(ProviderError::new(
                    ProviderErrorKind::Protocol,
                    "function-call arguments are not a JSON object",
                ));
            }
        };
        if !arguments.is_object() {
            return Err(ProviderError::new(
                ProviderErrorKind::Protocol,
                "function-call arguments are not a JSON object",
            ));
        }
        let id = self.id.map_or_else(ToolCallId::new, ToolCallId::from);
        Ok((ToolCall { id, name: self.name, arguments }, self.thought_signature))
    }
}

/// Converts provider usage into Harness usage, whose categories are disjoint:
/// `input_tokens` excludes the tokens also counted as cache reads.
fn parse_usage(value: &Value) -> Usage {
    let output_tokens = value.get("candidatesTokenCount").and_then(Value::as_u64).unwrap_or(0);
    let thought_tokens = value.get("thoughtsTokenCount").and_then(Value::as_u64).unwrap_or(0);
    let prompt_tokens = value.get("promptTokenCount").and_then(Value::as_u64).unwrap_or(0);
    let cache_read_tokens = value
        .get("cachedContentTokenCount")
        .and_then(Value::as_u64)
        .unwrap_or(0)
        .min(prompt_tokens);
    Usage {
        input_tokens: prompt_tokens - cache_read_tokens,
        output_tokens: output_tokens.saturating_add(thought_tokens),
        cache_read_tokens,
        cache_write_tokens: 0,
    }
}

fn map_finish_reason(reason: Option<&str>, has_tool_calls: bool) -> StopReason {
    match reason {
        Some("MAX_TOKENS") => StopReason::MaxTokens,
        Some("STOP_SEQUENCE") => StopReason::StopSequence,
        _ if has_tool_calls => StopReason::ToolUse,
        _ => StopReason::EndTurn,
    }
}

fn api_error(status: StatusCode, body: &str, retry_after: Option<Duration>) -> ProviderError {
    let mut error = ProviderError::new(
        http::kind_for_status(status),
        format!("Gemini HTTP {}: {}", status.as_u16(), http::excerpt(body.trim())),
    );
    error.retry_after = retry_after;
    error
}

#[cfg(test)]
mod image_tests {
    use super::*;
    use crate::image::test_images::{GIF, PNG};

    fn image(media_type: &str, data: &str) -> ContentPart {
        ContentPart::Image { media_type: media_type.into(), data: data.into() }
    }

    fn body(model: &str, messages: Vec<Message>) -> Result<Value, ProviderError> {
        request_body(
            &CompletionRequest::new(model, messages),
            &BTreeMap::new(),
            &ModelCatalog::built_in(),
        )
    }

    fn calls() -> Message {
        Message::assistant("").with_tool_calls(vec![
            ToolCall { id: "c1".into(), name: "screenshot".into(), arguments: json!({}) },
            ToolCall { id: "c2".into(), name: "read_file".into(), arguments: json!({}) },
        ])
    }

    #[test]
    fn images_are_inline_data_and_parallel_results_share_one_content() {
        let mut user = Message::user("Describe");
        user.content.push(image("image/png", PNG));
        let mut shot = Message::tool("c1".into(), "screenshot", "captured");
        shot.content.push(image("image/png", PNG));
        let body = body(
            "gemini-4-neon",
            vec![
                user,
                calls(),
                shot,
                Message::tool("c2".into(), "read_file", "text"),
                Message::user("next"),
            ],
        )
        .unwrap();
        assert_eq!(
            body["contents"][0],
            json!({"role": "user", "parts": [
                {"text": "Describe"},
                {"inlineData": {"mimeType": "image/png", "data": PNG}},
            ]})
        );
        // Both results of the turn travel together, after both calls.
        assert_eq!(
            body["contents"][2],
            json!({"role": "user", "parts": [
                {"functionResponse": {
                    "id": "c1",
                    "name": "screenshot",
                    "response": {"result": "captured"},
                    "parts": [{"inlineData": {"mimeType": "image/png", "data": PNG}}],
                }},
                {"functionResponse": {"id": "c2", "name": "read_file", "response": {"result": "text"}}},
            ]})
        );
        assert_eq!(body["contents"][3], json!({"role": "user", "parts": [{"text": "next"}]}));
        assert_eq!(body["contents"].as_array().unwrap().len(), 4);
    }

    #[test]
    fn images_a_function_response_cannot_carry_are_left_out_with_a_note() {
        let mut shot = Message::tool("c1".into(), "screenshot", "captured");
        shot.content.push(image("image/png", PNG));
        // Gemini 2.5 takes no images in function responses.
        let old =
            body("gemini-2.5-flash", vec![Message::user("go"), calls(), shot.clone()]).unwrap();
        assert_eq!(
            old["contents"][2]["parts"][0]["functionResponse"],
            json!({
                "id": "c1",
                "name": "screenshot",
                "response": {
                    "result": "captured",
                    "omitted_images": "1 image(s) from this tool could not be passed to the model",
                },
            })
        );
        // Gemini 3 and later take PNG, JPEG and WebP there, not GIF... which
        // Gemini does not accept as image input at all.
        let mut gif = Message::tool("c1".into(), "screenshot", "captured");
        gif.content.push(image("image/gif", GIF));
        let error = body("gemini-4-neon", vec![Message::user("go"), calls(), gif]).unwrap_err();
        assert!(error.message.contains("Gemini does not accept `image/gif`"), "{error}");
        // HEIC is valid input but not valid inside a function response.
        let mut heic = Message::tool("c1".into(), "screenshot", "captured");
        heic.content.push(image("image/heic", "AAAA"));
        let new = body("gemini-4-neon", vec![Message::user("go"), calls(), heic]).unwrap();
        let response = &new["contents"][2]["parts"][0]["functionResponse"];
        assert!(response.get("parts").is_none());
        assert!(response["response"]["omitted_images"].is_string());
    }

    #[test]
    fn tool_messages_still_need_an_id_and_a_name() {
        let mut unnamed = Message::tool("c1".into(), "screenshot", "x");
        unnamed.name = None;
        assert_eq!(
            body("gemini-4-neon", vec![unnamed]).unwrap_err().kind,
            ProviderErrorKind::InvalidRequest
        );
        let mut no_id = Message::tool("c1".into(), "screenshot", "x");
        no_id.tool_call_id = None;
        assert_eq!(
            body("gemini-4-neon", vec![no_id]).unwrap_err().kind,
            ProviderErrorKind::InvalidRequest
        );
    }
}

#[cfg(test)]
mod state_tests {
    use super::*;

    fn record(parts: &[Value]) -> Option<Value> {
        let mut recorded = RecordedParts::default();
        for part in parts {
            recorded.push(part);
        }
        recorded.into_state("gemini-4-neon")
    }

    fn call(id: &str, name: &str) -> ToolCall {
        ToolCall { id: id.into(), name: name.into(), arguments: json!({"path": "a.rs"}) }
    }

    fn model_parts(message: &Message, signatures_required: bool) -> Value {
        message_json(message, &BTreeMap::new(), signatures_required).unwrap()["parts"].clone()
    }

    #[test]
    fn streamed_parts_are_recorded_with_signatures_in_place() {
        let state = record(&[
            json!({"text": "Considering", "thought": true}),
            json!({"text": " the files.", "thought": true}),
            json!({"text": "I'll "}),
            json!({"text": "look."}),
            json!({"functionCall": {"id": "c1", "name": "read_file", "args": {"path": "a.rs"}}, "thoughtSignature": "sig-a"}),
            json!({"functionCall": {"id": "c2", "name": "list", "args": {}}}),
            // An empty text part may carry the turn's signature.
            json!({"text": "", "thoughtSignature": "sig-end"}),
            json!({"text": ""}),
        ])
        .unwrap();
        assert_eq!(
            state,
            json!({"gemini": {"model": "gemini-4-neon", "parts": [
                {"text": "Considering the files.", "thought": true},
                {"text": "I'll look."},
                {"functionCall": {"id": "c1", "name": "read_file"}, "thoughtSignature": "sig-a"},
                {"functionCall": {"id": "c2", "name": "list"}},
                {"text": "", "thoughtSignature": "sig-end"},
            ]}})
        );
    }

    #[test]
    fn signed_text_is_never_joined_with_its_neighbours() {
        let state = record(&[
            json!({"text": "a"}),
            json!({"text": "b", "thoughtSignature": "sig"}),
            json!({"text": "c"}),
        ])
        .unwrap();
        assert_eq!(
            state["gemini"]["parts"],
            json!([{"text": "a"}, {"text": "b", "thoughtSignature": "sig"}, {"text": "c"}])
        );
    }

    #[test]
    fn call_fragments_share_one_position() {
        // Same rule as the stream's own call assembly: a known id continues
        // that call, and a fragment without an id continues the newest call
        // when that call has an id or the fragment names no function.
        let state = record(&[
            json!({"functionCall": {"id": "c1", "name": "read_file"}}),
            json!({"functionCall": {"id": "c1", "args": {"path": "a.rs"}}, "thoughtSignature": "sig"}),
            json!({"functionCall": {"args": {"more": 1}}}),
        ])
        .unwrap();
        assert_eq!(
            state["gemini"]["parts"],
            json!([{"functionCall": {"id": "c1", "name": "read_file"}, "thoughtSignature": "sig"}])
        );

        let state = record(&[
            json!({"functionCall": {"name": "first"}, "thoughtSignature": "sig"}),
            json!({"functionCall": {"args": {"path": "a.rs"}}}),
            // The newest call has no id and this fragment has a name: a new call.
            json!({"functionCall": {"name": "second"}}),
        ])
        .unwrap();
        assert_eq!(
            state["gemini"]["parts"],
            json!([
                {"functionCall": {"name": "first"}, "thoughtSignature": "sig"},
                {"functionCall": {"name": "second"}},
            ])
        );
    }

    #[test]
    fn turns_without_a_signature_have_no_state() {
        assert_eq!(record(&[json!({"text": "hello"})]), None);
        assert_eq!(record(&[json!({"functionCall": {"name": "list"}})]), None);
        assert_eq!(record(&[json!({"text": "x", "thoughtSignature": ""})]), None);
    }

    #[test]
    fn recorded_parts_are_replayed_with_calls_from_the_message() {
        let message = Message::assistant("I'll look.")
            .with_tool_calls(vec![call("c1", "read_file"), call("c2", "list")])
            .with_provider_state(json!({"gemini": {"parts": [
                {"text": "Considering.", "thought": true},
                {"text": "I'll look."},
                {"functionCall": {"id": "c1", "name": "read_file"}, "thoughtSignature": "sig-a"},
                {"functionCall": {"id": "c2", "name": "list"}},
                {"text": "", "thoughtSignature": "sig-end"},
            ]}}));
        assert_eq!(
            model_parts(&message, true),
            json!([
                {"text": "Considering.", "thought": true},
                {"text": "I'll look."},
                {"functionCall": {"id": "c1", "name": "read_file", "args": {"path": "a.rs"}}, "thoughtSignature": "sig-a"},
                {"functionCall": {"id": "c2", "name": "list", "args": {"path": "a.rs"}}},
                {"text": "", "thoughtSignature": "sig-end"},
            ])
        );
    }

    #[test]
    fn a_mismatched_message_falls_back_and_marks_its_first_call() {
        let state = json!({"gemini": {"parts": [
            {"text": "I'll look."},
            {"functionCall": {"name": "read_file"}, "thoughtSignature": "sig-a"},
        ]}});
        let mut edited = Message::assistant("I'll look. [pruned]")
            .with_tool_calls(vec![call("c1", "read_file"), call("c2", "list")])
            .with_provider_state(state.clone());
        // Gemini 3 and 4: the first call gets the documented stand-in.
        assert_eq!(
            model_parts(&edited, true),
            json!([
                {"text": "I'll look. [pruned]"},
                {"functionCall": {"id": "c1", "name": "read_file", "args": {"path": "a.rs"}},
                 "thoughtSignature": SKIP_SIGNATURE_VALIDATION},
                {"functionCall": {"id": "c2", "name": "list", "args": {"path": "a.rs"}}},
            ])
        );
        // Models that do not validate signatures get none invented.
        let parts = model_parts(&edited, false);
        assert!(parts[1].get("thoughtSignature").is_none());

        // Renamed call, missing call, unknown part type: all fall back.
        edited.content = vec![ContentPart::text("I'll look.")];
        edited.tool_calls[0].name = "other".into();
        assert_eq!(model_parts(&edited, false)[1]["functionCall"]["name"], "other");
        let mut fewer = Message::assistant("I'll look.").with_provider_state(state);
        assert_eq!(model_parts(&fewer, false), json!([{"text": "I'll look."}]));
        fewer.set_provider_state(json!({"gemini": {"parts": [{"inlineData": {}}]}}));
        assert_eq!(model_parts(&fewer, false), json!([{"text": "I'll look."}]));
    }

    #[test]
    fn a_turn_from_another_provider_is_marked_only_for_validating_models() {
        let foreign = Message::assistant("")
            .with_tool_calls(vec![call("toolu_1", "read_file")])
            .with_provider_state(json!({"anthropic": {"content": []}}));
        let request = |model: &str| {
            let request = CompletionRequest::new(
                model,
                vec![
                    Message::user("go"),
                    foreign.clone(),
                    Message::tool("toolu_1".into(), "read_file", "x"),
                ],
            );
            request_body(&request, &BTreeMap::new(), &ModelCatalog::built_in()).unwrap()
        };
        assert_eq!(
            request("gemini-4-neon")["contents"][1]["parts"][0]["thoughtSignature"],
            SKIP_SIGNATURE_VALIDATION
        );
        assert!(
            request("gemini-2.5-flash")["contents"][1]["parts"][0]
                .get("thoughtSignature")
                .is_none()
        );
        assert!(
            request("gemini-unknown")["contents"][1]["parts"][0].get("thoughtSignature").is_none()
        );
    }
}

#[cfg(test)]
mod reasoning_tests {
    use super::*;
    use crate::{ReasoningConfig, ReasoningEffort};

    fn body(model: &str, reasoning: Option<ReasoningConfig>) -> Value {
        let mut request = CompletionRequest::new(model, vec![Message::user("hi")]);
        request.reasoning = reasoning;
        request.max_output_tokens = 512;
        request_body(&request, &BTreeMap::new(), &ModelCatalog::built_in()).unwrap()
    }

    #[test]
    fn level_models_get_a_thinking_level_and_thought_summaries() {
        assert_eq!(
            body("gemini-4-carbon", Some(ReasoningEffort::Low.into())),
            json!({
                "contents": [{"role": "user", "parts": [{"text": "hi"}]}],
                "generationConfig": {
                    "maxOutputTokens": 512,
                    "thinkingConfig": {"thinkingLevel": "low", "includeThoughts": true},
                },
            })
        );
    }

    #[test]
    fn max_effort_is_clamped_to_each_models_scale() {
        let max = Some(ReasoningConfig::new(ReasoningEffort::Max).with_budget_tokens(9_000));
        for (model, level) in [
            ("gemini-4-neon", "xhigh"),
            ("models/gemini-4-hydrogen", "xhigh"),
            ("gemini-4-carbon", "high"),
            ("gemini-3.8-flash", "high"),
            ("gemini-5-new", "high"),
        ] {
            let config = &body(model, max)["generationConfig"]["thinkingConfig"];
            assert_eq!(
                config,
                &json!({"thinkingLevel": level, "includeThoughts": true}),
                "{model}"
            );
        }
    }

    #[test]
    fn budget_models_get_a_thinking_budget_and_never_a_level() {
        let default = body("gemini-2.5-flash", Some(ReasoningEffort::Medium.into()));
        assert_eq!(
            default["generationConfig"]["thinkingConfig"],
            json!({"thinkingBudget": 8_192, "includeThoughts": true})
        );
        let explicit = body(
            "models/gemini-2.5-pro",
            Some(ReasoningConfig::new(ReasoningEffort::High).with_budget_tokens(2_000)),
        );
        assert_eq!(
            explicit["generationConfig"]["thinkingConfig"],
            json!({"thinkingBudget": 2_000, "includeThoughts": true})
        );
    }

    #[test]
    fn no_option_and_models_without_thinking_send_no_thinking_config() {
        assert!(body("gemini-4-neon", None)["generationConfig"].get("thinkingConfig").is_none());

        use crate::{ModelCapabilities, ModelLimits};
        let plain = ModelSpec::new(
            "gemini-plain",
            ProviderId::Gemini,
            "gemini-plain",
            ModelCapabilities {
                tools: true,
                vision: true,
                reasoning: false,
                streaming_usage: true,
            },
            ModelLimits { context_tokens: 32_000, max_output_tokens: 8_192 },
        );
        let mut request = CompletionRequest::new("gemini-plain", vec![Message::user("hi")]);
        request.reasoning = Some(ReasoningEffort::High.into());
        let catalog = ModelCatalog::built_in().with_models([plain]);
        let body = request_body(&request, &BTreeMap::new(), &catalog).unwrap();
        assert!(body["generationConfig"].get("thinkingConfig").is_none());
    }
}

#[cfg(test)]
mod tests {
    use harness_core::{Message, ToolCall};
    use secrecy::SecretString;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::{TcpListener, TcpStream},
    };

    use super::*;

    async fn read_request(socket: &mut TcpStream) -> String {
        let mut request = Vec::new();
        let mut buffer = [0_u8; 4096];
        let (headers_end, content_length) = loop {
            let read = socket.read(&mut buffer).await.unwrap();
            assert_ne!(read, 0, "connection ended before request headers");
            request.extend_from_slice(&buffer[..read]);
            if let Some(end) = request.windows(4).position(|bytes| bytes == b"\r\n\r\n") {
                let headers_end = end + 4;
                let headers = String::from_utf8_lossy(&request[..headers_end]);
                let content_length = headers
                    .lines()
                    .find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        name.eq_ignore_ascii_case("content-length")
                            .then(|| value.trim().parse::<usize>().unwrap())
                    })
                    .unwrap_or(0);
                break (headers_end, content_length);
            }
        };
        while request.len() < headers_end + content_length {
            let read = socket.read(&mut buffer).await.unwrap();
            assert_ne!(read, 0, "connection ended before request body");
            request.extend_from_slice(&buffer[..read]);
        }
        String::from_utf8(request).unwrap()
    }

    fn sse_response(events: &[&str]) -> String {
        let mut response = String::from(
            "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n",
        );
        for event in events {
            response.push_str("data: ");
            response.push_str(event);
            response.push_str("\n\n");
        }
        response
    }

    #[test]
    fn serializes_native_contents_tools_and_thought_signatures() {
        let call = ToolCall {
            id: "call-1".into(),
            name: "read_file".into(),
            arguments: json!({ "path": "a.rs" }),
        };
        let mut assistant = Message::assistant("checking").with_tool_calls(vec![call]);
        assistant.metadata = json!({
            "gemini": {
                "thought_signature": "text-signature",
                "thought_signatures": { "call-1": "call-signature" }
            }
        });
        let request = CompletionRequest {
            model: "gemini-test".into(),
            messages: vec![
                Message::system("be precise"),
                Message::user("inspect"),
                assistant,
                Message::tool("call-1".into(), "read_file", "contents"),
            ],
            tools: vec![ToolSpec {
                name: "read_file".into(),
                description: "Read a file".into(),
                input_schema: json!({ "type": "object" }),
            }],
            max_output_tokens: 128,
            temperature: Some(0.2),
            metadata: Value::Null,
            ..CompletionRequest::default()
        };
        let body = request_body(&request, &BTreeMap::new(), &ModelCatalog::built_in()).unwrap();
        assert_eq!(body["systemInstruction"]["parts"][0]["text"], "be precise");
        assert_eq!(body["generationConfig"]["maxOutputTokens"], 128);
        assert_eq!(body["tools"][0]["functionDeclarations"][0]["name"], "read_file");
        assert_eq!(body["contents"][1]["role"], "model");
        assert_eq!(body["contents"][1]["parts"][0]["thoughtSignature"], "text-signature");
        assert_eq!(
            body["contents"][1]["parts"][1]["functionCall"]["args"],
            json!({ "path": "a.rs" })
        );
        assert_eq!(body["contents"][1]["parts"][1]["thoughtSignature"], "call-signature");
        assert_eq!(
            body["contents"][2]["parts"][0]["functionResponse"]["response"],
            json!({ "result": "contents" })
        );
    }

    #[test]
    fn validates_function_call_arguments() {
        let valid = PendingFunctionCall::new(
            &json!({ "id": "call-1", "name": "read_file", "args": "{\"path\":\"a.rs\"}" }),
            None,
        )
        .finish()
        .unwrap();
        assert_eq!(valid.0.arguments, json!({ "path": "a.rs" }));

        let malformed =
            PendingFunctionCall::new(&json!({ "name": "read_file", "args": "{not-json" }), None)
                .finish()
                .unwrap_err();
        assert_eq!(malformed.kind, ProviderErrorKind::Protocol);
        assert!(malformed.message.contains("malformed function-call arguments"));

        let missing_name =
            PendingFunctionCall::new(&json!({ "args": {} }), None).finish().unwrap_err();
        assert_eq!(missing_name.kind, ProviderErrorKind::Protocol);
    }

    #[test]
    fn assembles_fragmented_function_calls_once() {
        let mut pending = Vec::new();
        PendingFunctionCall::push_or_merge(
            &mut pending,
            &json!({
                "id": "call-1",
                "name": "read_file",
                "args": "{\"path\":"
            }),
            None,
        );
        PendingFunctionCall::push_or_merge(
            &mut pending,
            &json!({ "args": "\"a.rs\"}" }),
            Some("signed-thought"),
        );
        assert_eq!(pending.len(), 1);
        let (call, signature) = pending.pop().unwrap().finish().unwrap();
        assert_eq!(call.id.0, "call-1");
        assert_eq!(call.arguments, json!({ "path": "a.rs" }));
        assert_eq!(signature.as_deref(), Some("signed-thought"));
    }

    #[tokio::test]
    async fn parses_live_sse_and_retains_thought_signature_for_replay() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let request = read_request(&mut socket).await;
            assert!(request.starts_with(
                "POST /models/gemini-test:streamGenerateContent?alt=sse HTTP/1.1\r\n"
            ));
            assert!(request.to_ascii_lowercase().contains("x-goog-api-key: secret\r\n"));
            assert!(request.contains("\"maxOutputTokens\":16384"));
            let response = sse_response(&[
                r#"{"candidates":[{"content":{"parts":[{"text":"Hello"}],"role":"model"}}]}"#,
                r#"{"candidates":[{"content":{"parts":[{"text":"Thinking","thought":true}],"role":"model"}}]}"#,
                r#"{"candidates":[{"content":{"parts":[{"functionCall":{"id":"call-1","name":"read_file","args":{"path":"a.rs"}},"thoughtSignature":"signed-thought"}],"role":"model"},"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":11,"candidatesTokenCount":4,"thoughtsTokenCount":3,"cachedContentTokenCount":2}}"#,
            ]);
            socket.write_all(response.as_bytes()).await.unwrap();
        });

        let provider =
            GeminiProvider::new(SecretString::from("secret"), format!("http://{address}")).unwrap();
        let stream = provider
            .complete(CompletionRequest::new("gemini-test", vec![]), CancellationToken::new())
            .await
            .unwrap();
        let events =
            stream.collect::<Vec<_>>().await.into_iter().collect::<Result<Vec<_>, _>>().unwrap();
        server.await.unwrap();
        assert_eq!(events[0], StreamEvent::TextDelta("Hello".into()));
        assert_eq!(events[1], StreamEvent::ReasoningDelta("Thinking".into()));
        let call = match &events[2] {
            StreamEvent::ToolCall(call) => call,
            event => panic!("expected tool call, got {event:?}"),
        };
        assert_eq!(call.id.0, "call-1");
        assert_eq!(call.arguments, json!({ "path": "a.rs" }));
        assert_eq!(
            events[3],
            StreamEvent::Usage(Usage {
                input_tokens: 9,
                output_tokens: 7,
                cache_read_tokens: 2,
                cache_write_tokens: 0,
            })
        );
        assert_eq!(events[4], StreamEvent::Done(StopReason::ToolUse));

        let history = CompletionRequest::new(
            "gemini-test",
            vec![Message::assistant("").with_tool_calls(vec![call.clone()])],
        );
        let replay = provider.request_body(&history).unwrap();
        assert_eq!(replay["contents"][0]["parts"][0]["thoughtSignature"], "signed-thought");
    }

    #[tokio::test]
    async fn malformed_function_call_finish_reason_is_an_error() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            read_request(&mut socket).await;
            let response =
                sse_response(&[r#"{"candidates":[{"finishReason":"MALFORMED_FUNCTION_CALL"}]}"#]);
            socket.write_all(response.as_bytes()).await.unwrap();
        });
        let provider =
            GeminiProvider::new(SecretString::from("secret"), format!("http://{address}")).unwrap();
        let stream = provider
            .complete(CompletionRequest::new("gemini-test", vec![]), CancellationToken::new())
            .await
            .unwrap();
        let events = stream.collect::<Vec<_>>().await;
        server.await.unwrap();
        assert_eq!(events.len(), 1);
        let error = events.into_iter().next().unwrap().unwrap_err();
        assert_eq!(error.kind, ProviderErrorKind::Protocol);
        assert!(error.message.contains("MALFORMED_FUNCTION_CALL"));
    }

    #[tokio::test]
    async fn cancellation_interrupts_an_idle_stream() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            read_request(&mut socket).await;
            socket
                .write_all(
                    b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n",
                )
                .await
                .unwrap();
            let mut byte = [0_u8; 1];
            let _ = socket.read(&mut byte).await.unwrap();
        });
        let provider =
            GeminiProvider::new(SecretString::from("secret"), format!("http://{address}")).unwrap();
        let cancellation = CancellationToken::new();
        let mut stream = provider
            .complete(CompletionRequest::new("gemini-test", vec![]), cancellation.clone())
            .await
            .unwrap();
        cancellation.cancel();
        let error = stream.next().await.unwrap().unwrap_err();
        assert_eq!(error.kind, ProviderErrorKind::Cancelled);
        drop(stream);
        server.await.unwrap();
    }

    #[test]
    fn maps_http_errors_and_stop_reasons() {
        assert_eq!(
            api_error(StatusCode::UNAUTHORIZED, "bad key", None).kind,
            ProviderErrorKind::Authentication
        );
        assert_eq!(
            api_error(StatusCode::TOO_MANY_REQUESTS, "slow down", None).kind,
            ProviderErrorKind::RateLimited
        );
        assert_eq!(
            api_error(StatusCode::INTERNAL_SERVER_ERROR, "broken", None).kind,
            ProviderErrorKind::Server
        );
        assert_eq!(map_finish_reason(Some("MAX_TOKENS"), false), StopReason::MaxTokens);
        assert_eq!(map_finish_reason(Some("STOP_SEQUENCE"), false), StopReason::StopSequence);
        assert_eq!(map_finish_reason(Some("STOP"), true), StopReason::ToolUse);
    }
}
