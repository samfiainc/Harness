# Architecture

## Design goals

Harness optimizes for coding throughput without hiding consequential actions. One durable, linear agent loop is the source of truth; concurrency, context management, extensions, and alternate interfaces are layers around it.

1. One canonical representation for messages, tool calls, results, and usage.
2. Append-only observable history with atomic snapshots for fast recovery.
3. Cancellation and output bounds at every external boundary.
4. Fail closed: when nobody can approve, when a sandbox cannot be set up, when a parser is unsure, the answer is "no".
5. Nothing a repository ships (settings, hooks, servers) widens what runs until the user trusts that repository.
6. Deterministic offline tests for the whole system, including the real binary.

## Crates and dependency direction

```text
                      harness  (CLI, chat, TUI host, serve)
        ┌───────────┬────┴──────┬───────────┬───────────┐
   harness-tui  harness-server  │      harness-ext   harness-mcp / harness-lsp
        └───────────┴──────► harness-runtime ◄──────────┘ (tools and hooks plug in)
                              │        │
                  harness-context    harness-tools ──► harness-sandbox
                              │        │
                         harness-provider
                              │
                         harness-core
```

- `harness-core` owns serializable domain types and has no async runtime, filesystem, or network code.
- `harness-provider` translates vendor APIs into one stream of events, and owns the provider registry, model catalog, retry, rate-limit tracking, and failover.
- `harness-tools` owns side effects on the workspace: the `Tool` trait, the registry, and every built-in tool.
- `harness-sandbox` wraps a command line in an OS sandbox. It has no dependency on the rest of the workspace.
- `harness-context` decides what fits in the model's context window.
- `harness-runtime` is the agent loop and everything that gates it: permissions, approvals, hooks, sub-agents, session stores.
- `harness-ext`, `harness-mcp`, `harness-lsp` are optional capabilities that plug into the runtime through tools and hooks.
- `harness-tui` and `harness-server` are frontends over the runtime's `Agent`.
- `harness` wires all of it together from flags and settings. It contains no second implementation of the loop.

## The run loop

```text
prompt ──► hooks.on_prompt ──► transcript (append-only)
                                    │
             ┌──────────────────────┘
             ▼
      model view = prune / compact(transcript)      ◄── context window budget
             │
             ▼
      ModelProvider.complete ── stream ──► text / reasoning deltas, tool calls, usage
             │
             ├─ no tool calls ─► queued steering? stop hook? ─► finish
             │
             ▼
      for each tool call, in order:
          hooks.before_tool ─► permissions ─► approval (if needed) ─► tool ─► hooks.after_tool
      (consecutive read-only calls that need no approval run concurrently)
             │
             └──────────► next step
```

Guarantees the loop maintains:

- **Exactly one result per tool call, in the model's order**, whatever happens: denial, hook block, unparseable arguments, cancellation mid-batch, or a crash (repaired on the next run). Providers reject transcripts that break this pairing, so a session is always resumable.
- **One terminal event per run.** A run ends in exactly one `RunFinished`, including on cancellation, provider failure, a blocked prompt, and stall detection.
- **A stable request prefix.** The system prompt is assembled once per run and the tool list does not change within a run, so provider prompt caches stay warm. Pruning and compaction rewrite the view rarely and deterministically.
- **Bounded progress.** `max_steps` bounds model turns; a run that repeats the identical tool calls is warned at the third repetition and stopped at the sixth; stop hooks can extend a run at most three times.

### Steering

Input typed while a run is in progress is queued and delivered at the next step boundary. A run does not finish while input is queued. The runtime and the server's `POST …/runs/{id}/steer` work this way. The terminal UI does not use it yet: a prompt typed during a run is held and started as the next run when the current one ends.

## Event model and storage

`Event` carries a unique ID, the session ID, a per-session sequence number, a timestamp, an optional run ID, and a tagged `EventKind` (`SessionCreated`, `RunStarted`, `Message`, `TextDelta`, `ReasoningDelta`, `ToolCallStarted`, `ToolCallFinished`, `ApprovalRequested`, `ApprovalResolved`, `Warning`, `Error`, `RunFinished`, …).

```text
<data dir>/sessions/<session id>/session.json    atomic snapshot (temp file, fsync, rename)
<data dir>/sessions/<session id>/events.jsonl    append-only log
```

An event is appended before the snapshot is rewritten, and subscribers see it only after it is stored. Stream deltas are *transient*: they are logged without an fsync and do not rewrite the snapshot, because the complete `Message` that follows supersedes them. This keeps per-token cost off the hot path without weakening the durability of anything that matters.

The log is hash-chained on demand: `harness verify` recomputes it, checks sequence, run lifecycle, and tool-call pairing, and compares the snapshot with the state the log implies. This detects corruption and inconsistent edits. It is not tamper-proofing: nothing is signed, so someone who rewrites both files consistently is not detected unless the hash was recorded elsewhere. `harness fork` copies a session under fresh IDs; `harness export` renders it with secrets redacted.

Sub-agent sessions are stored like any other, linked to their parent by `parent_id` in the snapshot.

## Context management

The stored transcript is complete and never rewritten. What is sent to the model is a *view* (`harness-runtime/src/context.rs`, `harness-context`):

1. **Prune.** Past a threshold, old, large, and superseded tool results in the view are replaced by one-line stubs. No model call is needed.
2. **Compact.** If the view is still too large, its head is summarised into a structured summary; recent turns are kept verbatim. The cut never separates a tool call from its result. An existing summary is updated rather than summarised again. If the summariser fails, a deterministic digest is used so a run is never bricked.
3. **Recover.** If the provider still rejects the prompt as too large, the runtime compacts and retries once.

A compaction is persisted by appending the summary to the transcript as a marker message that records where the verbatim tail begins. Rebuilding the view from a transcript therefore needs no other state, and a resumed session continues from its last compaction.

## Permissions and approvals

Tools are classified by effect (`ToolKind`: read, edit, execute, network, other). `Permissions::evaluate` is pure and deterministic:

1. an explicit **deny** rule wins;
2. **plan mode** is a hard read-only boundary that allow rules cannot widen (commands proven read-only still run);
3. an **ask** rule, then an **allow** rule, then approvals remembered for the session;
4. the **command classifier**: read-only commands are allowed, destructive ones ask;
5. the **mode** default for the tool's kind.

A decision to ask goes to an `ApprovalHandler`: the terminal prompt, the TUI dialog, or the server's approval gateway. With no handler the call is refused. Hooks run before this and can block, force a prompt, rewrite the arguments (permissions are then evaluated against the rewrite), or approve; a hook's approval never overrides a deny rule or plan mode. Several hook sets compose in the order they were added: each sees the arguments as rewritten by the ones before it, a block from any of them is final, and a request to ask survives another set's rewrite or approval.

Path rules compare normalised paths, so `./.env` and `src/../.env` are the same file as `.env`. Deny and ask rules keep matching when a command carries shell syntax (`… 2>&1`, `… | cat`); only *allow* rules refuse to cover chained commands.

## Tools

`Tool` exposes a JSON Schema and an async `execute`. `ToolRegistry` supplies unknown-tool errors, timeouts (which a tool may extend), cancellation, timing, and side-effect classification. See [TOOLS.md](TOOLS.md) for the reference.

- File tools resolve every path through `Workspace`, which rejects absolute paths, traversal, and symlink escapes, and write atomically with the original line endings, BOM, and permissions preserved.
- `edit_file` matches exactly first, then falls back through a ladder of *safe* normalisations that apply only when they yield a single candidate; a failed edit shows the closest region so the model can correct itself in one step.
- Process tools scrub credential-like variables from the environment, close stdin, keep the head and tail of long output, and kill the whole process group on timeout or cancellation.
- `web_fetch` refuses loopback, private, link-local, and metadata addresses, re-checked on every redirect.

### Checkpoints

Immediately before a run first changes a path, the original bytes are recorded under the run's checkpoint. Rollback validates every path and hash before applying anything and refuses to overwrite later edits without `--force`. Sub-agents record into their parent's checkpoint. Checkpoints cover the file tools, not arbitrary writes made by child processes.

## Sandbox

`harness-sandbox` turns a policy (mode, writable roots, denied paths, network, `.git` protection, temp-dir handling) into a wrapped command line: a generated Seatbelt profile run by `sandbox-exec` on macOS, a `bwrap` invocation on Linux. Backend selection fails closed. When the shell is sandboxed the direct-argv `run_command` tool is not offered, since it would bypass the shell's confinement. The harness's own file tools, git tools, and `web_fetch` are not sandboxed; they are confined by `Workspace` and their own checks.

## Trust

Files in a repository are written by whoever wrote the code. A project's settings may always restrict the agent. They may loosen permissions, turn off or loosen the sandbox, run hooks, define language servers, or start MCP servers only when the user has listed the project in `trusted_projects` in their own settings, or (for one MCP server) approved its fingerprint with `harness mcp trust`. Fingerprints change when the definition changes, so an edited server or hooks file needs approving again.

## Cancellation

Cancellation flows frontend → run → provider request, tool, approval prompt, hook, summariser. A cancelled run still records a result for every outstanding tool call and a terminal event before returning. A second interrupt in the CLI abandons the graceful shutdown.

## Verification strategy

- Unit tests for every crate; property-style tests for transcript invariants and stream parsing.
- Runtime integration tests against scripted providers and real temporary workspaces, including storage failure injection.
- End-to-end tests of the real binary with a scripted model (`HARNESS_MOCK_SCRIPT`).
- Real-process tests for hooks, MCP stdio servers, background processes, and the Seatbelt sandbox.
- Mock HTTP servers for provider, MCP, and server API protocol handling.

Deterministic replay tests Harness's correctness, not model quality; that is what the `harness-eval*` crates are for.
