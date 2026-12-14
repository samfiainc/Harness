# Architecture

## Design goals

Harness optimizes for coding throughput without hiding consequential actions. The durable, linear agent is the source of truth; concurrency, retrieval, and alternate interfaces are layers around it.

1. One canonical representation for messages, tool calls, results, and usage.
2. Append-only observable history with atomic snapshots for fast recovery.
3. Cancellation and output bounds at every external boundary.
4. No silent fuzzy edits or shell reinterpretation.
5. Deterministic offline tests for the full runtime, not only individual utilities.
6. Independent verification of work; an assistant's claim is not a test result.

## Execution flow

```text
CLI / future TUI / automation
            │
            ▼
          Agent ─────────────── broadcast Event stream
            │
      CompletionRequest
            │
            ▼
      ModelProvider ──────────── StreamEvent deltas
            │
            ▼
      assembled assistant message
            │
       tool calls?
            │
            ▼
      ToolRegistry ───────────── ToolResult
            │
            └──────── next completion

Every transition ──► append-only events.jsonl
                  └─► atomic session.json snapshot
```

A run has at most 32 model completions by default. Empty successful completions and streams without `Done` are protocol errors. Tool failures are returned to the model as correlated tool messages rather than crashing the run. Provider failures and cancellation produce a terminal durable event.

## Crates and dependency direction

```text
harness-core ◄── harness-provider ◄── harness-runtime ◄── harness
     ▲                ▲                    ▲
     └────────────────┴──── harness-tools ─┘
```

`harness-core` owns serializable domain types and has no async runtime. `harness-provider` translates vendor APIs into streaming events. `harness-tools` owns side effects. `harness-runtime` coordinates them and persists events. The CLI is a consumer, not a second implementation of the agent loop.

## Event model

`Event` contains a unique event ID, session ID, monotonically increasing per-session sequence, timestamp, optional run ID, and a tagged `EventKind`.

Important events include:

- `SessionCreated`
- `RunStarted`
- `Message`
- `TextDelta` and `ReasoningDelta`
- `ToolCallStarted` and `ToolCallFinished`
- `Error` and `Warning`
- `RunFinished`

The snapshot accelerates loading; the JSONL log provides audit and replay inputs. Events are appended before the updated snapshot is saved. Subscribers receive the event only after durable storage succeeds. A lagging display can fall behind, but it cannot change execution; users can inspect the durable log.

Exactly one `RunFinished` is the normal terminal contract. Storage failures are exceptional: if persistence itself fails, Harness cannot truthfully claim that a terminal event was durably recorded.

## Provider boundary

`ModelProvider::complete` accepts an owned `CompletionRequest` and a `CancellationToken`, then returns a stream of:

- text and reasoning deltas;
- complete validated tool calls;
- token usage;
- one stop reason.

Adapters assemble fragmented provider-specific tool arguments before emitting `ToolCall`. The runtime never executes partial JSON. The current OpenAI adapter waits for terminal usage chunks before emitting `Done`.

## Tool boundary

`Tool` exposes a JSON Schema specification and an async execution method. `ToolRegistry` supplies unknown-tool errors, timeout enforcement, cancellation, timing, and result normalization.

Current tools use direct executable invocation rather than an implicit shell. Output streams are drained concurrently while only bounded prefixes are retained. Text edits require exact matches and use a same-directory temporary file, `sync_all`, and atomic rename on supported platforms.

### Planned prepared-effect authorization

Before approval and OS sandboxing are added, tool execution will split into side-effect-free preparation and authorized execution. Preparation will resolve canonical paths, argv, environment changes, network destinations, and read/write effects. Policy will authorize that exact descriptor. Rewritten arguments must be prepared again.

## Session storage

Each session is stored under the configured data directory:

```text
sessions/<session UUID>/session.json
sessions/<session UUID>/events.jsonl
```

Snapshots are pretty JSON for inspection and migration. Event logs are newline-delimited JSON for append and streaming analysis. The store trait also has an in-memory implementation used by integration tests.

Future storage work includes per-session append serialization, schema versioning, hash-chained integrity, content-addressed large artifacts, recovery classification for interrupted tools, compaction views, and session fork/rewind.

## File checkpoints and rollback

When checkpointing is enabled, the run ID identifies a checkpoint under the Harness data directory. Immediately before the first `write_file` or `edit_file` mutation of a path, Harness records its original state. Existing bytes are stored in a BLAKE3-addressed blob; a missing-file record is enough to remove a newly created file during rollback. Repeated writes reuse the original preimage and update only the expected final state.

Every manifest update is atomic. If a process stops after writing a file but before recording its final state, rollback treats the changed file as a conflict rather than assuming it is safe to overwrite. Restore prevalidates every path, expected final hash, and original blob before applying changes. Later user edits require an explicit `--force`. The mechanism is intentionally independent of Git and also works in an uncommitted or non-Git workspace.

Checkpoints cover Harness file tools, not arbitrary writes made by child processes. Multi-file rollback can still be interrupted by an OS failure; it is not presented as a globally atomic filesystem transaction.

## Concurrency and cancellation

The initial loop intentionally serializes tool calls. This avoids conflicting mutations and preserves predictable event order. Read-only concurrency will be introduced only after tools declare their effects. Writing subagents will require isolated worktrees and explicit ownership.

Cancellation is structured as CLI → run → provider/tool. Process execution uses `kill_on_drop` and explicit cancellation cleanup. Future attempt IDs will fence late events from superseded model or tool attempts.

## Verification strategy

- Unit tests cover serialization, path traversal, symlink escapes, exact editing, output bounds, and SSE parsing.
- Integration tests run complete agent loops against scripted providers and real temporary workspaces.
- A local TCP SSE fixture verifies live HTTP protocol handling without external credentials.
- CLI smoke tests exercise JSON runs and session resume.
- CI requires formatting, warning-free Clippy, and all workspace tests.

Live model quality is a separate evaluation problem. Deterministic provider replay tests Harness correctness, not model intelligence.
