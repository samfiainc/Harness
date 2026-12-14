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

The entries are a snapshot of the providers' published limits and prices taken
on 2026-12-13, and they will go stale. Three limits of the snapshot matter:

- Prices are for each model's base tier. Providers that charge more above a
  prompt-size threshold, or for one-hour cache writes, are under-priced by the
  catalog in those cases.
- Gemini 3.8 Flash's published price doubles on 2027-01-01.
- Only models whose limits were confirmed are listed. Other models still work
  through a qualified spec, but have no context window or price.

Add or correct entries with `ModelCatalog::built_in().with_models([...])` and
pass the result to `ProviderRegistry::with_catalog`.

### Usage and cost

`Usage` categories are disjoint in every adapter: `input_tokens` is the part
of the prompt that was neither read from nor written to a cache. The prompt
size is `input_tokens + cache_read_tokens + cache_write_tokens`, and
`ModelPricing::cost(usage)` prices each category once. Ollama is the
exception: its cached-token count is reported as the server sends it.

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
`push_stream` scripts a stream that fails part-way, and `push_error` scripts a
request that fails outright. The crate's own tests are offline: adapters are
exercised against local TCP listeners and replayed server-sent-event
transcripts under `tests/fixtures`.
