# Platforms

Harness is developed on macOS. This page says, per platform, what has actually run, what has only been compiled, and what is known not to work. "Tested" below always means "the test suite ran and passed on that operating system"; nothing here is inferred from another platform.

## Status at a glance

| | macOS (aarch64) | Linux (x86-64) | Windows (x86-64) |
| --- | --- | --- | --- |
| Compiles | yes | type-checked only | type-checked; test binaries linked, never run |
| `clippy -D warnings`, all targets | yes | yes (cross) | yes (cross) |
| Test suite executed | **yes**, about 2,000 tests | **no** | **no** |
| Shell tools (`bash`, `run_command`, background) | tested | same code as macOS, not run | implemented, never run |
| OS sandbox | Seatbelt, tested | bubblewrap, never run | none; confining levels are refused |
| Hooks | tested | not run | implemented, never run |
| MCP stdio servers, language servers | tested against scripted servers | not run | implemented, never run |
| TUI | tested (state, render, pseudo-terminal) | not run | compiles; never run |
| Release build | built locally | defined in `release.yml`, not verified here | defined in `release.yml` (`x86_64-pc-windows-msvc`), not verified here |

The CI workflow that used to run the suite on `ubuntu-latest` and `windows-latest` is currently disabled, so the Linux and Windows columns are not backed by any test run. The last runs before it was disabled failed on both; the causes found since are listed under [History](#history).

## How each column is verified

All commands run from the repository root on a macOS host.

**macOS**: the real thing.

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

**Windows**: type-check and lint every crate, including tests, for `x86_64-pc-windows-gnu`. This needs the Rust target and a MinGW-w64 C compiler (`brew install mingw-w64`), because `ring` and the tree-sitter grammars compile C.

```sh
rustup target add x86_64-pc-windows-gnu
cargo clippy --target x86_64-pc-windows-gnu --workspace --all-targets -- -D warnings
cargo test   --target x86_64-pc-windows-gnu --workspace --no-run   # links the test binaries
```

The release target is `x86_64-pc-windows-msvc`, for which there is no C compiler here. It is linted with the stand-in compiler described under Linux below:

```sh
rustup target add x86_64-pc-windows-msvc
CC_x86_64_pc_windows_msvc="$PWD/scripts/typecheck-stub-cc.sh" \
AR_x86_64_pc_windows_msvc="$PWD/scripts/typecheck-stub-cc.sh" \
    cargo clippy --target x86_64-pc-windows-msvc --workspace --all-targets -- -D warnings
```

Together these prove that every `#[cfg(windows)]` and `#[cfg(not(unix))]` branch type-checks for both Windows toolchains and links for the GNU one. It proves nothing about behaviour: no Windows binary has been executed.

**Linux**: type-check and lint for `x86_64-unknown-linux-gnu`. There is no Linux C cross-compiler on the development machine, so the C-backed crates are given a stand-in compiler that only creates empty output files. That is enough for `cargo check` and `cargo clippy`, which never link, and for nothing else.

```sh
rustup target add x86_64-unknown-linux-gnu
CC_x86_64_unknown_linux_gnu="$PWD/scripts/typecheck-stub-cc.sh" \
AR_x86_64_unknown_linux_gnu="$PWD/scripts/typecheck-stub-cc.sh" \
    cargo clippy --target x86_64-unknown-linux-gnu --workspace --all-targets -- -D warnings
```

Everything that is not `target_os`-specific is shared between macOS and Linux (`#[cfg(unix)]`), so the macOS test run exercises most of the Linux code paths. The exceptions are the bubblewrap backend and its integration tests (`crates/harness-sandbox/tests/bubblewrap.rs`), which are `target_os = "linux"` only and have never run.

### Per-crate result

Every crate passes all three lint commands above. On macOS every crate's tests pass.

| Crate | macOS tests | Linux clippy | Windows clippy | Tests compiled out on Windows |
| --- | --- | --- | --- | --- |
| `harness` | pass | pass | pass | CLI cases that script a POSIX shell (hooks, MCP server, `bash` tool, Ctrl+C) |
| `harness-core` | pass | pass | pass | one non-UTF-8 path case |
| `harness-context` | pass | pass | pass | none |
| `harness-provider` | pass | pass | pass | none |
| `harness-tools` | pass | pass | pass | everything that spawns `sh`, `sleep` or `kill`; symlink escapes; the sandboxed shell |
| `harness-runtime` | pass | pass | pass | the path-rule policy unit tests (they spell absolute paths the POSIX way) |
| `harness-sandbox` | pass | pass | pass | all policy, profile and backend unit tests except the pass-through backend; every integration test |
| `harness-ext` | pass | pass | pass | hook process tests; symlink confinement cases |
| `harness-mcp` | pass | pass | pass | stdio process tests, the manager cases that start a shell server, one file-mode case |
| `harness-lsp` | pass | pass | pass | real-process client tests; executable-bit and symlink cases |
| `harness-server` | pass | pass | pass | none |
| `harness-tui` | pass | pass | pass | none (two file-mode assertions are skipped) |
| `harness-eval`, `harness-eval-swe`, `harness-eval-terminal` | pass | pass | pass | every case that runs a command; symlink cases |

A test that is compiled out on Windows has no Windows equivalent yet. The remaining Windows tests are pure logic (parsers, renderers, protocol handling against in-memory fakes) and file-system tests on temporary directories. Many of them contain POSIX-looking path strings as opaque data; whether any of them trips over Windows path rules is unknown until the suite runs there. Known suspects: language-server tests that publish `file:///outside/x.rs` (not a valid Windows file URI).

## Behaviour that differs by platform

### Paths

- **Canonical paths.** Every canonicalization goes through `dunce`, so on Windows the workspace root is `C:\repo`, not the `\\?\C:\repo` that `std::fs::canonicalize` returns. `cmd.exe` cannot start in a `\\?\` directory, language servers answer with `file:///C:/...` URIs that would never compare equal to it, and it would otherwise end up in transcripts and trust stores. Paths too long for the classic form (about 260 characters) keep the `\\?\` prefix; with such a workspace root the `bash` tool will not start in the right directory.
- **Paths shown to the model** are workspace-relative with forward slashes on every platform (`Workspace::display_path`, search, glob, list, tree, repo map, fuzzy suggestions, checkpoint manifests). Tools accept either separator on Windows.
- **What `Workspace::resolve` refuses.** Everywhere: absolute paths, `..` escapes, and symlinks leading out of the workspace. On Windows additionally: drive-relative paths (`C:file`), rooted paths (`\file`), UNC and device paths, device names in any directory and with any extension (`NUL`, `con.txt`, `COM1`), components ending in a dot or a space, and components containing a colon (alternate data streams, `file.txt::$DATA`). Win32 silently maps all of the latter to a different file than the name suggests. On Unix those are ordinary file names and stay usable.
- **Case-insensitive file systems** (the default on macOS and Windows). Escape checks compare canonical paths, which carry the on-disk spelling, so `SRC/../..` tricks do not get past them. Anything that compares path *text* does not know two spellings are one file:
  - Permission rules such as `edit_file(secrets/**)` resolve dot segments before matching, so `./secrets/key` and `a/../secrets/key` are covered. Letter case is not folded and `\` is not treated as a separator: `Secrets/key` on a case-insensitive filesystem and, on Windows, `secrets\key` are still different strings. **Do not rely on a path `deny` rule as the only protection for a file** on macOS or Windows.
  - Per-file edit locks and checkpoints are keyed by resolved path, so two spellings of one file are locked and snapshotted separately.
- **8.3 short names** (`GIT~1` for `.git`) are not normalised.

### Processes

| | Unix | Windows |
| --- | --- | --- |
| Shell for `bash` and hooks | `bash -lc`, or `sh -c` when there is no bash; hooks use `/bin/sh -c` | `cmd /D /S /C "<line>"` |
| Unit of termination | process group (`process_group(0)`) | process tree, found by `taskkill /T` |
| Graceful stop | `SIGTERM`, then `SIGKILL` after up to 1 s | none: `taskkill /F` immediately |
| Output order of stdout and stderr in `bash` | exact (one shared pipe) | approximate (two pipes, interleaved on arrival) |
| `signal` in tool results | the signal number | always `null` |
| Program lookup for `run_command` and MCP servers | the system's | `PATH` × `PATHEXT`, so `.cmd` and `.bat` shims such as `npm` and `npx` are found |

- **Unix kills use the `kill` program**, because the code base forbids `unsafe` and the standard library cannot signal a process group. A system without `kill` on `PATH` (some minimal containers) cannot stop grandchildren; the direct child is still killed.
- **No reader can block forever.** After a process ends or is killed, its output readers get 250 ms; if a descendant still holds the pipes, the group is killed and the readers get another 250 ms before being abandoned. This is the mechanism behind the Linux fix described under History, and it is tested on macOS with an explicit background child.
- **Windows leaks grandchildren whose parent already exited.** `taskkill /T` walks parent-child links from a live process. A command that starts a background process and exits (`start /b server.exe`) leaves that process running: the tool call returns, because the readers are abandoned after the grace period, but nothing can find the orphan any more. The fix is to put each command in a Job Object, which needs either `unsafe` or a new dependency and has not been done.
- **MCP stdio servers and language servers** are killed as a single process on every platform. A wrapper such as `npx` leaves its child to notice the closed pipe and exit on its own, which well-behaved servers do.
- **`cmd` is not a POSIX shell.** Hooks, custom commands and anything else written for `sh` do not run on Windows unless they are written for `cmd`. The command-risk classifier parses POSIX shell syntax only; how well its verdicts fit `cmd` lines has not been examined.
- **The evaluation runner in `harness-eval`** kills only the direct child on every platform. Its output goes to files, so nothing can hang, but a grandchild can outlive a timed-out step.

### Files

- **Atomic replace.** State files (session snapshots, recovery markers, approval state, migrations, the MCP trust store, prompt history) and every file a tool edits are written to a temporary file in the same directory and renamed into place through `harness_core::replace_file`. On Windows a rename fails while another process has the destination open without share-delete, which virus scanners and indexers do briefly; the rename is retried for about 300 ms before failing. Temporary files are removed when the write fails. A crash between write and rename leaves a `*.tmp` file behind, which is never read back and is not cleaned up automatically.
- **Read-only files.** Edits replace a read-only file on both families (on Windows the attribute is lifted for the replace and the new file carries it again).
- **Directory fsync** after a replace happens on Unix only; Windows has no equivalent.
- **Private files.** The trust store and prompt history are created with mode `0600` on Unix. On Windows they inherit the directory's ACL.
- **The evaluation crates** (`harness-eval*`) write their artifacts with a plain rename, without the retry, and two of them use a fixed temporary name that is left behind when the write fails.
- **Line endings.** `.gitattributes` forces LF in the working tree on every platform. No fixture depends on CRLF; `git ls-files --eol` reports every tracked file as `i/lf w/lf`.

### Sandbox

| Level | macOS | Linux | Windows |
| --- | --- | --- | --- |
| `off` | runs unconfined | runs unconfined | runs unconfined |
| `workspace`, `strict`, `read-only` | Seatbelt (`sandbox-exec`) | bubblewrap (`bwrap`), needs unprivileged user namespaces | **refused**; Harness does not fall back to running unconfined |

### Terminal

- Suspend (`Ctrl+Z`) and the `SIGTERM`/`SIGHUP` handlers that restore the terminal exist on Unix only. On Windows `Ctrl+Z` shows a notice and nothing else happens; closing the console window does not run the terminal restore.
- `SIGCONT` is assumed to be 18 on Linux, which is right for x86-64, arm64 and RISC-V and wrong for MIPS, SPARC and Alpha.

## History

The last CI runs before the workflow was disabled failed for these reasons.

- **Linux: background-process tests timed out.** `sh` there is dash, which forks `sleep` where bash execs it. Killing the shell left `sleep` holding the output pipes, so the readers, and with them `kill`, never finished. Every spawn in `harness-tools` (the shell tools, `run_command`, background processes, the Git tools), hooks, the sandbox runner and the Terminal-Bench verifier now leads its own process group, kills address the group, and readers are bounded as described above. `background::tests::kill_and_cancellation_return_promptly_despite_a_forked_grandchild` reproduces the dash process tree with any shell.
- **Windows: tests assumed a POSIX shell.** Those are now compiled out there (see the table above).
- **Windows: `\\?\` paths**, `cmd` quoting, a directory `fsync` that Windows rejects (writing a recovery marker always failed), `.cmd` program lookup, and device names in workspace paths. Each is fixed in code; none of the fixes has run on Windows.

## Closing the gap

In order of value:

1. Re-enable the CI matrix and fix what the first real Linux and Windows runs find.
2. Run the bubblewrap integration tests on a Linux runner with user namespaces.
3. Windows Job Objects for process-tree containment.
4. Windows equivalents for the compiled-out process tests (a `cmd` or PowerShell fixture set).
5. Finish path normalisation for permission rules: dot segments (`./x`, `a/../x`) are resolved before matching, but letter case on case-insensitive filesystems and `\` separators on Windows are not.
