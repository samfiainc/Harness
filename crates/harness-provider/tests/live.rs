//! Live smoke tests against the real provider APIs.
//!
//! Every test is `#[ignore]`d and additionally skips itself, with a message,
//! unless the provider's API key variable is set. They cost a few cents in
//! total. Run them with:
//!
//! ```text
//! cargo test -p harness-provider --test live -- --ignored --nocapture
//! ```
//!
//! | Test | Needs | Model override |
//! |---|---|---|
//! | `anthropic` | `ANTHROPIC_API_KEY` | `HARNESS_LIVE_ANTHROPIC_MODEL` |
//! | `openai_chat` | `OPENAI_API_KEY` | `HARNESS_LIVE_OPENAI_MODEL` |
//! | `openai_responses` | `OPENAI_API_KEY` | `HARNESS_LIVE_OPENAI_RESPONSES_MODEL` |
//! | `gemini` | `GEMINI_API_KEY` or `GOOGLE_API_KEY` | `HARNESS_LIVE_GEMINI_MODEL` |
//! | `ollama` | `HARNESS_LIVE_OLLAMA_MODEL` (a pulled model with tool support) | |
//!
//! Without an override each test uses the cheapest suitable model in the
//! built-in catalog, and the context-overflow step uses the provider's model
//! with the smallest context window, to keep the oversized request small.

use std::time::Duration;

use futures::StreamExt;
use harness_core::{Message, ToolCall, ToolSpec, Usage};
use harness_provider::{
    CompletionRequest, ModelCatalog, ModelProvider, ModelSpec, ProviderError, ProviderErrorKind,
    ProviderId, ProviderRegistry, ProviderStateSink, ReasoningControl, StopReason, StreamEvent,
    invalid_tool_arguments,
};
use serde_json::json;
use tokio_util::sync::CancellationToken;

/// Longest a single live request may take before the test gives up.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(180);

/// The value the tool returns; the model must repeat it to prove the tool
/// result reached it.
const SECRET: &str = "tangerine-4217";

/// Fragments that `harness_context::is_context_overflow` recognises. The
/// overflow step asserts that the live error text still contains one, so a
/// provider rewording its error is noticed here and not in production.
const OVERFLOW_FRAGMENTS: [&str; 22] = [
    "prompt is too long",
    "prompt too long",
    "exceed context limit",
    "exceeds context limit",
    "request_too_large",
    "request too large",
    "context_length_exceeded",
    "context length exceeded",
    "maximum context length",
    "context window",
    "context_window_exceeded",
    "exceeds the maximum number of tokens",
    "exceeds the maximum allowed number of tokens",
    "input token count",
    "input is too long",
    "input too long",
    "too many input tokens",
    "too many tokens in",
    "exceeds the available context size",
    "exceeds the model's context",
    "reduce the length of the",
    "tokens exceeds the limit",
];

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok().map(|value| value.trim().to_owned()).filter(|value| !value.is_empty())
}

/// Returns whether the test should run, printing why not otherwise.
fn enabled(test: &str, variables: &[&str]) -> bool {
    if variables.iter().any(|variable| env(variable).is_some()) {
        return true;
    }
    eprintln!("skipping live test `{test}`: set {} to run it", variables.join(" or "));
    false
}

fn price(model: &ModelSpec) -> u128 {
    model.pricing.map_or(u128::MAX, |pricing| pricing.input_micros_per_million)
}

/// The cheapest catalog model of `provider` that passes `filter`.
fn cheapest(provider: ProviderId, filter: impl Fn(&ModelSpec) -> bool) -> String {
    ModelCatalog::built_in()
        .for_provider(provider)
        .filter(|model| filter(model))
        .min_by_key(|model| price(model))
        .map(|model| model.wire_model.to_string())
        .expect("the built-in catalog lists a model for every native provider")
}

/// The catalog model of `provider` with the smallest context window, and
/// that window in tokens.
fn smallest_window(provider: ProviderId) -> (String, u32) {
    ModelCatalog::built_in()
        .for_provider(provider)
        .min_by_key(|model| (model.limits.context_tokens, price(model)))
        .map(|model| (model.wire_model.to_string(), model.limits.context_tokens))
        .expect("the built-in catalog lists a model for every native provider")
}

/// What one streamed turn produced.
#[derive(Debug, Default)]
struct Turn {
    text: String,
    reasoning: String,
    calls: Vec<ToolCall>,
    usage: Option<Usage>,
    stop: Option<StopReason>,
    /// The assistant message for the next request, provider state attached.
    assistant: Option<Message>,
}

async fn complete(
    provider: &dyn ModelProvider,
    mut request: CompletionRequest,
) -> Result<Turn, ProviderError> {
    let sink = ProviderStateSink::new();
    request.provider_state = Some(sink.clone());
    let run = async {
        let mut stream = provider.complete(request, CancellationToken::new()).await?;
        let mut turn = Turn::default();
        while let Some(event) = stream.next().await {
            match event? {
                StreamEvent::TextDelta(delta) => turn.text.push_str(&delta),
                StreamEvent::ReasoningDelta(delta) => turn.reasoning.push_str(&delta),
                StreamEvent::ToolCall(call) => turn.calls.push(call),
                StreamEvent::Usage(usage) => turn.usage = Some(usage),
                StreamEvent::Done(reason) => turn.stop = Some(reason),
            }
        }
        Ok::<Turn, ProviderError>(turn)
    };
    let mut turn = tokio::time::timeout(REQUEST_TIMEOUT, run)
        .await
        .unwrap_or_else(|_| panic!("no answer within {REQUEST_TIMEOUT:?}"))?;
    let mut assistant = Message::assistant(turn.text.clone()).with_tool_calls(turn.calls.clone());
    sink.attach(&mut assistant);
    turn.assistant = Some(assistant);
    Ok(turn)
}

fn request(model: &str, messages: Vec<Message>) -> CompletionRequest {
    let mut request = CompletionRequest::new(model, messages);
    // Room for a reasoning model to think and still answer.
    request.max_output_tokens = 4_096;
    request.metadata = json!({"run_id": format!("live-{}", clock_nonce()), "step": 1});
    request
}

/// A per-process nonce without a dependency: the clock's nanoseconds.
fn clock_nonce() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_nanos())
}

fn secret_tool() -> ToolSpec {
    ToolSpec {
        name: "get_secret".into(),
        description: "Returns the secret word. Takes the name of the vault to read.".into(),
        input_schema: json!({
            "type": "object",
            "properties": {"vault": {"type": "string", "description": "Vault name"}},
            "required": ["vault"],
        }),
    }
}

/// Step 1: a plain streamed completion.
async fn plain_completion(provider: &dyn ModelProvider, model: &str) {
    let turn =
        complete(provider, request(model, vec![Message::user("Reply with the single word: pong")]))
            .await
            .unwrap_or_else(|error| panic!("plain completion on {model} failed: {error}"));
    assert!(turn.text.to_lowercase().contains("pong"), "unexpected answer: {:?}", turn.text);
    assert_eq!(turn.stop, Some(StopReason::EndTurn), "{turn:?}");
    assert!(turn.calls.is_empty(), "{turn:?}");
    let usage = turn.usage.unwrap_or_else(|| panic!("{model} reported no usage"));
    assert!(usage.prompt_tokens() > 0 && usage.output_tokens > 0, "{usage:?}");
    eprintln!("  plain completion ok: {:?}, {usage:?}", turn.text.trim());
}

/// Step 2: the model calls a tool, gets the result, and uses it.
///
/// No provider-neutral way to force a tool exists (and current Claude models
/// reject forced tool choice), so the prompt leaves no other way to answer.
async fn tool_round_trip(provider: &dyn ModelProvider, model: &str) {
    let mut messages = vec![
        Message::system(
            "You cannot know the secret word. The only way to learn it is the get_secret tool.",
        ),
        Message::user(
            "Call get_secret for the vault named \"main\", then tell me the secret word.",
        ),
    ];
    let mut first = request(model, messages.clone());
    first.tools = vec![secret_tool()];
    let turn = complete(provider, first)
        .await
        .unwrap_or_else(|error| panic!("tool request on {model} failed: {error}"));
    assert_eq!(turn.stop, Some(StopReason::ToolUse), "{turn:?}");
    assert_eq!(turn.calls.len(), 1, "{turn:?}");
    let call = &turn.calls[0];
    assert_eq!(call.name, "get_secret");
    assert_eq!(invalid_tool_arguments(&call.arguments), None);
    assert_eq!(call.arguments["vault"], "main", "{:?}", call.arguments);

    let assistant = turn.assistant.expect("complete() always builds the assistant message");
    let had_state = assistant.provider_state().is_some();
    messages.push(assistant);
    messages.push(Message::tool(call.id.clone(), "get_secret", SECRET));
    let mut second = request(model, messages);
    second.tools = vec![secret_tool()];
    second.metadata["step"] = json!(2);
    let answer = complete(provider, second)
        .await
        .unwrap_or_else(|error| panic!("tool result request on {model} failed: {error}"));
    assert!(answer.text.contains(SECRET), "the tool result did not reach the model: {answer:?}");
    assert_eq!(answer.stop, Some(StopReason::EndTurn), "{answer:?}");
    eprintln!("  tool round trip ok (provider state replayed: {had_state})");
}

/// Step 4: an oversized prompt fails with an error the overflow matcher of
/// `harness-context` would recognise.
async fn context_overflow(provider: &dyn ModelProvider, model: &str, window_tokens: u32) {
    // " token" is one token in every current tokenizer; half as many again as
    // the window leaves no doubt.
    let words = usize::try_from(window_tokens).unwrap_or(usize::MAX) / 2 * 3;
    let prompt = "token ".repeat(words);
    let mut oversized = request(model, vec![Message::user(prompt)]);
    oversized.max_output_tokens = 16;
    let error = match complete(provider, oversized).await {
        Err(error) => error,
        Ok(turn) => panic!("{model} accepted a prompt of about {words} tokens: {turn:?}"),
    };
    let lower = error.message.to_ascii_lowercase();
    assert!(
        matches!(
            error.kind,
            ProviderErrorKind::InvalidRequest
                | ProviderErrorKind::Server
                | ProviderErrorKind::Protocol
        ),
        "overflow must not look retryable-by-waiting or like an auth failure: {error}"
    );
    assert!(
        OVERFLOW_FRAGMENTS.iter().any(|fragment| lower.contains(fragment)),
        "the overflow error of {model} is not recognised as one: {error}"
    );
    eprintln!("  context overflow ok: {}", error.message.chars().take(160).collect::<String>());
}

fn resolve(spec: &str) -> (std::sync::Arc<dyn ModelProvider>, String) {
    let resolved = ProviderRegistry::from_process_env()
        .resolve(spec)
        .unwrap_or_else(|error| panic!("cannot resolve `{spec}`: {error}"));
    let (provider, model) = resolved.into_parts();
    (provider, model.to_string())
}

#[tokio::test]
#[ignore = "calls the Anthropic API; needs ANTHROPIC_API_KEY"]
async fn anthropic() {
    if !enabled("anthropic", &["ANTHROPIC_API_KEY"]) {
        return;
    }
    let model = env("HARNESS_LIVE_ANTHROPIC_MODEL")
        .unwrap_or_else(|| cheapest(ProviderId::Anthropic, |_| true));
    eprintln!("anthropic: {model}");
    let (provider, model) = resolve(&format!("anthropic/{model}"));
    plain_completion(provider.as_ref(), &model).await;
    tool_round_trip(provider.as_ref(), &model).await;

    // Step 3: the second of two identical requests reads the prompt cache.
    // The prefix must exceed the model's minimum cacheable size (at most 4,096
    // tokens), and the nonce keeps earlier runs from having cached it already.
    let system = format!(
        "Session {}. {}",
        clock_nonce(),
        "You are a careful assistant. Follow the house style exactly. ".repeat(900)
    );
    let cached = |step: u32| {
        let mut request = request(
            &model,
            vec![Message::system(system.clone()), Message::user("Reply with the word: cached")],
        );
        request.metadata["step"] = json!(step);
        request
    };
    let first = complete(provider.as_ref(), cached(1)).await.unwrap().usage.unwrap();
    let second = complete(provider.as_ref(), cached(2)).await.unwrap().usage.unwrap();
    assert!(
        first.cache_write_tokens > 0,
        "the first request wrote no cache entry: {first:?} (prefix below the model's minimum?)"
    );
    assert!(second.cache_read_tokens > 0, "the second request read nothing: {second:?}");
    assert_eq!(second.prompt_tokens(), first.prompt_tokens(), "{first:?} vs {second:?}");
    eprintln!(
        "  prompt cache ok: wrote {}, read {}",
        first.cache_write_tokens, second.cache_read_tokens
    );

    let (overflow_model, window) = smallest_window(ProviderId::Anthropic);
    let (provider, overflow_model) = resolve(&format!("anthropic/{overflow_model}"));
    context_overflow(provider.as_ref(), &overflow_model, window).await;
}

#[tokio::test]
#[ignore = "calls the OpenAI API; needs OPENAI_API_KEY"]
async fn openai_chat() {
    if !enabled("openai_chat", &["OPENAI_API_KEY"]) {
        return;
    }
    // Several GPT-6 models do function calling on Chat Completions only with
    // reasoning switched off, so the default is the cheapest non-reasoning model.
    let model = env("HARNESS_LIVE_OPENAI_MODEL").unwrap_or_else(|| {
        cheapest(ProviderId::OpenAi, |model| model.reasoning_control == ReasoningControl::None)
    });
    eprintln!("openai (chat completions): {model}");
    let (provider, model) = resolve(&format!("openai/{model}"));
    plain_completion(provider.as_ref(), &model).await;
    tool_round_trip(provider.as_ref(), &model).await;

    let (overflow_model, window) = smallest_window(ProviderId::OpenAi);
    let (provider, overflow_model) = resolve(&format!("openai/{overflow_model}"));
    context_overflow(provider.as_ref(), &overflow_model, window).await;
}

#[tokio::test]
#[ignore = "calls the OpenAI API; needs OPENAI_API_KEY"]
async fn openai_responses() {
    if !enabled("openai_responses", &["OPENAI_API_KEY"]) {
        return;
    }
    let model = env("HARNESS_LIVE_OPENAI_RESPONSES_MODEL")
        .unwrap_or_else(|| cheapest(ProviderId::OpenAi, |_| true));
    eprintln!("openai-responses: {model}");
    let (provider, model) = resolve(&format!("openai-responses/{model}"));
    plain_completion(provider.as_ref(), &model).await;
    tool_round_trip(provider.as_ref(), &model).await;

    let (overflow_model, window) = smallest_window(ProviderId::OpenAi);
    let (provider, overflow_model) = resolve(&format!("openai-responses/{overflow_model}"));
    context_overflow(provider.as_ref(), &overflow_model, window).await;
}

#[tokio::test]
#[ignore = "calls the Gemini API; needs GEMINI_API_KEY or GOOGLE_API_KEY"]
async fn gemini() {
    if !enabled("gemini", &["GEMINI_API_KEY", "GOOGLE_API_KEY"]) {
        return;
    }
    let model =
        env("HARNESS_LIVE_GEMINI_MODEL").unwrap_or_else(|| cheapest(ProviderId::Gemini, |_| true));
    eprintln!("gemini: {model}");
    let (provider, model) = resolve(&format!("gemini/{model}"));
    plain_completion(provider.as_ref(), &model).await;
    tool_round_trip(provider.as_ref(), &model).await;

    let (overflow_model, window) = smallest_window(ProviderId::Gemini);
    let (provider, overflow_model) = resolve(&format!("gemini/{overflow_model}"));
    context_overflow(provider.as_ref(), &overflow_model, window).await;
}

#[tokio::test]
#[ignore = "calls a local Ollama server; needs HARNESS_LIVE_OLLAMA_MODEL"]
async fn ollama() {
    if !enabled("ollama", &["HARNESS_LIVE_OLLAMA_MODEL"]) {
        return;
    }
    let model = env("HARNESS_LIVE_OLLAMA_MODEL").unwrap_or_default();
    eprintln!("ollama: {model}");
    let (provider, model) = resolve(&format!("ollama/{model}"));
    plain_completion(provider.as_ref(), &model).await;
    tool_round_trip(provider.as_ref(), &model).await;
    // No overflow step: Ollama truncates an oversized prompt to the model's
    // configured context instead of rejecting it.
}
