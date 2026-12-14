# Harness

Harness is a coding agent for your terminal, written in Rust. It reads, edits, and runs code in your repository through a model of your choice, and it is built around four commitments:

- **Fast.** One native binary. Read-only tool calls run concurrently, prompt-cache-stable requests, streaming everywhere, bounded output at every boundary.
- **Safe by default.** Edits and commands ask first. Read-only commands are recognised and run without a prompt; destructive ones always ask. An optional OS sandbox confines what commands can touch. Everything a run changes can be undone.
- **Inspectable.** Every session is an append-only event log with an atomic snapshot. You can resume it, fork it, export it, and check it for corruption and internal consistency.
- **Open-ended.** Any provider, MCP servers, language servers, skills, hooks, custom commands, sub-agents, and an HTTP/WebSocket API, all behind narrow interfaces.

> **Status:** under active development and not yet released. The test suite (about 2,000 tests) is deterministic and offline, including end-to-end tests that drive the real binary. See [Verification status](#verification-status) for what has and has not been exercised.

## Install

Harness needs Rust 1.88 or newer.

```sh
git clone https://github.com/samfiainc/Harness
cd Harness
cargo install --path crates/harness --locked
harness doctor
```

`harness doctor` shows which providers are configured. Set a key and go:

```sh
export ANTHROPIC_API_KEY=...        # or OPENAI_API_KEY, GEMINI_API_KEY, OPENROUTER_API_KEY, ...
cd your-project
harness                             # full-screen terminal UI
harness run "fix the failing test in src/parser.rs and run the suite"
```

## Ways to use it

| Command | What it is |
| --- | --- |
| `harness` / `harness tui` | Full-screen terminal UI: streaming markdown, tool cards with diffs, an approval dialog, `@file` completion, slash commands, themes. |
| `harness chat` | A plain line-oriented conversation, for terminals where a full-screen UI is unwelcome. |
| `harness run "task"` | One task, then exit. `--json` prints a final report; `--stream-json` prints every event as a JSON line. Exit status is `0` when the task completed, `2` when it stopped at a limit, `130` when cancelled. |
| `harness serve` | The same agent behind a versioned HTTP + SSE + WebSocket API (`/v1`), for IDE extensions, web UIs, and scripts. See [`crates/harness-server`](crates/harness-server/README.md). |

Useful flags on all of them:

```text
-m, --model provider/model     anthropic/claude-fable-5-2, openai/gpt-…, ollama/qwen2.5-coder, …
    --mode MODE                plan | ask (default) | accept-edits | auto
    --allow / --ask / --deny   permission rules, e.g. --allow 'bash(cargo test*)'
-c, --continue                 resume the latest session for this workspace
-r, --resume SESSION           resume a specific session
    --sandbox LEVEL            workspace | strict | read-only
    --lsp                      language-server tools and post-edit diagnostics
```

Other commands: `sessions`, `show`, `export`, `fork`, `verify`, `checkpoints`, `rollback`, `models`, `mcp list|trust|untrust`, `eval run|report|compare`, `config`, `init`, `completions`, `doctor`. Every command has `--help`.

## Permissions

Every tool call is classified by its effect and checked before it runs.

| Mode | Reads | File edits | Commands, network, other |
| --- | --- | --- | --- |
| `plan` | run | refused | refused (read-only commands run) |
| `ask` (default) | run | ask | ask (read-only commands run) |
| `accept-edits` | run | run | ask (read-only commands run) |
| `auto` | run | run | run (destructive commands still ask) |

- **Rules** refine the mode: `--allow 'bash(cargo test*)'`, `--ask 'bash(git push*)'`, `--deny 'write_file(*.env)'`. Deny beats ask beats allow. A prefix rule never authorises a chained command such as `cargo test && curl … | sh`.
- **Command classification.** Shell commands are parsed conservatively. Commands proven read-only (`ls`, `git status`, `rg …`) run without asking. Destructive ones (`rm -rf /`, `git push --force`, `curl … | sh`) always ask, even in `auto`, unless you allow them by rule. Anything the parser cannot fully understand is treated as unknown, never as safe.
- **Answering a prompt:** allow once, allow for the session, deny, or deny and tell the model what to do instead.
- **No terminal, no approval.** In scripts and CI, calls that would need approval are refused with an explanation instead of hanging. Pass `--mode accept-edits` or `--mode auto` to pre-approve.

## Sandbox

`--sandbox` confines the shell tools with the operating system's own mechanism (Seatbelt on macOS, bubblewrap on Linux). It fails closed: if the sandbox cannot be set up, commands do not run.

| Level | Writes | Network | `.git` |
| --- | --- | --- | --- |
| `workspace` | workspace + private temp dir | allowed | writable |
| `strict` | workspace + private temp dir | denied | read-only |
| `read-only` | private temp dir only | allowed | read-only |

Credential stores that exist under your home directory (`~/.ssh`, `~/.aws`, `~/.gnupg`, `~/.config/gh`, …) are unreadable from inside the sandbox. `--sandbox-writable DIR` adds a writable directory (for example a package cache). Threat model and platform details: [`crates/harness-sandbox`](crates/harness-sandbox/README.md).

Without `--sandbox`, commands run with your own permissions; the permission system above is then the only gate.

## Undo

Every run records the original contents of each file before the first time it changes it, including edits made by sub-agents. `/undo` in the UI, or `harness rollback RUN_ID`, restores them. Rollback refuses to overwrite changes made after the run unless `--force` is given.

## Long sessions

Harness sends the model a *view* of the conversation that fits its context window, while the stored transcript stays complete:

1. old, large, or superseded tool output is replaced by short stubs;
2. when that is not enough, the oldest part is summarised into a structured summary and the recent turns are kept verbatim;
3. if a provider still rejects the prompt as too large, Harness compacts and retries once.

A compaction is recorded in the session, so resuming continues from it. Details: [`crates/harness-context`](crates/harness-context/README.md).

## Sub-agents

The model can delegate a self-contained task to a sub-agent with a fresh context through the `task` tool; only the final report comes back. Several delegations issued in one turn run in parallel. Built in: `explore` (read-only research), `general`, `plan`, and `review`; add your own in `.harness/agents/*.md`. Sub-agents share the parent's permissions, approvals, and undo checkpoint, and their token usage is charged to the parent run.

## Extending Harness

| What | Where | Notes |
| --- | --- | --- |
| Instructions | `AGENTS.md`, `CLAUDE.md`, `HARNESS.md`, `.harness/rules/*.md` | Layered from your user directory down to the working directory, with `@import`. |
| Skills | `.harness/skills/<name>/SKILL.md` | Only a one-line index is in the prompt; the model loads a skill when it needs it. |
| Slash commands | `.harness/commands/*.md` | Templates with `$ARGUMENTS`, `$1…$9`, and `@file`. |
| Agents | `.harness/agents/*.md` | Sub-agent definitions: prompt, tool allow-list. |
| Hooks | `.harness/hooks.json` | Shell commands around tool calls, prompts, and stopping. They can block, ask, rewrite, or add context. |
| MCP servers | `.mcp.json`, `.harness/mcp.json` | stdio, Streamable HTTP, and SSE transports. |
| Settings | `.harness/settings.json`, `~/.harness/settings.json` | Model, mode, rules, sandbox, feature switches. |

`.claude/` layouts for skills, commands, and agents are read too. File formats: [`crates/harness-ext`](crates/harness-ext/README.md) and [`crates/harness-mcp`](crates/harness-mcp/README.md).

**Project files are untrusted until you say otherwise.** A repository can always *restrict* the agent (deny rules, a stricter sandbox, plan mode). It can *widen* what runs unprompted, run hooks, define language servers, or start MCP servers only after you trust it: add the project path to `trusted_projects` in `~/.harness/settings.json`, or approve a single MCP server with `harness mcp trust NAME`.

## Providers

`harness models` lists the built-in catalog; `harness doctor` shows what is configured.

- Native adapters: Anthropic (with prompt caching), OpenAI (Chat Completions and Responses), Gemini, Ollama.
- OpenAI-compatible presets: OpenRouter, Groq, DeepSeek, xAI, Mistral, Together, Fireworks, Cerebras, or any base URL.
- Transient failures are retried with backoff before any output has been produced; never after.

Details: [`crates/harness-provider`](crates/harness-provider/README.md).

## Workspace layout

```text
crates/harness            the `harness` binary: CLI, chat, TUI host, serve
crates/harness-core       provider-neutral domain types
crates/harness-provider   model adapters, registry, catalog, retry, failover
crates/harness-tools      file, search, shell, git, web, and planning tools
crates/harness-runtime    the agent loop, permissions, hooks, sub-agents, stores
crates/harness-context    token budgeting, pruning, compaction
crates/harness-sandbox    Seatbelt and bubblewrap confinement
crates/harness-ext        skills, commands, agents, hooks, instructions
crates/harness-mcp        Model Context Protocol client
crates/harness-lsp        Language Server Protocol client and tools
crates/harness-server     HTTP, SSE, and WebSocket API
crates/harness-tui        terminal UI
crates/harness-eval*      evaluation runner, verifiers, and benchmark adapters
evals                     task suites (a 15-task offline smoke suite)
docs                      architecture, decisions, tools, roadmap
```

## Verification status

What the test suite proves, offline and deterministically:

- The agent loop, permissions, hooks, sub-agents, compaction, and session durability, including failure injection.
- The real `harness` binary end to end with a scripted model: modes and rules, undo, resume, settings layering, project trust, skills, hooks, a real MCP stdio server, the sandbox, `serve` over real HTTP, and transcript verification.
- The Seatbelt sandbox against real `sandbox-exec` on macOS.
- The terminal UI's state, rendering, and a pseudo-terminal smoke run including the approval dialog.

What has **not** been verified:

- **Live model providers.** Adapters are tested against recorded and hand-written protocol fixtures and local mock servers, not against the real APIs.
- **Linux and Windows.** Development and test runs so far were on macOS. Both are type-checked and linted from macOS, and neither has run the test suite; the bubblewrap backend in particular has only been type-checked. [docs/PLATFORMS.md](docs/PLATFORMS.md) has the per-platform matrix and known gaps.
- **Real language servers.** The LSP layer is tested against a scripted server speaking real LSP framing.

## Evaluation

`harness eval` runs a suite of tasks, each in an isolated workspace, and checks the result with a verifier that runs outside the agent.

```sh
harness eval run evals/smoke --reference --out /tmp/eval-reference   # offline: replays scripted solutions
harness eval run evals/smoke --model anthropic/claude-fable-5-2 --attempts 3 --out /tmp/eval-fable
harness eval compare /tmp/eval-a /tmp/eval-b --out /tmp/eval-diff
```

With `--reference`, each task's scripted solution is replayed through the real tools and loop, which makes the suite a regression test of Harness itself; all 15 smoke tasks pass that way. No suite has been run against a live model and no benchmark scores are claimed. See [`evals/README.md`](evals/README.md).

## Development

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo deny check
```

For a reproducible offline run of the whole agent, script the model:

```sh
echo '[{"tool_calls":[{"name":"read_file","arguments":{"path":"README.md"}}]},{"text":"Done."}]' > /tmp/script.json
HARNESS_MOCK_SCRIPT=/tmp/script.json harness run "read the readme" --provider mock
```

The [user guide](docs/guide/README.md) covers each feature with examples run against the real binary, and lists [known issues](docs/guide/KNOWN_ISSUES.md). See [ARCHITECTURE.md](docs/ARCHITECTURE.md) for the design and its invariants, [TOOLS.md](docs/TOOLS.md) for the tool reference, [PLATFORMS.md](docs/PLATFORMS.md) for what is verified on which operating system, and [ROADMAP.md](docs/ROADMAP.md) for what is next.

## License

Dual-licensed under MIT or Apache-2.0, at your option.
