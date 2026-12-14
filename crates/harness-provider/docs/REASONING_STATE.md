# Provider continuation state

Reasoning models return data that has to be sent back unmodified for the model
to continue after a tool call. This note describes how the provider crate
carries that data, what the agent loop must do, and the one type change that
would make the mechanism simpler.

## What the providers require

| Provider | Data | Rule | Source |
|---|---|---|---|
| Anthropic | `thinking` blocks with a `signature`, and `redacted_thinking` blocks | On the request that returns tool results, the assistant turn's thinking blocks must come back complete, unmodified and in their original positions among the other blocks. Across turns it is recommended. | [Preserving thinking blocks](https://platform.claude.com/docs/en/build-with-claude/thinking#preserving-thinking-blocks) |
| OpenAI Responses | `reasoning` output items with `encrypted_content` | Send every output item of the response back, in order, with the tool outputs. | [Keeping reasoning items in context](https://developers.openai.com/api/docs/guides/reasoning#keeping-reasoning-items-in-context) |
| Gemini | `thoughtSignature` on parts | Return each signature in the part it arrived on. Gemini 3 and 4 reject a request whose first function call of a step has no signature. | [Thought signatures](https://aistudio.google.com/docs/thought-signatures?generate-content=true) |

OpenAI Chat Completions and Ollama have no such data.

## Constraints on the design

- `ContentPart` cannot gain a variant: other crates match it exhaustively.
- `StreamEvent` cannot gain a variant, for the same reason.
- `ModelProvider::complete` cannot change its signature.
- The data must not be smuggled through a tool call's id or arguments.

## Where the state is stored

On the assistant message, in `Message.metadata` under
`Message::PROVIDER_STATE_KEY` (`"provider_state"`). The value is an object with
one entry per API that produced state:

```json
{
  "provider_state": {
    "anthropic": {
      "model": "claude-opus-5-5",
      "content": [
        {"type": "thinking", "thinking": "", "signature": "EosnCk..."},
        {"type": "text", "text": "I'll read the file."},
        {"type": "tool_use", "id": "toolu_01A"}
      ]
    }
  }
}
```

| Key | Content |
|---|---|
| `anthropic` | `content`: the turn's blocks in order. Thinking blocks verbatim; text blocks; a `{type, id}` marker for each tool call. |
| `openai_responses` | `output`: the turn's `reasoning`, `message` and `function_call` output items, verbatim and in order. |
| `gemini` | `parts`: the model turn's parts in order, with `thoughtSignature` where one arrived. Function calls are `{name, id?}` markers. |

Each adapter reads only its own key, so a session that moves between providers
keeps working: the other provider's state is ignored, not sent.

The value is opaque to everything outside the adapter. Store it with the
message, do not edit it, do not render it. It is always safe to delete it
(`Message::clear_provider_state`, `strip_provider_state`): the model then
answers without the reasoning the state carried.

State is recorded only for turns that contain reasoning data, and only when the
stream ends in `Done`. A failed, refused or cancelled turn records nothing. A
value above `MAX_PROVIDER_STATE_BYTES` (4 MiB) is discarded with a warning.

## How the state gets out of the adapter

Through an out-of-band sink that the caller puts in the request:

```rust
let sink = ProviderStateSink::new();
let mut request = CompletionRequest::new(model, messages);
request.provider_state = Some(sink.clone());

let mut stream = provider.complete(request, cancellation).await?;
// ... drain the stream, collecting text and tool calls ...

let mut assistant = Message::assistant(text).with_tool_calls(calls);
sink.attach(&mut assistant);   // after StreamEvent::Done
```

The adapter writes the sink once, immediately before it yields `Done`. Clones of
a sink share one slot, so `RetryingProvider` and `FallbackProvider`, which clone
the request per attempt, need no changes, and the state always comes from the
attempt that produced the answer.

This is additive: no enum gained a variant and the trait is unchanged. A caller
that sets no sink gets today's behaviour.

## How the state gets back in

Nothing to do: send the stored messages. Each adapter looks for its key on
every assistant message and rebuilds the turn in the provider's own order.

The message stays the source of truth for text and tool calls; the state
contributes the reasoning data and the order. Before using state, the adapter
checks that it still describes the message: the concatenated text must equal
`Message::text()` and the tool calls must match in order. If the check fails
(the text was truncated, a call was removed), the adapter logs at `debug` and
sends the turn the old way, without reasoning data.

## What the agent loop must respect

Current Claude models, and OpenAI models from GPT-6.2, bind reasoning to the
conversation that produced it: the system prompt, the tool set and every
earlier message. Replaying reasoning after any of those changed fails that
check. Anthropic may then reject the request with a 400
(`Invalid signature in thinking block ... bound to a different conversation`);
OpenAI silently drops the reasoning item.

Once the loop stores provider state, these operations invalidate it for every
later assistant message:

- pruning or rewriting an earlier tool result,
- editing the system prompt or the tool list mid-session,
- compaction that keeps recent turns verbatim after a summary.

Appending is always safe. Removing state from all messages is safe. For a loop
that edits history there are two options:

1. Call `strip_provider_state` on the messages that follow the edit (in
   practice: on the whole view, whenever the view was rewritten).
2. For Anthropic, set `ThinkingMismatch::DropBlock` on the provider or
   registry. The API then drops the blocks that fail the check and answers
   without them. This sends the `thinking-binding-controls-2026-08-01` beta
   header.

Sources:
[prefix checks](https://platform.claude.com/docs/en/build-with-claude/preserved-thinking/prefix-checks),
[keep the prefix unchanged](https://developers.openai.com/api/docs/guides/keep-prefix-unchanged).

## Not verified

- No live request was made; the wire shapes come from the documentation cited
  in the adapters.
- Tool-call arguments are re-serialized from `serde_json::Value`, which orders
  object keys alphabetically. Whether Anthropic's conversation check is
  sensitive to the key order of a `tool_use.input` that the model produced in
  another order is not documented. If it is, the fix is to keep the raw
  argument text (serde_json's `raw_value` or `preserve_order` feature, a
  workspace-wide choice).
- Whether Gemini accepts `thought: true` summary parts in a request is taken
  from the instruction to return the response's parts unchanged.

## The simpler mechanism, if the enum may change

The sink exists only because `StreamEvent` is closed. With one more variant the
state would travel in the stream like everything else:

```rust
pub enum StreamEvent {
    TextDelta(String),
    ReasoningDelta(String),
    ToolCall(ToolCall),
    Usage(Usage),
    /// Opaque continuation state for the assistant message of this turn.
    /// Emitted at most once, after `Usage` and before `Done`.
    ProviderState(serde_json::Value),
    Done(StopReason),
}
```

The consumer's match arm:

```rust
StreamEvent::ProviderState(state) => assistant.set_provider_state(state),
```

On the provider side the change is mechanical, because every adapter already
funnels its state through one call. Replace `sink.set(state)` with
`yield Ok(StreamEvent::ProviderState(state))` in the four places that call it
(`anthropic.rs`, `openai_responses.rs`, `gemini.rs`, `mock.rs`), then delete
`CompletionRequest::provider_state` and `ProviderStateSink`. Storage, replay
and the consistency check stay as they are.
