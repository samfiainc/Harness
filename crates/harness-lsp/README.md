# harness-lsp

The code-intelligence layer of Harness. It runs language servers for the
workspace so the agent can

- see compiler and linter diagnostics right after it edits a file, and
- navigate by meaning — definitions, references, types, outlines, renames —
  instead of by text search.

Everything is bounded (messages, caches, open documents, output), cancellable,
and tested offline against an in-process fake language server.

## Layers

| Module | What it does |
| --- | --- |
| `framing` | `Content-Length` framing with header and body limits. |
| `client` (`LspClient`) | One JSON-RPC connection to one server: lifecycle, document sync, diagnostics, requests. |
| `servers` (`ServerRegistry`) | Built-in server definitions, `PATH` discovery, `.harness/lsp.json`. |
| `roots` (`find_root`) | Project-root detection from marker files, bounded by the workspace. |
| `position` (`PositionEncoding`) | UTF-8 / UTF-16 / UTF-32 column conversion. |
| `manager` (`LspManager`) | Which servers run, for which roots; restarts; workspace-level queries. |
| `tools` (`lsp_tools`) | `harness_tools::Tool` implementations for the model. |

## Wiring it into a runtime

```rust
use std::{sync::Arc, time::Duration};
use harness_lsp::{LspManager, ManagerOptions, ServerRegistry, lsp_tools};

// Built-ins plus <workspace>/.harness/lsp.json (see the trust note below).
let registry = ServerRegistry::for_workspace(workspace.root())?;
let manager = Arc::new(LspManager::new(workspace.root(), registry, ManagerOptions::default())?);

// 1. Tools for the model.
for tool in lsp_tools(Arc::clone(&manager)) {
    tool_registry.register_shared(tool)?;
}

// 2. Post-edit hook: append to the result of write/edit/patch tools.
if let Some(summary) = manager.diagnostics_after_edit(&edited_path, Duration::from_secs(3)).await {
    tool_result.output.push_str("\n\n");
    tool_result.output.push_str(&summary);
}

// 3. On exit.
manager.shutdown().await;
```

Nothing starts until a file is touched. Dropping the last clone of the manager
kills any server still running.

### The post-edit hook

`diagnostics_after_edit(path, timeout) -> Option<String>` snapshots the errors
known before the call, syncs the file from disk, waits (at most `timeout`) for
its diagnostics to settle, and returns a summary of the errors that are new:

```text
LSP diagnostics: 2 new errors after editing src/lib.rs
src/lib.rs:12:9 error [rustc E0308] mismatched types
src/caller.rs:4:5 error [rustc E0425] cannot find function `api`
```

- Errors that merely moved to another line are not repeated; they are matched
  by file, source, code, and message.
- New errors in other files are included when the server was already running.
- It returns `None` when there is nothing new, and also when no server handles
  the file, the server is missing or restarting, or the wait times out. It never
  fails, so it is safe to call after every edit.
- The first check of a file has no baseline; all of its errors are listed and
  the header says so. Call `touch_file(path)` before an edit for an exact diff.
- The summary is capped by `ManagerOptions::max_summary_lines` (20) and
  `max_summary_bytes` (4 KiB).

## Tools

All positions are **1-based**, and columns count **characters**. Tools that
take a position accept either `line` + `column`, or a `symbol` name with an
optional `line` hint — the nearest whole-word occurrence is used.

| Tool | Arguments | Result |
| --- | --- | --- |
| `lsp_diagnostics` | `path?`, `severity?` (`error`/`warning`/`info`/`hint`, default `warning`), `limit?` | File: re-checked now. Directory or no path: what servers already know. Lines are `path:line:col severity [source code] message`, most severe first. |
| `lsp_definition` | position, `kind?` (`definition`/`type_definition`/`implementation`) | `path:line:col  <source line>` |
| `lsp_references` | position, `include_declaration?`, `limit?` | One location per line. |
| `lsp_hover` | position | Signature and docs as Markdown. |
| `lsp_symbols` | `path` (outline) or `query` (+ `path` hint) | Indented outline, or workspace matches. |
| `lsp_rename` | position, `new_name` | Preview of every edit. **Never writes.** |

Paths are validated through `harness_tools::Workspace`; the manager additionally
canonicalises them and refuses anything that resolves outside the workspace.
Output respects `ToolContext::max_output_bytes`.

A language server that is not installed, restarting, or erroring is not treated
as a tool failure: the tool answers with the reason and tells the model to fall
back to text search. Bad arguments, paths outside the workspace, cancellation
and timeouts are real `ToolError`s.

## Servers

Built in, matched by file extension, in priority order:

| Id | Command (first found on `PATH`) | Files | Root markers |
| --- | --- | --- | --- |
| `rust-analyzer` | `rust-analyzer` | `rs` | outermost `Cargo.toml`, `rust-project.json` |
| `typescript-language-server` | `typescript-language-server --stdio` | `ts` `tsx` `mts` `cts` `js` `jsx` `mjs` `cjs` | `tsconfig.json`, `jsconfig.json`, `package.json` |
| `pyright` | `basedpyright-langserver --stdio`, else `pyright-langserver --stdio` | `py` `pyi` | `pyproject.toml`, `pyrightconfig.json`, `setup.py`, `setup.cfg`, `requirements.txt`, `Pipfile` |
| `ruff` | `ruff server` | `py` `pyi` | `pyproject.toml`, `ruff.toml`, `.ruff.toml` |
| `gopls` | `gopls` | `go` | `go.work`, `go.mod` |
| `clangd` | `clangd --background-index` | `c` `h` `cc` `cpp` `cxx` `hh` `hpp` `hxx` `m` `mm` | outermost `compile_commands.json`, `compile_flags.txt`, `.clangd`, `CMakeLists.txt` |
| `jdtls` (best effort) | `jdtls` | `java` | outermost `pom.xml`, Gradle files, `.project` |
| `lua-language-server` | `lua-language-server` | `lua` | `.luarc.json`, `.luarc.jsonc`, StyLua / selene config |
| `zls` | `zls` | `zig` `zon` | `build.zig`, `zls.json` |
| `ruby-lsp` | `ruby-lsp` | `rb` `rake` `gemspec` `ru` | `Gemfile`, `.ruby-version` |

Several servers can handle one file (Python gets `pyright` and `ruff`):
diagnostics are merged, and navigation goes to the first server that advertises
the capability.

The project root is the nearest ancestor of the file containing a marker — or
the outermost one where noted, so a Cargo workspace shares one server — and is
never above the workspace root. Without a marker it is the workspace root.

### Configuration: `.harness/lsp.json`

```json
{
  "disabled": false,
  "servers": {
    "ruff": { "disabled": true },
    "rust-analyzer": {
      "initialization_options": { "check": { "command": "clippy" } },
      "env": { "RA_LOG": "error" }
    },
    "nil": {
      "command": ["nil"],
      "extensions": ["nix"],
      "root_markers": ["flake.nix"],
      "root_strategy": "outermost"
    }
  }
}
```

Each entry overrides the built-in with the same id, or defines a new server
(which then needs `command` and `extensions`). Fields: `disabled`, `command`
(program + args), `extensions` (a list, or a map of extension → language id),
`language_id`, `root_markers`, `root_strategy` (`nearest` / `outermost`),
`initialization_options`, `settings` (served via `workspace/configuration`),
`env`. Unknown fields are rejected. Top-level `"disabled": true` turns the whole
layer off.

> **Trust.** This file names commands to execute. `ServerRegistry::for_workspace`
> loads it unconditionally; a host that opens untrusted repositories should gate
> that call behind its workspace-trust decision and use `ServerRegistry::builtin()`
> otherwise. (Language servers themselves also run project code — build scripts,
> proc macros, plugins — so the same decision applies to enabling LSP at all.)

Discovery goes through the `CommandResolver` trait (`PathResolver` scans `PATH`)
and launching through `ServerLauncher` (`ProcessLauncher` spawns a child over
stdio). Both are injectable via `LspManager::with_parts`, which is how the tests
avoid depending on installed binaries, and how a host could sandbox servers.

## Behaviour worth knowing

**Diagnostics settle.** Servers publish several times per change (syntax, then
types, then lints). `wait_for_diagnostics(uri, version, debounce, timeout)`
resolves once a publication for that document version (or newer) has been
followed by `debounce` of silence. Publications without a version count only if
they arrived after the version was sent. A server that has announced work in
progress (`$/progress` begin without end — indexing, a build, `cargo check`) is
not considered settled until that work ends or the timeout passes, so a fast
"clean" syntax pass is not mistaken for the final answer. Servers that support
pull diagnostics (`textDocument/diagnostic`) are asked directly, and then given
the same chance to push the results of a background check.

**Timeouts are honoured without wasting start-up.** `touch_file_with_timeout`
and the edit hook return within their budget even when a server is still
initializing; the start continues on its own task, so the next call finds the
server running rather than launching it again.

**`didSave` is sent after every sync from disk,** because several servers only
run their full check on save (rust-analyzer's `cargo check`, for one).

**Position encoding.** The client offers `utf-8`, `utf-32`, `utf-16` and uses
what the server picks, defaulting to UTF-16. Columns are converted against the
text of the line in both directions — using the text the *server* has for open
documents — so emoji and CJK text do not shift positions.

**Sync honours capabilities.** Full-document sync; `didOpen`/`didClose`,
`didChange` and `didSave` are only sent if `textDocumentSync` asks for them, and
`includeText` is respected. At most `max_open_documents` (128) stay open per
server; the least recently used is closed.

**Servers never stall on us.** `workspace/configuration`,
`workspace/workspaceFolders`, `client/registerCapability`,
`window/workDoneProgress/create`, the `*/refresh` requests and
`window/showMessageRequest` are answered; `workspace/applyEdit` is declined;
anything else gets "method not found".

**Requests are cancelled for real.** A timeout, a cancelled token, or simply
dropping the future sends `$/cancelRequest` and frees the pending slot.

**Crashes and limits.** A crash is noticed when it happens. The next use of that
server restarts it once the backoff has passed (0.5 s, doubling, capped at
30 s); after 3 consecutive failures it is disabled for the session. A server
that stayed up for a minute gets a fresh budget. At most `max_servers` (6) run
at once; the least recently used is shut down gracefully. Server stderr is kept
in a 16 KiB ring buffer and its tail is included in failure messages and
`LspManager::server_status()`.

**Files.** Only UTF-8 regular files up to `max_file_bytes` (2 MiB) inside the
workspace are sent to servers. A deleted file is closed and its diagnostics
dropped on the next touch.

## Testing

```sh
cargo test -p harness-lsp
```

`src/test_support.rs` contains `FakeServer`, a scriptable language server that
speaks real LSP framing over `tokio::io::duplex`: per-method handlers, deferred
and out-of-order responses, server-initiated requests, diagnostics on sync,
and crashes. `FakeLauncher` plugs it into `LspManager`.

`tests/process.rs` covers the real child-process path with `/bin/sh` (Unix).

One test talks to a real rust-analyzer and is ignored by default:

```sh
cargo test -p harness-lsp --test rust_analyzer -- --ignored
```

## Not implemented

- Applying edits: `lsp_rename` and code actions are previews / listings only.
- Incremental text sync (full documents are sent), completion, formatting,
  semantic tokens, inlay hints, call hierarchy.
- Dynamic capability registration is acknowledged but not acted on, and
  `workspace/didChangeWatchedFiles` is not sent — servers learn about a change
  when the file is touched.
- Matching by file name (`Gemfile`, `Dockerfile`) rather than extension.
- Servers that publish diagnostics without a document version cannot be told
  apart from a late answer about the previous version; the debounce is the only
  protection there.
- A server is killed directly, not as a process group. After a graceful
  `shutdown()` servers clean up their own children; after a hard kill (drop, or
  a server ignoring `shutdown`) helper processes it spawned may linger briefly.
