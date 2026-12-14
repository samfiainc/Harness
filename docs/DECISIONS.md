# Architecture Decisions

- **Status:** Accepted design direction for future implementation, except where an item is explicitly marked as a current invariant or open question.
- **Date:** 2026-12-13
- **Evidence:** [Research](RESEARCH.md)
- **Canonical current design:** [Architecture](ARCHITECTURE.md)

This document turns comparative research into implementation constraints. “Accepted” means that future work should follow the decision or explicitly supersede it; it does **not** mean the capability exists today. [ROADMAP.md](ROADMAP.md) remains the sequencing overview. Current source and tests remain authoritative for implemented behavior.

## 1. Preserved invariants

The following decisions are already embodied in code and must survive future refactors:

1. **One canonical domain model.** `harness-core` owns serializable messages, calls, results, usage, sessions, and events. Provider wire types do not enter it.
2. **One canonical agent loop.** CLI, future TUI, automation, and subagents use the runtime rather than implementing separate orchestration semantics.
3. **Durable before visible.** An event is appended and the updated snapshot saved before subscribers receive that event.
4. **Monotonic session history.** Event IDs are unique and event sequences increase within a session. A normal run has exactly one durable `RunFinished`; persistence failure prevents a truthful durability claim.
5. **Complete calls only.** Provider adapters assemble fragmented arguments and validate complete JSON before emitting a tool call. The runtime never executes partial JSON.
6. **Bounded external work.** Model steps, tool time, cancellation, and retained output have explicit bounds.
7. **Serialized mutations by default.** Tool calls execute serially until effect declarations and scheduling prove concurrency safe.
8. **Exact edits and direct argv.** No silent fuzzy edit fallback and no implicit shell reinterpretation.
9. **Failures are correlated data.** Tool errors return to the model as correlated tool messages; provider and cancellation outcomes produce terminal run events when storage remains available.
10. **Independent verification.** Generated summaries and benchmark scores do not replace tests, review, or complete artifacts.

The new repository-map and native Anthropic implementations do not change these invariants. Unchecked roadmap boxes are not evidence that those implementations are absent.

## 2. Decisions

### D01 — Use one pure reducer for live state, recovery, and replay

**Decision.** Extract session transition logic from `Agent::emit` into a deterministic reducer conceptually equivalent to:

```text
reduce(session, event) -> Result<session, ReplayError>
```

Live execution, snapshot reconstruction, crash recovery, transcript replay, and tests must use that reducer. Persistence remains an orchestration concern around it. A replay cursor identifies the last applied session sequence; snapshots accelerate replay but do not replace the log.

**Rules**

- The reducer consumes recorded IDs, timestamps, sequences, run IDs, messages, and usage. It does not generate new ones.
- It performs no provider calls, tool execution, filesystem writes, network access, subscriptions, logging side effects, or wall-clock reads.
- It rejects duplicate, missing, regressing, or session-mismatched sequences according to an explicit recovery policy rather than silently reordering events.
- Display deltas do not duplicate assembled assistant messages in model history.
- Recovery can start from a snapshot only after validating its schema and sequence relationship to the log.
- Transcript replay is side-effect-free. A future “verifier replay” that executes tests is a distinct, explicitly authorized operation in an isolated environment.

**Rationale.** JSONL persistence alone does not provide deterministic recovery. Pi's versioned session entries, Codex's thread/turn/item lifecycle, and SWE-agent's trajectories demonstrate the value of explicit state and provenance. A single reducer prevents live and replay semantics from drifting apart.

**Consequences.** `Agent::emit` becomes a pipeline of event construction, append, pure reduction, snapshot save, and publication. Recovery must account for a snapshot older than the last appended event. Branching and compaction use the same projection rules rather than introducing a second state machine.

**Verification**

- Apply identical event fixtures live and through replay; compare snapshots and model-visible messages.
- Recover from a stale snapshot with later log entries and confirm exact state and next sequence.
- Assert that replay never invokes mock providers, tools, clocks, ID generators, or subscribers.
- Cover malformed JSON, unsupported versions, corruption, duplicate events, gaps, and conflicting session IDs.

### D02 — Make provider adapters prove terminal completion

**Decision.** `StreamEvent::Done` means that the adapter observed a protocol-appropriate terminal outcome, not merely that the HTTP body closed. EOF before the required terminal signal is an interrupted/protocol error. Protocol failure and incomplete output must not be converted into successful `EndTurn`.

For Anthropic Messages, `message_stop` is required after the expected lifecycle; EOF without it is an error. For a future OpenAI Responses adapter, `response.completed`, `response.incomplete`, `response.failed`, and `error` require distinct handling. The existing Chat Completions adapter retains its protocol-specific `[DONE]` and finish-reason handling; this decision does not pretend it is a Responses adapter.

**Rules**

- Deltas remain provisional. A completed content block or text part is not necessarily a completed response.
- Unknown additive provider event types may be ignored; missing required start/stop/terminal events may not.
- Provider usage is merged according to its semantics. Cumulative Anthropic values replace prior values rather than accumulating them again.
- A retry receives a new attempt ID under the same run identity and occurs only at a model boundary after error classification.
- Partial assistant output is marked incomplete in diagnostics/artifacts and is not silently presented as a finished assistant message.
- No automatic retry repeats a non-idempotent tool. No silent provider/model failover occurs across a tool side effect.

**Rationale.** OpenAI explicitly warns that an iterator can end without completion, and Anthropic defines a terminal `message_stop`. The current Anthropic adapter emits `Done` after either `message_stop` or EOF, so the runtime-level `Done` check is necessary but insufficient.

**Consequences.** Adapter state machines own terminal validation and map precise failures to provider-neutral diagnostics. The neutral stream contract may gain an explicit incomplete outcome if `ProviderError` and `StopReason::MaxTokens` cannot represent a provider's incomplete details without information loss; that type change requires fixtures for both providers.

**Verification**

- Omit `message_stop` after valid Anthropic content and assert an error, not `Done`.
- For Responses fixtures, cover completed, incomplete, failed, error, and EOF without any terminal response event.
- Split SSE and UTF-8 arbitrarily, interleave indexed calls, deliver usage late, and inject errors after partial output.
- Assert that malformed or incomplete tool JSON never reaches the registry and that cancellation wins deterministically.

### D03 — Authorize exact prepared effects before execution

**Decision.** Introduce a side-effect-free preparation stage between a complete tool call and authorized execution. Policy and approvals bind to the prepared effect and attempt identity, not to the raw model text or a mutable tool-call structure.

A prepared descriptor includes, as applicable:

- canonical target paths and read/write/create/delete effects;
- executable identity, exact argv, working directory, and environment additions/removals;
- network destinations and requested operations;
- tool/schema/configuration identity and security-relevant fingerprints;
- session, run, tool-call, and attempt IDs.

Secret values are not copied into audit events. Record secret names/references and redacted descriptors instead.

**Required pipeline**

```text
ToolCallStarted
      │
      ▼
prepare without side effects ───► ToolPrepared(descriptor)
      │
      ▼
policy decision ────────────────► PolicyDecided(decision, fingerprint)
      │
      ├─ deny ───────────────────► ToolCallFinished(denied; no execution)
      ├─ ask ────────────────────► ApprovalRequested/Resolved
      └─ allow ──────────────────► authorized execution ─► ToolCallFinished
```

Any argument, path, environment, destination, configuration, or attempt change requires preparation and authorization again. Approval is not transferable to a different descriptor. Cancellation and timeout can terminate a wait or execution without losing the durable outcome.

**Policy semantics**

- Managed policy overrides project policy, which overrides user policy for the same decision domain.
- Explicit deny cannot be weakened by a broader allow or approval rule at a lower-precedence layer.
- Matching and precedence are defined by executable examples covering broad/narrow rules and conflicting layers.
- Side-effecting operations without an applicable allow must be denied or require approval; they must not become allowed because matching failed.
- Policy denial is returned as a structured tool result and audit event, not hidden as a generic process failure.

The interactive/non-interactive default policy is an open product choice in section 4. It must be resolved before enforcement defaults are advertised.

**Rationale.** Factory, OpenCode, Codex, and Claude Code all separate concrete actions from policy decisions. Their different rule syntax and precedence show why Harness must define and test its own semantics.

**Verification**

- Prove denied and cancelled calls cause no filesystem, process, or network effect.
- Mutate each prepared field after approval and prove reauthorization is required.
- Test symlink/traversal resolution, executable/argv boundaries, environment changes, network destinations, and configuration precedence.
- Verify audit correlation across preparation, decision, approval, execution, and result without logging secret values.

### D04 — Enforce sandboxing at the OS boundary and fail closed when requested

**Decision.** Policy is not a sandbox. When Harness advertises sandboxed process execution, the operating system must enforce the declared filesystem, process, and network boundaries for the command and its descendants. Unsupported or failed sandbox construction fails closed if sandboxing was requested; it never silently falls back to unrestricted execution.

An explicitly selected unsandboxed mode may exist for compatibility or controlled environments, but it must be visible in configuration, events, and UI and must not be called sandboxed.

**Boundary requirements**

- Built-in file operations and spawned commands have clearly documented, consistent capability semantics.
- Writable roots are canonicalized; protected metadata and symlink behavior are specified.
- Network enablement and destination filtering are separate decisions. A domain rule does not itself grant network access.
- MCP, web, browser, and other non-process connections are identified as separate trust surfaces rather than assumed to inherit a command proxy.
- Worktrees isolate Git working state only. Containers may supply an outer boundary only when their actual privileges and mounted credentials are documented.
- Sandbox status and degradation are durable run facts.

**Rationale.** Factory and Codex both combine native OS enforcement with independent approval controls. Harness currently has workspace confinement for built-in file tools but no general OS sandbox for spawned processes.

**Verification**

- Run allowed and denied filesystem/network cases on every supported OS and record the enforcement mechanism.
- Test descendants, shell-launched grandchildren, symlink escapes, protected paths, loopback/private destinations where network filtering exists, and cancellation cleanup.
- Simulate missing kernel support, helper failure, and configuration errors; requested sandbox execution must not start.

### D05 — Implement compaction as a versioned derived context view

**Decision.** Compaction changes the model-visible context view, not the immutable audit history. Store a compaction artifact/event that references source event sequence ranges, the resulting summary/artifact, model and prompt/configuration provenance, schema version, and any parent compaction. Reconstruct later completion requests through a deterministic context-view builder.

**Rules**

- Never delete or rewrite original events to compact a session.
- Do not disguise generated summaries as original user or assistant statements.
- Preserve tool-call/result pairing and required provider invariants in every reconstructed view.
- Replay uses stored summary artifacts; it does not regenerate them and hope for identical output.
- Large outputs move to content-addressed artifacts with hashes, size limits, retention rules, and redaction metadata.
- Session fork/rewind selects an explicit parent sequence and receives a new session identity. It does not mutate the source branch.

**Rationale.** Pi persists compaction and branch summaries, while SWE-agent records the exact model query. Harness needs both audit stability and an inspectable model-input view.

**Consequences.** Compaction generation may call a model, but applying a stored compaction must be deterministic. The completion-request builder becomes a separate testable component. Fork/rewind remains deferred until parent/branch semantics are implemented; a linear log with compaction is the first slice.

**Verification**

- Rebuild byte-equivalent canonical requests from the same events and stored artifacts.
- Cover tool calls at compaction boundaries, multiple compactions, large artifacts, redaction, and unsupported schema versions.
- Verify source events and their hashes remain unchanged and fork operations cannot modify the parent session.

### D06 — Start orchestration with one fresh-context, read-only child task

**Decision.** Implement a complete single-child read-only research/reviewer path before a general DAG scheduler or parallel writers. A child is another runtime session with a fresh model context and restricted capabilities, not an in-process callback sharing the parent's mutable `Session`.

**Child contract**

- Explicit task prompt and selected context inputs; no implicit inheritance of the parent's full transcript or credentials.
- Independent session ID plus parent session, task, run, and attempt correlation IDs.
- Restricted tool registry and policy profile; read-only is enforced by capabilities, not only by the child prompt.
- Bounds on depth, fan-out, model steps, elapsed time, tokens/cost where measurable, and result/artifact size.
- Cancellation and failure propagation with durable terminal status.
- Typed result containing summary, findings, confidence/limitations where appropriate, and artifact references. The full child transcript stays in its own session unless explicitly requested.
- Parent remains integration owner and independently verifies consequential claims.

**Later writer rule.** A writing child requires an isolated worktree, declared ownership, patch/diff handoff, and explicit integration by the parent. Unstructured writers sharing one checkout remain rejected.

**Rationale.** Factory, Claude Code, and OpenCode demonstrate fresh-context specialists. Their value comes from context and capability isolation, not from multiplying loops. A narrow slice exercises identity, persistence, policy, cancellation, and result schemas before scheduling complexity is added.

**Verification**

- Run one child end to end and prove the parent receives only the typed handoff by default.
- Assert tool denial, depth/fan-out/step/time/output limits, cancellation, child failure, and parent restart behavior.
- Prove a read-only child cannot invoke write/process/network capabilities omitted by its profile.
- For future writers, test conflicting ownership, isolated diffs, integration failure, and cleanup without losing audit data.

### D07 — Do not introduce arbitrary in-process plugins; govern hooks as privileged tools

**Decision.** Harness will not add a general native in-process plugin ABI as its primary extension mechanism. Core customization should use typed Rust traits at build time, configuration, MCP behind a security boundary, or a future versioned external protocol.

If lifecycle hooks are added, they are privileged tool executions with versioned input/output schemas, explicit trust, environment scrubbing, timeout, cancellation, bounded output, and durable outcomes. Blocking policy hooks fail closed when their decision is required; purely observational hooks may have separately configured failure behavior. Hooks cannot silently mutate an authorized descriptor.

**Rationale.** Pi explicitly warns that in-process extensions share OS permissions and can inspect credentials and history. Factory and Claude Code hooks are deterministic but still execute local shell commands. The convenience of either model does not remove its trust cost.

**Consequences.** No dynamic plugin bus is needed for the current roadmap. Hook policy must distinguish validation, mutation, context injection, and notification rather than giving every hook unrestricted control.

**Verification**

- Test malicious/malformed hook output, timeout, cancellation, secret scrubbing, output bounds, and required-hook failure.
- Prove a hook cannot change a prepared effect without re-preparation and reauthorization.
- Record hook identity/version and outcome without treating hook success as task correctness.

### D08 — Keep concurrency effect-aware and deterministic at the boundary

**Decision.** Read-only parallelism is permitted only after tools declare their effects and the scheduler can bound resources. Results must be correlated by call ID and persisted in a deterministic commit order even if completion order differs. Writing tools remain serialized unless ownership is disjoint and explicitly checked.

Attempt IDs fence late provider/tool events from cancelled or superseded attempts. Per-session append serialization is required before multiple producers can write the same log.

**Rationale.** The existing serial loop is a correctness feature. Fresh-context and worktree mechanisms reduce the need for shared mutable concurrency; they do not justify an unbounded scheduler.

**Verification**

- Race read-only tasks with shuffled completion order and compare committed event sequences across runs.
- Reject overlapping write ownership and stale attempt events.
- Test broadcast lag without confusing display backpressure with durable persistence.
- Exercise cancellation while tasks are queued, running, and committing results.

### D09 — Keep exact edits and on-demand structural context as defaults

**Decision.** Exact-match editing remains the default mutation contract. Alternative model-facing edit formats may be evaluated behind provider/model adapters, but no fuzzy fallback may silently select a different target. A whole-file or two-model editor mode is opt-in and records its additional request provenance.

The repository map remains an on-demand, bounded tool. Ranking, dependency graphs, caching, and automatic injection are later optimizations contingent on measured task success, latency, and token use. Cache invalidation must account for file content and parser/schema versions.

**Rationale.** Aider demonstrates that edit syntax affects model reliability and that repository maps can provide compact structural context. Harness already implements the conservative versions of both ideas; adding complexity without paired evaluation would weaken diagnosability.

**Verification**

- Maintain adversarial tests for ambiguous matches, missing text, Unicode, line endings, symlinks, and atomic replacement.
- Compare edit formats by model using the same tasks and independently checked outcomes.
- Measure repository-map token size, truncation, query relevance, stale-cache behavior, and end-to-end task success before automatic injection.

### D10 — Version external contracts and keep transports subordinate to the runtime

**Decision.** The canonical runtime API remains the source of behavior. Any external RPC/server protocol maps to it and supports request correlation, server-initiated approval questions, notifications, explicit terminal statuses, initialization, and capability negotiation. Schemas are generated from versioned types for the running Harness version.

Start with the transport required by a concrete client, likely local stdio/newline-delimited JSON for automation. Do not expose a non-loopback listener without authentication, TLS or an equivalent protected channel, origin/listener protections, and secret-safe configuration.

**Compatibility rules**

- Prefer additive optional fields and explicit capability negotiation.
- Add a schema/document version before a breaking persisted or wire-format change; provide migration or a clear unsupported-version error.
- Unknown provider events may be tolerated at the adapter boundary. Unknown persisted domain events fail replay explicitly unless a versioned migration defines them.
- Durable cursors and request IDs are not interchangeable with broadcast-channel positions.
- Redaction applies to events, artifacts, errors, logs, and exported schemas/examples where sensitive values could appear.

**Rationale.** Factory and Codex show the need for bidirectional, schema-driven clients; Pi and OpenCode show the embedding value of a stable session/API boundary. Harness should adopt those semantics without copying their full API surface.

**Verification**

- Generate schemas and run compatibility fixtures against prior supported versions.
- Test duplicate/unknown requests, initialization order, disconnects, replay cursors, terminal statuses, and slow consumers.
- Test unauthenticated/non-TLS rejection for remote listeners and redaction of prompts, tool data, credentials, and errors according to policy.

### D11 — Treat telemetry and evaluation as evidence systems, not summaries

**Decision.** Each model step must be reconstructible from a canonical completion-request artifact or an equivalent versioned reference. Each run records an effective configuration manifest containing model/provider identity, runtime limits, tool schemas, policy/sandbox profile, repository/context inputs, code version, and artifact hashes/references, with secrets removed.

Telemetry is structured and redacted by default. Generation and evaluation remain separate operations. Independent verification records its own commands, environment, outputs, and verdict; it does not reuse the agent's claim as evidence.

**Rationale.** SWE-agent stores exact queries, per-instance configuration, trajectories, and predictions separately from evaluation. Codex separates machine-readable events and run configuration and makes telemetry optional. These mechanisms support diagnosis without equating a plausible final response with correctness.

**Verification**

- Reconstruct what the model saw at each step without exposing credentials.
- Validate complete manifests and artifacts for success, failure, cancellation, incomplete streams, and step-limit exits.
- Run generation and verification with separately configured privileges and compare independent verdicts.
- Measure latency, usage/cost where available, retries, denials, truncation, and artifact size without logging secrets.

## 3. Implementation order and vertical slices

Architectural dependencies favor the following order. Each slice must reach its evidence gate before the next builds on it; placeholder interfaces with no end-to-end behavior do not count.

| Slice | Deliverable | Depends on | Explicitly excluded from that slice |
| --- | --- | --- | --- |
| A. Stream correctness | Protocol-terminal validation, interrupted-stream fixtures, precise attempt diagnostics | Current providers | Automatic non-idempotent retries, Responses migration |
| B. Replayable kernel | Pure reducer, stale-snapshot recovery, side-effect-free replay | Current event model | Compaction, branching, verifier execution |
| C. Prepared effects | Preparation, policy decisions, approval protocol, exact audit binding | D01 for correlated recovery; D02 for attempt boundaries | Claiming an OS sandbox, broad plugin system |
| D. OS sandbox | Real per-platform enforcement and failure tests | D03 | Treating worktrees/containers as automatic proof |
| E. Compaction | Stored artifacts and deterministic context reconstruction | D01 | Session tree UI, destructive log rewriting |
| F. Read-only child | One bounded fresh-context task with typed handoff | D01, D03; D04 when child process execution is allowed | DAG scheduler, parallel shared-checkout writers |
| G. Controlled concurrency | Read-only scheduling, per-session append serialization, deterministic commits | D03, D06 | Unbounded fan-out, implicit write parallelism |
| H. Connected clients/evaluations | Versioned protocol and complete evidence manifests as concrete clients require them | Relevant preceding boundaries | Unauthenticated remote control, generated-summary verdicts |

This order does not prohibit small independent fixes. It prohibits advertising a higher-level capability while its required safety or recovery boundary is absent.

## 4. Open questions

These choices are deliberately **not** made yet:

1. **Default user-facing permission modes.** What should interactive and non-interactive runs allow, ask, or deny out of the box? D03 fixes internal fail-closed semantics, not the product preset.
2. **Sandbox implementation per platform.** Which native mechanisms and helper dependencies are supportable, and how are containers handled when nested sandboxing is unavailable?
3. **Storage durability strength.** Are directory fsync, hash chaining, atomic multi-file transactions, or a different store needed for the promised crash and tamper-evidence model? Atomic rename alone is not a complete answer.
4. **Compaction quality and trust.** Which summaries are model-generated, deterministic extracts, or hybrids, and how are omission errors evaluated?
5. **External transport.** Which concrete client justifies stdio RPC, HTTP/SSE, WebSocket, or another protocol, and what cursor/backpressure guarantees does it require?
6. **MCP admission.** How are server trust, schema changes, tool annotations, credentials, and remote prompt-injection risks reviewed and fingerprinted?
7. **Incomplete provider output.** Which incomplete details belong in neutral `StopReason`, `ProviderError`, or a new terminal type without leaking vendor types into `harness-core`?
8. **Session branching.** Are parent links stored per event as in a tree, as fork markers in linear logs, or through another representation? D01/D05 do not preempt this storage choice.

An open question is resolved by a small design update with source evidence and verification criteria, not by allowing an implementation to choose accidentally.

## 5. Rejected shortcuts

- **Provider-specific domain events or tool types in `harness-core`.** Translation stays in adapters.
- **A second agent loop in a CLI, UI, server, or subagent.** All surfaces use the canonical runtime.
- **Treating EOF, text-part completion, or an empty response as successful completion.**
- **Treating an allowlist, approval, path check, worktree, or fresh context as an OS sandbox.**
- **Authorizing raw arguments and executing different prepared arguments later.**
- **Silently falling back to unsandboxed execution when sandbox setup fails.**
- **Rewriting the audit log during compaction or presenting generated summaries as original history.**
- **Regenerating summaries during replay.** Replay consumes stored artifacts.
- **Automatically repeating non-idempotent tools after timeout, disconnect, or crash.**
- **Arbitrary in-process plugins as the default extension boundary.**
- **A general DAG or swarm before one bounded child task works end to end.**
- **Parallel writes in one checkout without disjoint ownership and one integration owner.**
- **Unauthenticated remote control because the local stdio protocol had no authentication requirement.**
- **Benchmark scores, clean final text, or an agent's own summary as proof of correctness.**

## 6. Change-control checklist

Every implementation derived from these decisions must update the relevant current-state documentation and include its evidence gate. At minimum:

```sh
cargo fmt --all
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace --all-targets
```

Additional required tests follow the touched boundary:

- **Provider:** fragmented streams, missing terminal events, error mapping, usage, cancellation, and local HTTP fixtures.
- **Runtime/storage:** durable ordering, pure replay, stale snapshots, corruption/version handling, cancellation, and failure paths.
- **Tools/policy/sandbox:** no-effect denial, adversarial paths/argv/network cases, exact authorization binding, timeout, output bounds, and descendant cleanup.
- **Subagents/concurrency:** capability restrictions, budgets, stale-attempt fencing, deterministic commit order, and parent/child recovery.
- **Protocols/artifacts:** schema compatibility, request/cursor identity, redaction, disconnect behavior, and complete attempt manifests.

Documentation must continue to distinguish implemented invariants, accepted future design, and open questions. A roadmap checkbox or a proposed event type is never sufficient evidence that a capability exists.
