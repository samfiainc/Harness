# Changelog

All notable changes to Harness are recorded here. The project has not made a tagged release yet; everything below is unreleased.

## Unreleased

### Added
- **Interfaces:** full-screen terminal UI (the default), line-oriented `chat`, one-shot `run` with `--json` and `--stream-json`, and `serve` (HTTP, SSE, WebSocket API).
- **Permissions:** `plan`, `ask`, `accept-edits`, and `auto` modes; `--allow` / `--ask` / `--deny` rules; approvals in the terminal, the UI, and over the API; command classification so read-only commands run unprompted and destructive ones always ask.
- **Sandbox:** `--sandbox workspace|strict|read-only` for shell tools, using Seatbelt on macOS and bubblewrap on Linux, failing closed.
- **Context management:** tool-result pruning, summarising compaction persisted across resume, and recovery from provider context-overflow errors.
- **Sub-agents:** the `task` tool with built-in and user-defined agents, parallel delegation, shared permissions and undo.
- **Extensions:** layered instruction files, skills, custom slash commands, custom agents, lifecycle hooks, MCP servers (stdio, Streamable HTTP, SSE), and opt-in language-server tools with post-edit diagnostics.
- **Providers:** Anthropic with prompt caching, OpenAI Chat Completions and Responses, Gemini, Ollama, and OpenAI-compatible presets; a model catalog; retry, rate-limit tracking, and failover.
- **Tools:** multi-edit, Codex-format patches with fuzzy context, ripgrep-class search, glob, `bash` and background processes, more git tools, `web_fetch` with SSRF protection, and a task list.
- **Sessions:** `export`, `fork`, `verify`, crash recovery, and steering (input typed during a run).
- **Settings:** layered `settings.json` files with project trust; `harness config`, `harness init`, `harness models`, `harness mcp`, and shell completions.

### Changed
- A run that stops at a limit (`max_steps`, `max_tokens`) now exits with status `3` instead of `2`, which the argument parser uses for usage errors.
- `harness serve` rejects `--resume` and `--continue` instead of ignoring them.
- The default command is now the terminal UI; the provider is detected from configured API keys instead of defaulting to the offline mock.
- The default permission mode is `ask`: edits and commands need approval unless a mode or rule pre-approves them. Non-interactive runs refuse such calls instead of running them.
- `edit_file` falls back through safe whitespace and line-ending normalisations when an exact match fails, and reports the closest region otherwise.
- `search_content` groups matches by file and gained filters, context lines, and output modes.
- Spawned processes no longer inherit credential-like environment variables.
- The minimum supported Rust version is 1.88.

### Fixed
- Runs emit the documented `checkpoint` event, naming their rollback point; `run_cancelled` is documented as reserved.
- Path permission rules see every file an `apply_patch` patch adds, updates, deletes, or moves to, and both ends of a `move_file`: deny and ask rules apply if any path matches, allow rules only if all do, and a patch that cannot be parsed is never allowed by a path rule. Deny and ask path rules for any edit tool (such as `--deny 'write_file(*.env)'`) also cover patches and moves, and the terminal approval prompt lists a patch's files.
- `DELETE /v1/sessions/{id}` removes the session from storage instead of hiding it until the server restarts.
- Streaming no longer rewrites the session snapshot and fsyncs the event log on every token.
- A cancelled or interrupted run always leaves a transcript that providers accept on resume: every tool call has a result.
- Container paths in the SWE evaluation adapter are validated as POSIX paths on every host platform.

### Removed
- The separate `harness-tui` binary; use `harness tui`.
