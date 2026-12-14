# Architecture Research

- **Status:** Comparative research for future Harness design; not a description of completed features.
- **Date:** 2026-12-13
- **Companion documents:** [Architecture](ARCHITECTURE.md), [Roadmap](ROADMAP.md), [Decisions](DECISIONS.md)

## Purpose and method

This document compares Factory, Pi, OpenCode, Codex, Claude Code, Aider, SWE-agent, and the OpenAI and Anthropic streaming APIs. The goal is not to reproduce another product's feature list. It is to identify mechanisms that strengthen Harness's existing goals: a durable agent loop, explicit side effects, provider neutrality, bounded execution, and independently verifiable results.

The evidence is limited to current Harness source and documentation and to the official product documentation and repositories linked below. No comparative benchmark was run. Statements about other products describe their documented designs, not a security audit or a measurement of implementation quality. Recommendations are inferences for Harness and are labelled as such.

## Harness baseline

[ARCHITECTURE.md](ARCHITECTURE.md) is the canonical architectural description. Current source establishes the following baseline:

| Area | Implemented invariant or capability | Relevant source |
| --- | --- | --- |
| Domain model | Provider-neutral messages, tool calls, results, usage, and session events live in `harness-core`. | `crates/harness-core`, `crates/harness-provider/src/types.rs` |
| Runtime | One sequential loop assembles a complete assistant message before executing tool calls serially. Empty successful completions are rejected. | `crates/harness-runtime/src/agent.rs` |
| Persistence | Every event is appended to JSONL before the atomic snapshot is saved; subscribers receive the event only after both succeed. | `crates/harness-runtime/src/agent.rs`, `crates/harness-runtime/src/file_store.rs` |
| Recovery | Snapshots and event logs can be loaded and sessions can be resumed. A general event-to-state replay/recovery reducer is not yet exposed. | `crates/harness-runtime/src/file_store.rs` |
| OpenAI streaming | The adapter targets Chat Completions SSE, assembles indexed tool-call fragments, waits for terminal usage, and emits complete tool calls. | `crates/harness-provider/src/openai.rs` |
| Anthropic streaming | The adapter targets Messages SSE, assembles indexed content blocks and partial JSON, merges cumulative usage, and ignores unknown event types. | `crates/harness-provider/src/anthropic.rs` |
| Tools | Direct executable invocation, workspace confinement for built-in file operations, bounded output, timeout, cancellation, and normalized results are implemented. | `crates/harness-tools/src/registry.rs` and tool implementations |
| Editing | Exact-match edits and atomic replacement avoid silent fuzzy matching. | `crates/harness-tools` |
| Repository context | An on-demand Tree-sitter repository map covers Rust, Python, JavaScript, TypeScript, and TSX with file, symbol, depth, and output bounds. | `crates/harness-tools/src/repo_map.rs` |

The roadmap's unchecked Anthropic and repository-map items are stale relative to current source; this research uses source as the current-state authority.

The following are **not** current capabilities: prepared-effect authorization, interactive approvals, an OS security sandbox, automatic retries, compaction, replay-based recovery, session branching, subagents, parallel writers, a general hook/plugin system, or MCP. `WaitingForApproval` is a domain state, not evidence of an implemented approval workflow. Workspace path checks are useful confinement for built-in file tools, but they are not kernel enforcement for spawned processes.

## Executive findings

| Priority | Finding | Principal evidence | Harness implication |
| --- | --- | --- | --- |
| P0 | Policy and sandboxing answer different questions. | Factory, Codex, Claude Code | Authorize a prepared effect before execution; separately enforce filesystem, process, and network limits at the OS boundary. |
| P0 | A durable log becomes a recovery mechanism only through a deterministic projection. | Pi, Codex, SWE-agent | Extract a pure session reducer, then recover/replay without calling providers or tools. |
| P0 | End-of-stream is not proof of successful completion. | OpenAI and Anthropic streaming documentation | Validate protocol-specific terminal events in adapters and preserve incomplete/failed outcomes. |
| P1 | Long-running work needs derived context, not destructive history truncation. | Pi, SWE-agent | Store compaction artifacts and provenance in the log; reconstruct model context as a versioned view. |
| P1 | Fresh-context specialists are more useful than an early general agent swarm. | Factory, Claude Code, OpenCode | Start with one bounded, read-only child task; add isolated writers only with worktrees and one integration owner. |
| P1 | Extension mechanisms expand the trusted computing base. | Pi, Factory, Claude Code | Prefer typed capabilities and separate processes over arbitrary in-process plugins; run hooks through the same policy and resource boundaries as tools. |
| P2 | Small exact tools and compact structural context are durable primitives. | Aider, Pi | Keep exact edits and the on-demand repository map; add ranking or automatic context only after measuring its value. |
| P2 | Automation requires explicit schemas, identities, terminal states, and artifacts. | Codex, Factory, SWE-agent | Version external contracts and record complete attempt manifests; do not infer correctness from a final summary. |

Priority indicates architectural dependency, not a release commitment. In particular, policy, recovery, and terminal-stream correctness should precede orchestration features that multiply their failure modes.

## Product findings

### Factory: isolate work and enforce effects at more than one layer

Factory documents command permission rules based on ordered command prefixes, with allow, approval, and block decisions and examples that test matching behavior.[F1] Its sandbox is a separate kernel-enforced boundary: Seatbelt on macOS, bubblewrap plus seccomp on Linux, and a filtering proxy for outbound traffic.[F2] Factory worktrees isolate concurrent working directories, but that isolation concerns Git state rather than OS privileges.[F5]

Factory hooks run deterministic shell commands at lifecycle points. Its documentation explicitly warns that hooks inherit the local environment and credentials.[F3] Custom droids run through a task mechanism in fresh context windows with their own prompts, models, and tool policies.[F4] The stream JSON-RPC reference also demonstrates the value of a versioned, schema-driven bidirectional protocol rather than an informal stream of display strings.[F6]

**Lessons for Harness**

- Continue the planned prepared-effect design: policy must inspect the exact canonical paths, argv, environment changes, network destinations, and read/write effects that will be authorized. Reprepare after any rewrite.
- Test policy examples as executable cases. A rule engine without precedence and adversarial matching tests is not an authorization boundary.
- Never present a worktree, path check, approval rule, or command allowlist as a substitute for an OS sandbox.
- Treat hooks and custom agents as privileged configuration. Their definitions, policy fingerprints, and outcomes need audit records.
- A fresh child context should return a bounded, typed result; it should not silently copy the child's full search and command output into the parent.

### Pi: keep the core small, but price extensibility honestly

Pi describes itself as a minimal extensible harness and deliberately leaves features such as subagents and plan mode to extensions.[P1] Its SDK exposes an owned `AgentSession` containing conversation, model, tools, queued messages, compaction, and extension runtime state.[P6] This is a useful embedding boundary: clients drive one session rather than reimplementing an agent loop.

Pi sessions are JSONL trees connected by `id` and `parentId`, with format versions and migration from an earlier linear representation.[P2][P3] Compaction and branch summaries are persisted entries rather than undocumented UI-only transformations.[P4] Pi also makes the extension trade-off explicit: TypeScript extensions run in-process with the same OS permissions and can inspect prompts, tools, files, credentials, and history.[P5]

**Lessons for Harness**

- Keep providers, storage, tools, and interfaces behind small traits and serializable domain types. Do not import another product's large control-plane API into the core.
- Persist context transformations as first-class data. A summary that cannot be located in the event history cannot be audited or reproduced.
- Branching is a storage and identity model, not merely a UI action. Defer it until parent links, active-branch selection, and snapshot semantics are specified.
- Do not add arbitrary in-process native plugins as an easy extension shortcut. They would bypass crate boundaries and complicate cancellation, policy, and replay.
- Pi's minimal core reinforces Harness's existing choice to make the CLI a consumer of the runtime, not a second orchestration implementation.

### OpenCode: explicit policy composition and capability-scoped agents

OpenCode expresses permissions as `action`, `resource`, and `effect` rules. Its documented semantics are ordered: the last matching rule wins, so specific exceptions follow broad rules.[O1] Agent profiles combine a prompt, model, permissions, and display configuration; a reviewer can be denied edit and shell actions.[O2]

OpenCode also exposes a large schema-described server API and supports local and remote MCP servers.[O3][O5] Its tool documentation attaches permission resources to concrete operations such as normalized read paths.[O4]

**Lessons for Harness**

- Put policy at the operation boundary and derive its resource from the prepared effect, not from a display label or unvalidated model argument.
- Specify precedence once and test broad/narrow, allow/deny, and configuration-layer interactions. OpenCode's last-match rule and Factory's policy model show that rule syntax alone does not define semantics.
- A read-only reviewer is a capability profile, not a different agent loop. Reuse the runtime with a restricted registry and policy.
- Generate external schemas from versioned types. Do not clone OpenCode's broad API surface before Harness has clients that require it.
- Dynamic MCP tools must be namespaced and treated as untrusted capabilities. Their configuration and schemas are part of the security fingerprint of a run.

### Codex: separate execution policy, transport protocol, and automation

Codex distinguishes sandbox mode (what is technically possible) from approval policy (when execution pauses). Its local defaults combine an OS-enforced sandbox with network access disabled; `read-only`, `workspace-write`, and `danger-full-access` communicate materially different boundaries.[C1][C2] It also documents platform limitations and explicit sandbox test commands. Those details matter: a requested sandbox that cannot be constructed must not silently become unrestricted execution.

Codex app-server uses JSON-RPC-style requests, responses, server requests, and notifications over newline-delimited JSON or other transports. Initialization negotiates capabilities; threads contain turns and items; turn completion has an explicit status. Schemas can be generated for the exact running version.[C3] Non-interactive mode separates final output from progress, offers JSONL events, supports session resume, and recommends least-privilege sandbox settings.[C4]

**Lessons for Harness**

- Keep the interactive approval protocol bidirectional. An event-only API cannot represent a server question correlated with a client's decision.
- Give session, run/turn, item/tool-call, and attempt identities distinct roles. Emit a terminal run status even when it is interrupted or failed.
- Authentication and TLS are prerequisites for non-loopback control transports; local stdio simplicity must not become unauthenticated remote exposure.
- Keep machine-readable event output separate from a final result and make the selected sandbox/policy visible in automation records.
- Retry credentials, project configuration, hooks, and MCP servers are part of the trusted environment. Replaying a transcript must not reconstruct those privileges implicitly.

### Claude Code: deterministic hooks and context-isolated specialists

Claude Code permissions combine rules, modes, and managed policies.[L1] Hooks provide deterministic shell execution at lifecycle points instead of asking the model to remember routine validation or policy actions.[L2] Subagents use separate context windows, custom system prompts, tool access, and permission rules; the documented purpose is to keep bulky intermediate work out of the main conversation.[L3] Project memory files carry selected instructions across otherwise fresh sessions.[L4]

**Lessons for Harness**

- Deterministic validation belongs in code or hooks, not only in system-prompt instructions.
- Hooks need defined input/output schemas, timeout, cancellation, environment scrubbing, and failure semantics. A hook failure must not disappear into an informational log message.
- A subagent should receive an explicit task and selected context, not implicit access to every parent credential and mutable session structure.
- Repository instructions should be resolved and recorded as context inputs. They are not a replacement for durable task history or a source of authority over policy.
- Independent review is useful because it has a fresh context and restricted capabilities, not merely because another model call occurred.

### Aider: optimize the model-tool contract, not just tool internals

Aider supports whole-file, search/replace diff, fenced diff, and simplified unified-diff formats because models differ in their ability to produce valid edits.[A1] Its architect/editor mode separates proposing a change from expressing precise edit instructions, at the cost of another model request and additional latency.[A2]

Aider's repository map extracts key definitions and signatures, ranks relevant portions using dependency information, and fits the result to a token budget.[A3]

**Lessons for Harness**

- Preserve exact-match editing as the default safety contract. Do not introduce fuzzy fallback that silently changes the intended target.
- Edit format is part of the provider/model adapter and evaluation surface. Record it in evaluations rather than assuming every model performs equally with one syntax.
- The existing on-demand, bounded Tree-sitter map is a sound first implementation. Dependency ranking, caching, and automatic injection should follow measured context/token and task-success evidence.
- Do not make a two-model architect/editor pipeline the default. A second request can be useful, but it adds cost, failure modes, and provenance requirements.
- Aider's explicit `ask` versus `code` modes reinforce the value of capability-scoped read-only work without requiring a separate runtime.

### SWE-agent: separate agent, environment, history processing, and evaluation

SWE-agent's architecture separates the `Agent`, the environment/deployment, action parsing, and `HistoryProcessor`. Commands execute through SWE-ReX in a local or remote container rather than through an implicit shell in the model wrapper.[S1] Its trajectory records thought, action, observation, environment state, and the exact query shown to the model; a per-instance configuration accompanies the trajectory. Evaluation is a separate step.[S2]

The project is now maintenance-only and recommends mini-swe-agent. That does not invalidate the architectural separation, but it is a reminder that a smaller loop can be easier to operate and reason about than a broad framework.

**Lessons for Harness**

- Keep provider adaptation, action/tool execution, context reconstruction, and evaluation independently testable.
- Persist the canonical completion request or an equivalent reproducible artifact for each model step. A final assistant message alone cannot explain what the model saw.
- Store the effective run configuration and artifact references alongside trajectory data, with secrets redacted.
- Keep step, time, output, and cost budgets visible. A trajectory should show where and why execution stopped.
- Producing a patch and evaluating it are different operations with different privileges and evidence.

## Provider streaming findings

### OpenAI Responses requirements apply to a future Responses adapter

The current Harness OpenAI adapter uses **Chat Completions**, not Responses. OpenAI's Responses streaming guide is therefore forward-looking protocol evidence, not a claim that the existing adapter implements that API.

The guide defines typed semantic events and requires clients to keep streamed text provisional until `response.completed`. A text-part `done` event is not whole-response completion. Clients must distinguish `response.incomplete`, `response.failed`, and `error`; if iteration ends without a terminal response event, they must report an interrupted response rather than accepting partial text as complete.[V1]

### Anthropic Messages requirements apply now

Anthropic Messages streams contain `message_start`, indexed content-block start/delta/stop events, one or more `message_delta` events, and final `message_stop`. Tool input arrives as partial JSON strings and should be parsed after the block closes. Usage in `message_delta` is cumulative. Ping and unknown event types must be tolerated, while an error event terminates the attempt.[V2]

Harness already follows the indexed assembly, complete-JSON, cumulative-usage, and unknown-event lessons. One gap remains: `anthropic_stream` breaks on either `message_stop` **or transport EOF**, then emits `StreamEvent::Done`. Consequently, the runtime's “no `Done`” check cannot detect every missing Anthropic terminal event. EOF before `message_stop` should remain an interrupted/protocol failure.

### Neutral contract, protocol-specific state machines

The provider-neutral `StreamEvent` should remain small. Each adapter needs its own protocol state machine and tests:

| Concern | Required behavior |
| --- | --- |
| Tool assembly | Correlate fragments by provider item/block index; require complete identity and valid JSON before emitting a call. |
| Text visibility | Deltas are provisional display events; the assembled assistant message is the durable completed item. |
| Terminal state | Require the protocol's terminal event/sentinel. EOF without it is interrupted, not successful completion. |
| Failure | Preserve provider failure, incomplete output, cancellation, malformed protocol, and transport closure as distinguishable diagnostics. |
| Usage | Replace/merge cumulative values according to the provider contract; do not sum cumulative snapshots. |
| Forward compatibility | Ignore unknown provider event types where the API promises additive evolution; do not ignore missing required lifecycle events. |
| Retry | Retry only a classified model attempt at a model boundary. Never automatically repeat a non-idempotent tool side effect. |

Fixtures should split UTF-8 and SSE fields at arbitrary byte boundaries, interleave multiple tool calls, omit terminal events, inject provider errors after partial text, and deliver usage after content. These tests verify Harness correctness, not model quality.

## Cross-cutting synthesis

### Event log, snapshots, replay, and compaction are different layers

Pi's versioned tree entries, Codex's thread/turn/item model, and SWE-agent's exact queries all point toward explicit provenance. Harness already has a useful persistence order, but state mutation currently lives inside `Agent::emit`. Future recovery should use the same pure transition function as live execution:

```text
Event log + optional snapshot
            │
            ▼
   pure deterministic reducer ───► session state
            │
            ├─► live snapshot
            ├─► crash recovery
            └─► side-effect-free transcript replay

Versioned context-view builder ───► CompletionRequest messages
```

The reducer must not call a provider, tool, clock, random generator, network service, or subscriber. Replaying an event supplies its recorded ID, sequence, and timestamp rather than generating new ones. Compaction generation can be non-deterministic; replay is deterministic because it reuses the stored summary artifact.

Compaction should reference source sequence ranges and retain model/configuration provenance. It must not rewrite the audit log or silently turn a summary into an original user/assistant message. Large artifacts should be content-addressed and referenced from events, with retention and redaction policy made explicit.

### A trust-boundary matrix prevents misleading safety claims

| Mechanism | What it can establish | What it cannot establish alone |
| --- | --- | --- |
| Workspace path resolution | Built-in file arguments target permitted paths, including traversal/symlink checks | That a spawned process cannot read or write elsewhere |
| Permission rules | Whether a described operation is allowed, denied, or needs approval | Kernel enforcement against a malicious or confused child process |
| Approval | A principal authorized one exact prepared effect | That later rewritten arguments or another attempt are authorized |
| OS sandbox | Enforced filesystem/process/network limits | That an allowed operation is desirable or semantically correct |
| Worktree | Separate Git working directory and branch state | Process, credential, filesystem, or network isolation |
| Fresh subagent context | Limited conversational context and independent reasoning | Restricted tool capabilities or a secure execution environment |
| Hook/plugin | Deterministic extension behavior | Safety of the extension's own code and inherited credentials |
| Durable event log | Ordered audit and replay inputs | Tamper resistance without integrity controls, or correctness without verification |

Harness documentation and UI should name the active boundary precisely. Until the OS boundary exists, “workspace-constrained built-in file tools” is accurate; “sandboxed agent” is not.

### Orchestration should be earned through a narrow vertical slice

Factory, Claude Code, and OpenCode all support specialized agents, but Harness should not begin with a general DAG scheduler. A complete first slice is:

1. A parent invokes one read-only research or review task.
2. The child receives a fresh message list, explicit prompt, restricted tool registry, and independent child session ID.
3. Depth, fan-out, model steps, time, tokens, and output are bounded; cancellation propagates from parent to child.
4. Parent/child/task/attempt IDs correlate durable events without sharing mutable session state.
5. The child returns a typed summary and artifact references; the parent remains the only writer and integration owner.
6. Tests cover success, denial, timeout, cancellation, child failure, and parent restart.

Only after this works should parallel read-only tasks be considered. Writing children additionally require isolated worktrees, ownership declarations, patch/diff handoff, and explicit integration verification.

### Protocols should expose capabilities, not implementation accidents

Factory and Codex show why serious clients need request correlation, server-initiated questions, notifications, initialization, versioned schemas, and terminal statuses. Harness should retain its canonical in-process runtime API and add an external transport only when a concrete client needs it. The transport should map to domain operations rather than duplicate the agent loop.

Backpressure, disconnects, replay cursors, authentication, and redaction belong in that transport design. Tokio broadcast lag is acceptable for a display subscriber; it is not by itself a durable remote delivery guarantee.

## Recommended evidence gates by roadmap area

| Roadmap area | Minimum evidence before advertising the capability |
| --- | --- |
| Prepared effects and approvals | Exact descriptor/policy binding; deny/ask/allow precedence; rewrite causes re-preparation; approval cannot authorize a different attempt; denial has no side effect. |
| OS sandbox | Allowed and blocked filesystem/network cases on each supported OS; unavailable enforcement fails closed when sandboxing is requested; process descendants and cancellation are tested. |
| Replay and recovery | Live and replayed snapshots match; stale snapshot plus later events recovers; no provider/tool/subscriber side effects; corrupt and unknown records fail explicitly. |
| Compaction | Stored provenance; deterministic context reconstruction from stored artifacts; tool-call pairing survives; original log remains unchanged. |
| Subagents | Fresh context, restricted capabilities, bounded depth/fan-out/budgets, correlated events, cancellation, and typed handoff are tested end to end. |
| Parallelism | Effect declarations prevent overlapping writes; read-only results retain deterministic ordering; writer isolation and single integration ownership are enforced. |
| External protocol | Generated versioned schemas, initialization/capability negotiation, request IDs, terminal statuses, cursor behavior, redaction, and non-loopback authentication. |
| Evaluation | Versioned manifests, complete attempt artifacts, independent verification, and separate generation/evaluation privileges. |

The resulting choices and explicit non-decisions are recorded in [DECISIONS.md](DECISIONS.md).

## Primary sources

### Factory

- [F1: Permission rules](https://docs.factory.com/autonomy-and-safety/permission-rules.md)
- [F2: Sandbox](https://docs.factory.com/autonomy-and-safety/sandbox.md)
- [F3: Hooks](https://docs.factory.com/harness/hooks.md)
- [F4: Custom droids and subagents](https://docs.factory.com/harness/subagents.md)
- [F5: Worktrees](https://docs.factory.com/factory-app/worktrees.md)
- [F6: Stream JSON-RPC protocol](https://docs.factory.com/droid-exec/stream-jsonrpc-reference.md)

### Pi

- [P1: Coding-agent overview](https://raw.githubusercontent.com/badlogic/pi-mono/main/packages/coding-agent/README.md)
- [P2: Sessions and context](https://raw.githubusercontent.com/badlogic/pi-mono/main/packages/coding-agent/docs/sessions.md)
- [P3: Session file format](https://raw.githubusercontent.com/badlogic/pi-mono/main/packages/coding-agent/docs/session-format.md)
- [P4: Compaction](https://raw.githubusercontent.com/badlogic/pi-mono/main/packages/coding-agent/docs/compaction.md)
- [P5: Extensions and their trust boundary](https://raw.githubusercontent.com/badlogic/pi-mono/main/packages/coding-agent/docs/extensions.md)
- [P6: SDK and session lifecycle](https://raw.githubusercontent.com/badlogic/pi-mono/main/packages/coding-agent/docs/sdk.md)

### OpenCode

- [O1: Permissions](https://opencode.ai/docs/permissions/)
- [O2: Agents](https://opencode.ai/docs/agents/)
- [O3: Server API](https://opencode.ai/docs/server/)
- [O4: Tools](https://opencode.ai/docs/tools/)
- [O5: MCP servers](https://opencode.ai/docs/mcp-servers/)

### Codex

- [C1: Agent approvals and security](https://developers.openai.com/codex/agent-approvals-security.md)
- [C2: Sandboxing](https://developers.openai.com/codex/sandboxing.md)
- [C3: App-server protocol](https://developers.openai.com/codex/app-server.md)
- [C4: Non-interactive mode](https://developers.openai.com/codex/non-interactive-mode.md)

### Claude Code

- [L1: Permissions](https://code.claude.com/docs/en/permissions)
- [L2: Hooks](https://code.claude.com/docs/en/hooks-guide)
- [L3: Subagents](https://code.claude.com/docs/en/sub-agents)
- [L4: Project memory](https://code.claude.com/docs/en/memory)

### Aider

- [A1: Edit formats](https://aider.chat/docs/more/edit-formats.html)
- [A2: Chat and architect/editor modes](https://aider.chat/docs/usage/modes.html)
- [A3: Repository map](https://aider.chat/docs/repomap.html)

### SWE-agent

- [S1: Architecture](https://swe-agent.com/latest/background/architecture/)
- [S2: Trajectories and output files](https://swe-agent.com/latest/usage/trajectories/)

### Provider streaming

- [V1: OpenAI streaming Responses](https://platform.openai.com/docs/guides/streaming-responses)
- [V2: Anthropic streaming Messages](https://platform.claude.com/docs/en/build-with-claude/streaming)

[F1]: https://docs.factory.com/autonomy-and-safety/permission-rules.md
[F2]: https://docs.factory.com/autonomy-and-safety/sandbox.md
[F3]: https://docs.factory.com/harness/hooks.md
[F4]: https://docs.factory.com/harness/subagents.md
[F5]: https://docs.factory.com/factory-app/worktrees.md
[F6]: https://docs.factory.com/droid-exec/stream-jsonrpc-reference.md
[P1]: https://raw.githubusercontent.com/badlogic/pi-mono/main/packages/coding-agent/README.md
[P2]: https://raw.githubusercontent.com/badlogic/pi-mono/main/packages/coding-agent/docs/sessions.md
[P3]: https://raw.githubusercontent.com/badlogic/pi-mono/main/packages/coding-agent/docs/session-format.md
[P4]: https://raw.githubusercontent.com/badlogic/pi-mono/main/packages/coding-agent/docs/compaction.md
[P5]: https://raw.githubusercontent.com/badlogic/pi-mono/main/packages/coding-agent/docs/extensions.md
[P6]: https://raw.githubusercontent.com/badlogic/pi-mono/main/packages/coding-agent/docs/sdk.md
[O1]: https://opencode.ai/docs/permissions/
[O2]: https://opencode.ai/docs/agents/
[O3]: https://opencode.ai/docs/server/
[O4]: https://opencode.ai/docs/tools/
[O5]: https://opencode.ai/docs/mcp-servers/
[C1]: https://developers.openai.com/codex/agent-approvals-security.md
[C2]: https://developers.openai.com/codex/sandboxing.md
[C3]: https://developers.openai.com/codex/app-server.md
[C4]: https://developers.openai.com/codex/non-interactive-mode.md
[L1]: https://code.claude.com/docs/en/permissions
[L2]: https://code.claude.com/docs/en/hooks-guide
[L3]: https://code.claude.com/docs/en/sub-agents
[L4]: https://code.claude.com/docs/en/memory
[A1]: https://aider.chat/docs/more/edit-formats.html
[A2]: https://aider.chat/docs/usage/modes.html
[A3]: https://aider.chat/docs/repomap.html
[S1]: https://swe-agent.com/latest/background/architecture/
[S2]: https://swe-agent.com/latest/usage/trajectories/
[V1]: https://platform.openai.com/docs/guides/streaming-responses
[V2]: https://platform.claude.com/docs/en/build-with-claude/streaming
