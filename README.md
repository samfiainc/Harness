# Harness

Harness is a Rust coding-agent harness built around four ideas:

- **Fast:** async streaming, bounded output, incremental repository operations, and a small native binary.
- **Safe by construction:** workspace-relative paths, atomic file replacement, explicit process invocation, timeouts, and cancellation.
- **Inspectable:** every run produces an ordered event log and an atomic session snapshot.
- **Replaceable:** providers, tools, storage, and frontends depend on narrow interfaces rather than a vendor-specific object model.

The project is under active development. The implemented surface is documented below; planned capabilities are in [the roadmap](docs/ROADMAP.md).

## Quick start

From a repository checkout:

```sh
cargo install --path crates/harness --locked
harness doctor
harness run "Explain this repository"
```

Tagged releases provide checksum-verified binaries for x86-64 Linux, Intel and Apple Silicon macOS, and x86-64 Windows. On Linux or macOS, install a specific release with:

```sh
curl -fsSL https://raw.githubusercontent.com/samfiainc/Harness/v0.1.0/scripts/install.sh | bash -s -- --version v0.1.0
```

The installer uses `~/.local/bin` by default. See [RELEASING.md](docs/RELEASING.md) for Windows instructions, custom installation directories, supported targets, and the release process.

The default `mock` provider is deterministic and works offline. For a live OpenAI-compatible run:

```sh
export OPENAI_API_KEY="..."
export HARNESS_MODEL="your-exact-model"
harness run --provider openai "Find and fix a small bug; run the relevant tests"
```

`OPENAI_BASE_URL` can point to a compatible endpoint. The provider currently uses the streaming Chat Completions API.

## Commands

```text
harness run [--session UUID] [--provider mock|openai] [--model ID] PROMPT
harness sessions
harness show SESSION_UUID
harness checkpoints
harness rollback RUN_UUID [--force]
harness doctor
```

Global options:

- `--workspace PATH` selects the root for a new session.
- `--data-dir PATH` overrides `~/.harness` (also `HARNESS_DATA_DIR`).
- `--json` emits machine-readable results and suppresses human streaming output.
- `-v` / `-vv` enables diagnostics on stderr.

During a run, Ctrl-C requests a durable cancellation. The runtime persists a terminal cancellation event before returning.

Each run creates a lazy file checkpoint by default. Original bytes are captured only before the first write to a file. `harness checkpoints` lists run IDs and `harness rollback RUN_UUID` restores them. Rollback refuses to overwrite edits made after the run unless `--force` is supplied. Use `harness run --no-checkpoint` to opt out explicitly.

## Current implementation

- Typed sessions, messages, runs, events, tool calls, and usage.
- Streaming provider contract with scripted and OpenAI-compatible implementations.
- Fragmented SSE tool-call assembly and provider error classification.
- Sequential agent/tool loop with bounded model steps.
- Cancellable, timeout-bound tool registry.
- Workspace path confinement including symlink-escape checks.
- Atomic `write_file` and exact, ambiguity-checked `edit_file`.
- Line-window `read_file`, ignore-aware `list_files`, and bounded `run_command` output.
- Parallel smart-case/regex content search and Tree-sitter repository maps.
- Lazy per-run checkpoints with integrity-checked, conflict-safe rollback.
- Atomic JSON session snapshots and append-only JSONL event logs.
- Session listing, inspection, resume, JSON automation, and Ctrl-C handling.

## Safety boundary

Harness does **not** yet claim a complete hostile-code sandbox. Path tools reject absolute paths, traversal, and known symlink escapes; processes run directly without an implicit shell, but inherit the user's OS permissions and environment. Do not run untrusted tasks with credentials or unnecessary filesystem access. A prepared-effect policy engine, approval UX, and OS-level sandbox are planned.

Session logs may contain source code, prompts, command output, and sensitive paths. Protect the data directory and review logs before sharing them.

## Workspace layout

```text
crates/harness           CLI and interactive frontends
crates/harness-core      Stable provider-neutral domain types
crates/harness-provider  Streaming model adapters
crates/harness-runtime   Agent loop and durable session stores
crates/harness-tools     Workspace, filesystem, and process tools
docs                     Architecture, research, and roadmap
```

## Development

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace --all-targets
```

Commits should be small, meaningful, and verified. See [ARCHITECTURE.md](docs/ARCHITECTURE.md) for invariants and extension points. See [PERFORMANCE.md](docs/PERFORMANCE.md) for synthetic tool benchmarks, smoke checks, and Criterion baseline comparisons.

## License

Dual-licensed under MIT or Apache-2.0, at your option.
