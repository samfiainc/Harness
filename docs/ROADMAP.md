# Roadmap

A checkmark means the code exists, is wired into the `harness` binary, and has tests. It does not mean the subsystem is finished. Items under "Next" are ordered by how much they matter.

## Done

### Agent loop
- [x] Event-sourced runs with cancellation, bounded steps, and one terminal event
- [x] Concurrent execution of consecutive read-only tool calls
- [x] Steering: input typed during a run is delivered at the next step
- [x] Crash recovery and repair of interrupted tool calls on resume
- [x] Stall detection for runs repeating identical tool calls
- [x] Sub-agents (`task` tool) with isolated context, shared permissions and undo, usage roll-up

### Safety
- [x] Permission modes (plan, ask, accept-edits, auto) with allow / ask / deny rules
- [x] Interactive approvals in the terminal, the TUI, and over the API
- [x] Command classification: read-only commands skip the prompt, destructive ones always ask
- [x] OS sandbox for shell tools: Seatbelt (macOS), bubblewrap (Linux), fail-closed selection
- [x] Per-run file checkpoints and conflict-safe rollback
- [x] Project trust for settings, hooks, MCP servers, and language-server definitions
- [x] Secret redaction for exports; credential scrubbing for spawned processes

### Context
- [x] Token estimation calibrated against provider-reported usage
- [x] Tool-result pruning and summarising compaction, persisted across resume
- [x] Recovery from provider context-overflow errors
- [x] Layered instruction files with imports

### Tools
- [x] Read, write, exact and fuzzy-tolerant edit, multi-edit, Codex-format patch, move, delete
- [x] Ripgrep-class search, glob, directory tree, repository map
- [x] Shell, background processes, git (status, diff, log, show, blame, branch, commit)
- [x] Web fetch with SSRF protection, task list

### Models
- [x] Anthropic (prompt caching), OpenAI Chat Completions and Responses, Gemini, Ollama
- [x] OpenAI-compatible presets and custom base URLs
- [x] Model catalog with context windows and list prices; retry, rate-limit tracking, failover

### Connectivity and extension
- [x] MCP client: stdio, Streamable HTTP, SSE; resources and prompts; server trust
- [x] LSP client: built-in server registry, navigation tools, diagnostics after edits (opt-in)
- [x] Skills, custom slash commands, custom agents, lifecycle hooks
- [x] HTTP + SSE + WebSocket API with resumable streams, approvals, and steering

### Interfaces
- [x] Full-screen terminal UI
- [x] Line-oriented chat
- [x] One-shot runs with JSON and streaming-JSON output and meaningful exit codes
- [x] Session list, show, export, fork, verify

## Next

1. **Verify against live providers.** Every adapter is tested against fixtures and mock servers only. Run the provider matrix against the real APIs and record the results.
2. **Linux and Windows.** Get CI green on both; run the bubblewrap integration tests on a Linux runner with user namespaces.
3. **Run the evaluation adapters.** The Terminal-Bench and SWE-bench adapters exist but no benchmark has been run. Publish a baseline before making quality claims.
4. **TUI hand-test.** The UI is covered by state, render, and pseudo-terminal tests; it still needs a pass in real terminal emulators (kitty keyboard protocol, mouse, suspend).
5. **Manual `/compact` and `/model` in the TUI.** The command seam exists; the handlers report "not available".
6. **Per-request usage events**, so frontends can show exact context usage instead of an estimate.
7. **Sub-agent visibility.** Forward sub-agent events to the parent's stream so UIs can show nested progress; per-agent model selection.
8. **MCP OAuth** and automatic Streamable-HTTP → SSE fallback.
9. **Fewer snapshot writes.** The session snapshot is rewritten after every durable event; coalescing back-to-back events (a tool result and its message) needs a change in the loop. Also: write a schema version into snapshots.
10. **Sandbox the remaining process spawns** (git tools, hooks, MCP stdio servers) and add Landlock as a second Linux backend.
11. **ratatui 0.30**, removing the three advisory exceptions in `deny.toml`.
12. **Images** in prompts and tool results (the providers can send them; the tools and frontends cannot produce them yet).
16. **The remaining hook events.** `SessionStart`, `SubagentStop`, `PreCompact`, and `Notification` hooks are accepted in `hooks.json` but nothing raises them yet.
17. **Steering from the terminal UI**, which currently queues typed prompts until the run ends.
13. **Permission subjects for multi-path tools.** `read_files` and `git_commit` have no single subject, so path rules do not apply to them (`apply_patch` and `move_file` are matched against every path they touch); "always allow" on a tool without a subject (typical for MCP tools) grants the whole tool.
14. **Run accounting on abnormal endings.** Cancelled and failed runs do not report their step count, and a prompt blocked by a hook is recorded as a provider failure; both need small additions to the core event types.
15. **A hook that both rewrites and asks.** One hook set cannot express both at once, so the shell-hook adapter keeps the request to ask and drops the rewrite.

## Explicit non-goals

- Claiming a security boundary that is not enforced and tested on that platform.
- Unstructured swarms of agents editing one checkout.
- Silent model failover in the middle of a tool side effect.
- Automatically re-running non-idempotent tools after a crash.
- Treating benchmark scores or generated summaries as proof of correctness.
