# Roadmap

This roadmap distinguishes implemented foundations from planned work. Checkmarks mean code and tests exist, not that the entire subsystem is finished.

## Phase 0 — Durable vertical slice

- [x] Rust workspace and stable domain types
- [x] Streaming provider abstraction and deterministic scripted provider
- [x] OpenAI-compatible SSE provider with tool-call assembly
- [x] Safe file reads, atomic writes, exact edits, listing, and direct process execution
- [x] Event-sourced runtime with cancellation and bounded steps
- [x] Atomic snapshots, append-only event logs, listing, and resume
- [x] CLI streaming and JSON automation
- [ ] Anthropic provider
- [ ] Retry policy, rate-limit awareness, and explicit model-boundary failover

## Phase 1 — Professional coding workflow

- [x] Fast content search and symbol-aware repository map
- [x] Lazy per-run checkpoints and conflict-safe rollback
- [ ] Unified patch transactions and diff review
- [ ] Prepared tool effects, policy decisions, approvals, and audit records
- [ ] macOS and Linux OS-level process sandboxing with fail-closed configuration
- [ ] Interactive Ratatui interface with diffs, queued input, and approval controls
- [ ] Rich diagnostics, cost/latency metrics, and artifact references for large outputs
- [ ] Configuration files, repository instructions, profiles, and secret redaction

## Phase 2 — Long-running and connected work

- [ ] Schema-versioned compaction views and deterministic context reconstruction
- [ ] Session fork, rewind, replay, and export
- [ ] MCP client with namespaced dynamic tools and security configuration fingerprints
- [ ] LSP diagnostics, definitions, and references
- [ ] Background process registry and event-driven continuation
- [ ] Git worktree checkpoints and isolated writer tasks

## Phase 3 — Orchestration and evidence

- [ ] Bounded task DAG scheduler with depth, fan-out, and budget limits
- [ ] Read-only research agents and clean-context reviewers
- [ ] Isolated implementation agents with explicit integration ownership
- [ ] Deterministic transcript replay and verifier replay
- [ ] Versioned evaluation manifests, independent verdicts, and paired comparisons
- [ ] Terminal-Bench and SWE-bench adapters with complete attempt artifacts

## Explicit non-goals for the initial releases

- Claiming a security sandbox before the OS boundary is implemented and tested.
- Unstructured swarms of agents editing one checkout.
- Silent model failover in the middle of a tool side effect.
- Automatically rerunning non-idempotent tools after a crash.
- Treating benchmark scores or generated summaries as proof of correctness.
