# harness-context

Context engineering for long-running Harness sessions: everything that decides
what the model sees when a session has read more than its context window can
hold.

A coding agent that works for hours makes hundreds of tool calls. Left alone,
the transcript overflows the window within the first hour and the run dies —
or worse, the provider silently truncates and the model forgets what the user
asked for. This crate keeps the prompt inside the window while preserving the
things that matter: the user's instructions, the decisions taken, the state of
the work, and the most recent steps verbatim.

It is a pure library over `harness_core::{Message, ToolCall, ToolSpec, Usage}`
and `harness_provider::ModelProvider`. It performs no I/O other than calling
the provider it is handed, and it never touches the network in tests.

## Strategy

Three layers, cheapest first. Each one is used only when the one before it is
not enough.

| Layer | What it does | Cost | Module |
| --- | --- | --- | --- |
| Measure | Estimate the prompt, calibrate against provider usage, compare with the budget | microseconds, every step | `tokens`, `budget` |
| Prune | Replace old tool output with one-line stubs; drop superseded and stale file reads | milliseconds, no model call | `prune` |
| Compact | Have the model summarise everything but the recent tail | one model call (or several for huge heads) | `compact` |

Two safety nets sit behind them: a deterministic model-free digest when the
summariser fails, and middle-out truncation of a recent tool result that is
too large for the window on its own.

### 1. Measuring

`estimate_text` makes one pass over the UTF-8 bytes and counts character-class
features — word pieces, digit groups, punctuation runs, indentation, CJK
characters — then weighs them with a table chosen by content kind (prose,
code, JSON, CJK). It does not allocate. `estimate_message`,
`estimate_messages` and `estimate_tools` add message framing, tool calls
(walking the JSON arguments without serialising them) and a fixed cost per
image.

No heuristic matches every tokeniser, so `TokenLedger` learns the ratio
between what the provider reported and what was estimated: clamped to
`0.5..=2.5` so one odd report cannot poison it, exponentially smoothed, and
ignoring requests too small to be meaningful. After a few requests the
calibrated estimate converges on what the active model actually reports. When
a provider rejects a request
as too large, `ContextManager::record_overflow` raises the ratio so the same
transcript is no longer believed to fit.

`ContextBudget` derives the *usable* prompt window (window − output
reservation − safety reserve) and three stages:

| Stage | Default | Meaning |
| --- | --- | --- |
| `should_prune` | 60% of usable | pruning is worth a cache rewrite |
| `should_compact` | 80% of usable | summarise before the next request |
| `must_compact` | 95% of usable | the next request is expected to fail |

### 2. Pruning tool results

Tool output dominates long sessions and goes stale quickly. `prune_tool_results`
rewrites only the *content* of tool-result messages:

```text
[tool output pruned: read_file src/main.rs — 1,234 lines; re-run the tool if needed]
```

* **Deduplication.** A read whose every file was later read again in full (or
  with identical arguments), or successfully edited, is replaced even inside
  the protected window — the later result or the edit made it redundant or
  wrong. A failed edit does not count.
* **Size pruning.** Results older than the protected recent window (default:
  the last 40k tokens of tool output) are replaced, largest first; with a
  token target the pass stops as soon as the target is met.

Never touched: the most recent turns (default 3; a turn is an assistant
message plus its tool results), error results since the last user message,
`todo_*` and `skill` results, results too small to matter, and anything that
is not a tool result.

### 3. Summarising compaction

`compact_messages` splits the transcript into

```text
[ system prefix ][ head: summarised ][ tail: kept verbatim ]
```

* **Cut point** (`choose_cut`). The tail grows backwards from the end one
  whole step at a time within a token budget (default 20k). A cut never lands
  between a tool call and its result, and the most recent step is always kept.
* **Structured summary.** The summariser is told it is the agent's memory, not
  a participant, and must fill eight sections: user goals and explicit
  instructions (quoted verbatim), key decisions, files read and modified (with
  why), commands run and results, errors and fixes, current state, pending
  tasks and next step, and things the user said NOT to do (verbatim, carried
  through every future summary). The session's file activity, recorded from
  tool calls, is attached as ground truth.
* **Anchored re-compaction.** When the head starts with an earlier summary,
  that summary is passed as `<previous_summary>` and *updated* with the newer
  messages. A summary is never summarised from scratch, so detail does not
  erode generation after generation.
* **Oversized heads.** If the rendered head does not fit the summariser's
  window it is split on step boundaries — deterministically, independent of
  what the model writes — and folded in sequentially: each call updates the
  running summary with the next chunk. Beyond `max_chunks` calls the oldest
  chunks enter through the digest below.
* **Fallback.** Any summariser failure other than cancellation produces a
  deterministic digest instead: the user's messages quoted verbatim, file
  activity, recent commands and their outcomes, recent errors, the latest todo
  list, the last assistant message, and any earlier summary carried forward. A
  provider outage degrades the summary; it never ends the run.
* **Cancellation** is honoured before the call and between stream events, and
  leaves the transcript untouched.

The summary is inserted as a user-role message wrapped in
`<context_summary generation="N">`, recognisable from its text alone so it
survives stores that drop metadata.

After compaction `ContextManager` also returns a `RestorationPlan`: the most
recently edited files that still exist, each with a token budget, for the loop
to re-read so the model sees current file content instead of a description.

## Using it

```rust,ignore
let mut context = ContextManager::with_budget(ContextBudget::new(window, max_output));

loop {
    context.set_tools(&tools);
    if context.status(&messages, &tools).should_prune {
        context.prune(&mut messages);
    }
    if context.status(&messages, &tools).should_compact {
        let report = context.compact(&mut messages, &*provider, &model, cancel.clone()).await?;
        // account report.summarizer_usage; re-read report.restoration.files
    }

    match provider.complete(request(&messages, &tools), cancel.clone()).await {
        Ok(response) => context.record_usage(response.usage, &messages, &tools),
        Err(error) if is_context_overflow(&error) && !retried => {
            context.record_overflow(&messages, &tools);
            context.compact(&mut messages, &*provider, &model, cancel.clone()).await?;
            retried = true; // retry the request once
        }
        Err(error) => return Err(error.into()),
    }
}
```

`ContextConfig::new(budget)` scales every default to the window, so a 32k
local model prunes and compacts as sensibly as a 1M one. All policy is plain
public fields on `ContextConfig`, `PruneConfig` and `CompactionConfig`.

## Invariants

These hold for every transformation in the crate and are enforced by tests
that run on hundreds of seeded random transcripts.

1. **Pairing.** `validate_transcript` passes after every transformation of a
   transcript that passed before: each assistant tool call is followed by
   exactly one tool message per call, in call order, with no orphans and no
   reused ids. Pruning and truncation guarantee this by never adding, removing
   or reordering messages; compaction by only cutting on step boundaries.
2. **Only tool results are rewritten in place.** Pruning and truncation change
   nothing but the content (and a `pruned` / `context_truncated` metadata
   note) of tool-result messages. Ids, roles, order, tool calls and every
   user, assistant and system message are byte-identical.
3. **Recent work is verbatim.** The most recent turns are never pruned, and
   the most recent step is never summarised.
4. **System messages are pinned.** Leading system messages are never
   summarised or moved.
5. **One summary.** A compacted transcript holds exactly one summary message,
   directly after the system prefix.
6. **Determinism.** Identical input and configuration produce identical
   pruning output, identical cut points, identical chunks and byte-identical
   summariser requests. (The summary message itself gets a fresh id and
   timestamp, and its text is whatever the model wrote.)
7. **Idempotence.** Pruning a pruned transcript changes nothing.
8. **Bounded work and memory.** Rendered messages, summariser replies, the
   fallback digest, stub text and the file tracker all have explicit caps.
9. **Failure never corrupts.** On any error, including cancellation,
   `ContextManager::compact` leaves the transcript and the manager untouched.

## Prompt-cache behaviour

Providers cache request prefixes; rewriting an early message makes every later
request pay again for everything after the first changed byte. So:

* Nothing is rewritten below the prune threshold. A session that never fills
  its window is append-only.
* A prune pass that would free less than `PruneConfig::min_savings_tokens`
  (default 20k, half the protected window) is abandoned as a whole, so passes
  are at least that much new tool output apart. `PruneReport::first_modified`
  says where the cached prefix ends.
* By default a pass clears everything eligible at once rather than a little
  each turn. Set `ContextConfig::prune_target_tokens` to trade that for
  keeping more old output.
* Compaction rewrites the head exactly once. Afterwards
  `[system][summary]` is a stable prefix until the next compaction.

## Benchmarks

`cargo bench -p harness-context` exercises the model-free paths on a valid
5,000-message (≈14 MB) transcript. Indicative numbers on an Apple-silicon
laptop:

| Benchmark | Time |
| --- | --- |
| `estimate_text`, 100 kB of code / prose | 117 µs / 77 µs (≈0.9–1.2 GiB/s) |
| `estimate_messages`, 5k messages | 18 ms |
| `prune_tool_results`, everything eligible | 24 ms |
| `prune_tool_results`, already pruned | 3 ms |
| `validate_transcript` / `choose_cut` | 0.13 ms / 0.07 ms |
| `FileTracker::from_messages` | 14 ms |

## Limits

* Estimates are heuristic and were tuned against published tokeniser
  densities, not measured against each provider's tokeniser. Before the ledger
  has seen a usage report they can be noticeably off for unusual content; the
  safety reserve and the overflow recovery path exist for that.
* The fallback digest records facts, not reasoning. It keeps a run alive; it
  does not replace a model summary.
* `ContextManager` state (calibration, compacted file history) lives in
  memory. A resumed session starts with a neutral ledger and the file history
  still visible in its transcript.
* The restoration plan is advice; the crate reads no files itself.
