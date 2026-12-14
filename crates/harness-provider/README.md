# harness-provider

Streaming model providers for Harness. Every provider implements one trait:

```rust
#[async_trait]
pub trait ModelProvider: Send + Sync + 'static {
    fn id(&self) -> &str;
    async fn complete(
        &self,
        request: CompletionRequest,
        cancellation: CancellationToken,
    ) -> Result<ProviderStream, ProviderError>;
}
```

A `ProviderStream` yields `TextDelta`, `ReasoningDelta`, `ToolCall`, `Usage`
and finally `Done(StopReason)`. Tool calls are emitted whole; the runtime never
sees partial JSON.

A `CompletionRequest` carries the model, the messages, the tools, an output
limit and an optional temperature, plus three optional extras described below:
`reasoning`, `provider_state` and `metadata`. Build it with
`CompletionRequest::new`, or end a struct literal with
`..CompletionRequest::default()` so that later options do not break the call
site.

## Quick start

```rust
use harness_provider::{CompletionRequest, ProviderRegistry};

let registry = ProviderRegistry::from_process_env();
let resolved = registry.resolve("anthropic/claude-sonnet-5-5")?;
let context_window = registry.catalog().context_window(resolved.model.as_str());

let (provider, model) = resolved.into_parts();
let request = CompletionRequest::new(model.as_str(), messages);
let stream = provider.complete(request, cancellation).await?;
```

The provider returned by the registry already retries transient failures and
tracks rate limits. Keep it and reuse it; `resolve` builds a new one each call.

## Model specs

```text
spec     = provider "/" model | model
provider = a registered provider name or alias, case-insensitive
model    = the rest of the string; it may itself contain "/"
```

- `anthropic/claude-sonnet-5-5`, `openai/gpt-4.1`, `ollama/qwen2.5-coder`: the
  text before the first `/` names the provider and the rest is the model.
- `openrouter/anthropic/claude-sonnet-5-5`: only the first `/` separates, so
  models whose own names contain `/` work.
- `claude-sonnet-5-5`: a bare name is looked up in the model catalog and
  resolves when exactly one provider serves it. A name the catalog does not
  know, or one that matches several providers, is an error that says how to
  qualify it.
- A qualified model that is a catalog ID of that provider is translated to its
  wire ID. Any other model name is sent to the provider unchanged, so models
  newer than the catalog work without a release.

## Providers and environment variables

| Spec prefix | API | API key variable | Base URL variable | Default base URL |
|---|---|---|---|---|
| `anthropic` | Anthropic Messages | `ANTHROPIC_API_KEY` | `ANTHROPIC_BASE_URL` | `https://api.anthropic.com` |
| `openai` | OpenAI Chat Completions | `OPENAI_API_KEY` | `OPENAI_BASE_URL` | `https://api.openai.com/v1` |
| `openai-responses` | OpenAI Responses | `OPENAI_API_KEY` | `OPENAI_BASE_URL` | `https://api.openai.com/v1` |
| `gemini` (alias `google`) | Gemini | `GEMINI_API_KEY`, then `GOOGLE_API_KEY` | `GEMINI_BASE_URL` | `https://generativelanguage.googleapis.com/v1beta` |
| `ollama` | Ollama chat | none | `OLLAMA_BASE_URL`, then `OLLAMA_HOST` | `http://127.0.0.1:11434` |
| `openrouter` | OpenAI-compatible | `OPENROUTER_API_KEY` | `OPENROUTER_BASE_URL` | `https://openrouter.ai/api/v1` |
| `groq` | OpenAI-compatible | `GROQ_API_KEY` | `GROQ_BASE_URL` | `https://api.groq.com/openai/v1` |
| `deepseek` | OpenAI-compatible | `DEEPSEEK_API_KEY` | `DEEPSEEK_BASE_URL` | `https://api.deepseek.com/v1` |
| `xai` | OpenAI-compatible | `XAI_API_KEY` | `XAI_BASE_URL` | `https://api.x.ai/v1` |
| `mistral` | OpenAI-compatible | `MISTRAL_API_KEY` | `MISTRAL_BASE_URL` | `https://api.mistral.ai/v1` |
| `together` | OpenAI-compatible | `TOGETHER_API_KEY` | `TOGETHER_BASE_URL` | `https://api.together.xyz/v1` |
| `fireworks` | OpenAI-compatible | `FIREWORKS_API_KEY` | `FIREWORKS_BASE_URL` | `https://api.fireworks.ai/inference/v1` |
| `cerebras` | OpenAI-compatible | `CEREBRAS_API_KEY` | `CEREBRAS_BASE_URL` | `https://api.cerebras.ai/v1` |
| `openai-compatible` | OpenAI-compatible | `OPENAI_COMPATIBLE_API_KEY` (optional) | `OPENAI_COMPATIBLE_BASE_URL` (required) | none |

Notes:

- Empty or whitespace-only values count as unset.
- A base URL without a scheme, such as `OLLAMA_HOST=gpu-box:11434`, gets
  `http://`. Anything other than `http` or `https` is rejected.
- A missing key is reported when the spec is resolved, naming the variable:
  ``provider `groq` is not configured: set GROQ_API_KEY to your API key``.
- Register further OpenAI-compatible servers in code:
  `registry.with_openai_compatible("lab", "http://lab.internal/v1", Some("LAB_API_KEY"))`.
  `LAB_BASE_URL` then overrides the URL.

The registry reads configuration through a closure, so tests and embedders do
not depend on the process environment:

```rust
let registry = ProviderRegistry::new(move |name| settings.get(name).cloned());
```

`ProviderRegistry::describe()` returns one `ProviderDescription` per provider:
its name and aliases, API, key and base-URL variables, the variable currently
supplying the key, the effective base URL, whether it is configured, and what
to set if it is not. It never contains a credential, so it is safe to print
from a `harness doctor` or `harness models` command.

## Model catalog

`ModelCatalog::built_in()` lists current Anthropic, OpenAI and Gemini models
with context window, maximum output, tool, vision and reasoning support,
options the model rejects (for example a sampling temperature on reasoning
models), and list pricing.

```rust
let catalog = ModelCatalog::built_in();
catalog.context_window("anthropic/claude-opus-5-5"); // Some(1_000_000)
catalog.max_output_tokens("gpt-4.1");                // Some(32_768)
catalog.pricing("gemini-3.8-flash");                 // Some(ModelPricing { .. })
catalog.find("claude-haiku-4-5-20251001")?;          // aliases resolve too
```

Lookups accept catalog IDs, wire IDs, aliases and `provider/`-prefixed names,
and return `None` (or an error from `find`) for unknown and ambiguous names.

Each entry also says how the model's reasoning is steered
(`ModelSpec::reasoning_control`): by a named effort level, with the top of the
model's scale and whether it reasons by default, by a token budget, or not at
all. The adapters use the catalog to phrase requests, so a catalog passed to
`ProviderRegistry::with_catalog` reaches them too.

The entries were checked against the providers' model, pricing and reasoning
pages on 2026-12-14; the source pages are named above each provider's table in
`src/catalog.rs`. They will go stale. The limits of the snapshot:

- Prices are for each model's base tier. Providers that charge more above a
  prompt-size threshold, or for longer-lived cache writes, are under-priced by
  the catalog in those cases.
- Gemini 3.8 Flash's published price doubles on 2027-01-01.
- Only models whose limits were confirmed are listed. Other models still work
  through a qualified spec, but have no context window or price.
- Which OpenAI models reject a sampling temperature is carried over from the
  previous snapshot; OpenAI's model pages do not state it.
- On Chat Completions, GPT-6 Astra and GPT-6.1 Sol do no function calling, and
  GPT-6 Sol and GPT-6 Luna only with reasoning off. Use the `openai-responses`
  provider for agent work on GPT-6 models.

Add or correct entries with `ModelCatalog::built_in().with_models([...])` and
pass the result to `ProviderRegistry::with_catalog`.

### Usage and cost

`Usage` categories are disjoint in every adapter: `input_tokens` is the part
of the prompt that was neither read from nor written to a cache. The prompt
size is `input_tokens + cache_read_tokens + cache_write_tokens`
(`Usage::prompt_tokens()`), and `ModelPricing::cost(usage)` prices each
category once.

The providers differ on the wire. Anthropic reports cached tokens next to
`input_tokens`. OpenAI, Gemini and Ollama report the whole prompt as input with
the cached part as a subset, and their adapters subtract it; OpenAI cache
writes, which newer models bill at a premium, are reported in
`cache_write_tokens`.

So that a caller does not have to know this, `ResolvedModel::usage_accounting`
(also on `ProviderApi` and `ProviderDescription`) states how the events it
will receive count cached tokens. It is `UsageAccounting::CacheExclusive` for
every provider in this crate. `CacheInclusive` and `Unknown` exist for
providers implemented elsewhere; a failover chain reports `Unknown` when its
targets disagree.

## Reasoning

Set `CompletionRequest::reasoning` to ask the model to think:

```rust
use harness_provider::{ReasoningConfig, ReasoningEffort};

let request = CompletionRequest::new(model, messages)
    .with_reasoning(ReasoningEffort::High);
// or, for models steered by a budget:
request.reasoning = Some(ReasoningConfig::new(ReasoningEffort::High).with_budget_tokens(12_000));
```

`None` sends no reasoning option, so the model runs at its provider's default.
The effort is `Low`, `Medium`, `High` or `Max`; `Max` means the top of the
model's own scale and never names a level the model rejects.

| Provider | Sent | Notes |
|---|---|---|
| Anthropic, Claude Opus 4.6 and later | `thinking: {type: "adaptive", display: "summarized"}` and `output_config.effort` | `Max` is `max`. A budget is ignored: these models reject or deprecate it. |
| Anthropic, Claude Haiku 4.5 | `thinking: {type: "enabled", budget_tokens}` | The budget is the explicit value or 2,048 / 8,192 / 16,384 / 32,000 by effort, at least 1,024, and at most `max_output_tokens - 1,024`. If that leaves no room, thinking is not requested. With tools, the `interleaved-thinking-2025-05-14` beta is sent. |
| OpenAI Responses | `reasoning: {effort, summary: "auto"}` | `Max` is `max`, `xhigh` or `high` by model. |
| OpenAI Chat Completions | `reasoning_effort` | Same scale. For a model the catalog does not know, the field is sent only to OpenAI's own endpoint; enable it for another server with `OpenAiProvider::with_reasoning_effort(true)`. |
| Gemini 3 and 4 | `thinkingConfig: {thinkingLevel, includeThoughts: true}` | `Max` is `xhigh` on Gemini 4 Neon and Hydrogen, `high` elsewhere. |
| Gemini 2.5 | `thinkingConfig: {thinkingBudget, includeThoughts: true}` | |
| Ollama | `think: "low" \| "medium" \| "high"` | A model without a thinking mode rejects the field; that one error is retried without it. |

Behaviour that follows from the providers' rules:

- A model whose catalog entry has no reasoning ignores the option; the adapter
  logs that at `debug` and sends the request without it.
- A temperature is not sent where the model would reject it: on Claude Opus
  4.7 and later, on Claude Haiku 4.5 while thinking is on, and on OpenAI
  reasoning models. This applies with or without the reasoning option.
- Thinking tokens count toward `max_output_tokens` on every provider. Leave
  room: a small limit with a high effort ends the turn with `MaxTokens` and no
  answer.
- A model that is not in the catalog is treated as a current one of its
  provider.

Reasoning text arrives as `ReasoningDelta`. Anthropic and Gemini return
summaries only when asked, which the adapters do whenever `reasoning` is set.

## Preserving reasoning across tool turns

Reasoning models return opaque data that must be sent back unmodified for the
model to continue after a tool call: Anthropic thinking blocks with their
signatures, OpenAI Responses reasoning items, Gemini thought signatures.
`StreamEvent` cannot carry it, so it leaves the adapter through a sink in the
request and is stored on the assistant message:

```rust
use harness_provider::ProviderStateSink;

let sink = ProviderStateSink::new();
let mut request = CompletionRequest::new(model, messages);
request.provider_state = Some(sink.clone());

let mut stream = provider.complete(request, cancellation).await?;
// ... drain the stream into `text` and `calls` ...

let mut assistant = Message::assistant(text).with_tool_calls(calls);
sink.attach(&mut assistant);   // after StreamEvent::Done
```

The state lands in `Message.metadata` under `Message::PROVIDER_STATE_KEY`
(`"provider_state"`). Sending the stored message in a later request is all it
takes: the adapter finds its own entry and rebuilds the turn in the provider's
order. Other providers ignore the entry, so sessions can still move between
providers.

Rules for whoever stores the messages:

- Treat the value as opaque. Do not edit or display it. Deleting it is always
  safe; the model then answers without that reasoning.
- If a message's text or tool calls are changed after the fact, the adapter
  notices the mismatch and sends the turn without its reasoning data.
- Current Claude models, and OpenAI models from GPT-6.2, bind reasoning to the
  conversation that produced it. Pruning an earlier tool result, editing the
  system prompt or tool list, or compacting while keeping recent turns
  invalidates the state of every later assistant message. Anthropic may reject
  such a request with a 400. After rewriting history, call
  `strip_provider_state(&mut messages)`, or configure
  `ThinkingMismatch::DropBlock` (below).

`AnthropicProvider::with_thinking_mismatch` and
`ProviderRegistry::with_thinking_mismatch` choose what the API does with a
thinking block whose conversation was edited: `Unset` (default) sends no
preference, `Error` always rejects, `DropBlock` drops the failing blocks and
answers without them. The last two send the
`thinking-binding-controls-2026-08-01` beta header, which endpoints that do
not know it reject.

The design, the stored shapes and the open questions are in
[docs/REASONING_STATE.md](docs/REASONING_STATE.md).

## Images

`ContentPart::Image { media_type, data }` holds base64 data. Every adapter
checks the images of a request before sending anything and fails with an
`InvalidRequest` error that names the image, the message and the limit:

| Provider | Media types | Per image (base64) | Per request |
|---|---|---|---|
| Anthropic | JPEG, PNG, GIF, WebP | 10 MB | 600 images, 128 MB |
| OpenAI | PNG, JPEG, WebP, GIF | about 20 MB (data URL limit) | 512 MB |
| Gemini | PNG, JPEG, WebP, HEIC, HEIF | 20 MB | 3,600 images, 20 MB |
| Ollama | not checked | 64 MB | 256 MB |

- The data must be standard padded base64 without line breaks, and not a data
  URL.
- `image/jpg` is sent as `image/jpeg`. If the first bytes identify a PNG,
  JPEG, GIF or WebP, that type is sent whatever was declared, because
  providers reject a mismatch.
- A model whose catalog entry has no vision is refused with
  ``model `x` does not accept image input``. Unknown models are assumed to
  accept images.
- Only user and tool messages carry images. Images in system and assistant
  messages are left out by the Anthropic, Chat Completions and Gemini
  adapters, rejected by the OpenAI Responses adapter, and attached as they
  are by the Ollama adapter.

Images in tool results reach the model as follows:

| Provider | Where |
|---|---|
| Anthropic | Image blocks inside the `tool_result`. |
| OpenAI Responses | `input_image` items in the `function_call_output`. |
| Gemini 3 and later | `inlineData` parts inside the `functionResponse` (PNG, JPEG, WebP). |
| Gemini 2.5, other formats | Left out; the response gains an `omitted_images` note and a warning is logged. |
| OpenAI Chat Completions | A `tool` message takes text only, so the images follow in one user message after all tool messages of the turn. |
| Ollama | The `images` field of the tool message. Ollama documents `images` for user messages only. |

## Request identity

When `CompletionRequest::metadata` has a `run_id` (and optionally a `step`),
requests to OpenAI's own endpoints carry
`X-Client-Request-Id: harness-<run_id>-<step>`. Every attempt of a step sends
the same value, so after a network failure OpenAI support can tell whether an
earlier attempt was received. OpenAI errors include the server's
`x-request-id`; Anthropic errors already include theirs.

This is identification, not de-duplication. Neither Anthropic, OpenAI nor
Gemini documents an idempotency key for completions, so a request that is
retried after the provider received it can be billed twice. The retry layer
keeps that window small: it only retries failures that happen before the first
stream event.

## Anthropic prompt caching

`AnthropicProvider` marks three positions with
`cache_control: {"type": "ephemeral"}`: the last tool definition, the last
system block, and the last content block of the final message. The API allows
four breakpoints per request. Each step of an agent loop then reads the
previous step's prefix from the cache and pays the write premium only for what
was appended. Cache reads and writes are reported in
`Usage::cache_read_tokens` and `Usage::cache_write_tokens`.

Caching only helps when the prefix is byte-stable. Keep the system prompt and
the tool list identical between steps, and append to the conversation rather
than editing earlier messages. A prefix below the model's minimum cacheable
size is silently not cached.

Choose the mode with `AnthropicProvider::with_prompt_caching` or
`ProviderRegistry::with_prompt_caching`: `FiveMinutes` (default), `OneHour`,
or `Disabled`.

## Errors

`ProviderError` carries a `ProviderErrorKind`, a message, and the server's
`retry-after` when it sent one.

| Kind | Meaning | Retryable |
|---|---|---|
| `Network` | Connection failure, timeout, or a stream that closed early | yes |
| `RateLimited` | HTTP 429 or a rate-limit error | yes |
| `Server` | 5xx, including Anthropic `overloaded_error` / 529 | yes |
| `Authentication` | Bad or missing key, no permission, exhausted quota or billing | no |
| `InvalidRequest` | The request was rejected, or the model declined to answer | no |
| `Protocol` | The provider sent something the adapter cannot interpret | no |
| `Cancelled` | The cancellation token fired | no |

Behaviour worth knowing:

- **Malformed tool input.** If the model produces tool arguments that are not
  a JSON object, usually because the output-token limit cut them off, the
  stream is not failed. The adapter emits the `ToolCall` with a marker object
  as its arguments. Check `invalid_tool_arguments(&call.arguments)` before
  executing a call; when it returns `Some(reason)`, answer the call with an
  error tool result instead of running the tool.
- **Refusals.** Anthropic's `refusal` stop reason and OpenAI's
  `content_filter` finish reason end the stream with an `InvalidRequest` error
  after any usage event. Tool calls from that turn must not be executed.
- **Truncated streams.** A connection that closes before the provider's
  end-of-message marker ends the stream with a `Network` error rather than
  `Done`, so a cut-off answer is never presented as complete.
- **Unknown events.** Keep-alive pings and event types the adapter does not
  know are skipped.
- **`pause_turn`.** Anthropic only pauses turns that use server-side tools,
  which this adapter does not declare. It is mapped to `EndTurn`.

## Retries

`RetryingProvider::new(provider, RetryPolicy::default())` wraps any provider.
The registry applies it by default; disable it with
`with_retry_policy(None)`.

- An attempt is the request plus the wait for the stream's first event. Only a
  retryable error in that window is retried.
- Once one event has reached the caller, the stream is passed through as is. A
  later error is returned, never retried, because replaying the request would
  duplicate text and tool calls the caller already received.
- The delay is exponential with jitter: each one is sampled between the
  initial delay and three times the previous delay, up to the maximum delay. A
  `retry-after` from the server is a lower bound that jitter never shortens.
- The policy's overall deadline stops further attempts, including when a
  `retry-after` would overrun it.
- Cancellation interrupts an attempt in flight and every sleep.
- Each retry is logged with `tracing` at `warn`, with the provider, model,
  attempt number, delay and error.

The default policy allows 3 attempts, delays between 200 ms and 10 s, and 30 s
overall.

### Rate limits

Adapters built by the registry record the rate-limit headers of every
response into a shared `RateLimitTracker`. Before its first attempt, the retry
layer checks the tracker: if the provider has reported an exhausted window or
a `retry-after` for that model, it waits for the reset, for at most the
policy's maximum delay, instead of sending a request that is known to fail.
`registry.rate_limits().snapshot(provider, model)` exposes the latest values
for display.

## Failover

`FallbackProvider` tries an ordered list of targets, each with its own model
name:

```rust
let resolved = registry.resolve_with_fallbacks(&[
    "anthropic/claude-sonnet-5-5",
    "openai/gpt-5.4",
])?;
```

- The request moves to the next target only when the current one fails with a
  retryable error before its first stream event.
- After partial output there is no failover, for the same reason there is no
  retry.
- Non-retryable errors and cancellation are returned immediately. A request
  the first provider rejects would be rejected again, and a wrong key should
  be noticed, not masked. `with_failover_on` changes the rule.
- If every target fails, the last error is returned with the earlier failures
  appended to its message.
- `resolve_with_fallbacks` requires every spec to be configured, so a broken
  fallback is found at start-up and not during an outage.

Targets resolved by the registry are each wrapped in `RetryingProvider`, so a
provider is retried according to the policy before the chain moves on.

## Testing

`ScriptedProvider` replays scripted streams and records requests.
`push_stream` scripts a stream that fails part-way, `push_error` scripts a
request that fails outright, and `push_with_provider_state` scripts a turn
that fills the request's `ProviderStateSink`. The crate's own tests are
offline: adapters are exercised against local TCP listeners and replayed
server-sent-event transcripts under `tests/fixtures`.

### Live smoke tests

`tests/live.rs` talks to the real APIs. The tests are `#[ignore]`d, and each
one also skips itself with a message unless its key is set:

```sh
cargo test -p harness-provider --test live -- --ignored --nocapture
```

| Test | Runs when | Model override |
|---|---|---|
| `anthropic` | `ANTHROPIC_API_KEY` is set | `HARNESS_LIVE_ANTHROPIC_MODEL` |
| `openai_chat` | `OPENAI_API_KEY` is set | `HARNESS_LIVE_OPENAI_MODEL` |
| `openai_responses` | `OPENAI_API_KEY` is set | `HARNESS_LIVE_OPENAI_RESPONSES_MODEL` |
| `gemini` | `GEMINI_API_KEY` or `GOOGLE_API_KEY` is set | `HARNESS_LIVE_GEMINI_MODEL` |
| `ollama` | `HARNESS_LIVE_OLLAMA_MODEL` names a pulled model | |

Each test streams a plain completion, has the model call a tool and use its
result (with provider state replayed), and sends a prompt larger than the
context window, asserting that the error text contains a fragment that
`harness_context::is_context_overflow` matches. The Anthropic test also sends
one request twice and requires the second to report `cache_read_tokens > 0`.
By default the cheapest suitable catalog model is used, and the overflow step
uses the provider's model with the smallest window. A full run costs a few
cents. A skipped test is reported as passed; read the output to see which ones
ran.
