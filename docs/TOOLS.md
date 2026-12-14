# Process, planning, web and Git tools

This page describes the tools in `harness-tools` that start processes, track a task list, fetch web pages, and work with Git. File and search tools are documented with their code.

Every tool takes a JSON object and rejects unknown fields. Every tool returns text for the model plus a structured JSON value for user interfaces. Output is bounded by `ToolContext::max_output_bytes`, and every tool stops when the call is cancelled.

None of this is an operating-system sandbox. A spawned command keeps the permissions of the user running Harness.

## What every spawned process gets

`bash`, `run_command`, the background tools and the Git tools all start processes through one runner (`src/shell.rs`), so they behave the same way:

- **Closed stdin.** A command that tries to read input sees end-of-file instead of hanging.
- **Scrubbed environment.** Variables whose names look like credentials are not inherited: names ending in `_API_KEY`, `_TOKEN`, `_SECRET`, `_PASSWORD`, `_PASSWD`, `_ACCESS_KEY`, `_PRIVATE_KEY` or `_CREDENTIALS`, and names containing `_SECRET_`. Matching ignores case. `EnvPolicy::allow("GH_TOKEN")` lets a named variable through.
- **Non-interactive defaults.** `CI=1`, `TERM=dumb`, `NO_COLOR=1`, `GIT_TERMINAL_PROMPT=0`, `PAGER=cat`, `GIT_PAGER=cat`, plus `HARNESS=1` and `HARNESS_WORKSPACE`.
- **Its own process group.** On timeout the whole group receives `SIGTERM`, then `SIGKILL` after a grace period of up to one second. Cancellation, and a tool call that is dropped mid-flight, kill the group immediately.
- **Bounded capture.** Output is read continuously so a child never blocks on a full pipe, but only the first and last part is kept. The dropped middle is replaced by `… [N bytes elided] …`.
- **A validated working directory.** `cwd` must be an existing directory inside the workspace; absolute paths, `..` escapes and symlinks that leave the workspace are refused.

A per-call `timeout_ms` is capped by the session's tool timeout. The command is stopped slightly before that cap so the partial output can still be returned.

On Windows, `bash` uses `cmd /D /S /C` and process trees are stopped with `taskkill /T /F`. This path compiles but is not exercised by the test suite; [PLATFORMS.md](PLATFORMS.md) lists every difference and known gap.

## Running commands

### `bash`

Runs a command line through `bash -lc` (or `sh -c` when `bash` is not on `PATH`). Pipes, redirections and `&&` work as usual.

| Argument | Meaning |
| --- | --- |
| `command` | Command line to run. Required. |
| `cwd` | Workspace-relative working directory. Defaults to the workspace root. |
| `timeout_ms` | Kill the command after this long. |

Standard output and standard error share one pipe, so the text is in the order the command wrote it. A non-zero exit, a fatal signal or a timeout is appended as a note such as `[exit code 2]`. These are successful tool calls that report a failed command; only invalid arguments, a refused directory, a spawn failure or cancellation are tool errors.

Structured output: `command`, `cwd`, `exit_code`, `signal`, `success`, `timed_out`, `timeout_ms`, `duration_ms`, `output_bytes`, `elided_bytes`, `lingering_children_killed`.

If the command exits but leaves a background child holding its output open, the child is killed so the call can return, and `lingering_children_killed` is set. Use `bash_background` for anything meant to keep running.

`bash -l` reads the user's profile, which supplies `PATH` entries from version managers but can also print text or export credentials again. `ShellConfig::new().login(false)` turns that off.

### `run_command`

Runs one executable with an exact argument list. No shell is involved, so nothing in the arguments is expanded or interpreted.

| Argument | Meaning |
| --- | --- |
| `command` | Executable name or path. Required. |
| `args` | Arguments, passed verbatim. |
| `cwd`, `timeout_ms` | As for `bash`. |

Standard output and standard error are captured separately, each keeping its own first and last part. Structured output adds `stdout_truncated` and `stderr_truncated`.

## Background processes

These four tools share one `BackgroundProcessRegistry`. Processes live until they exit, are killed, or the registry is dropped at the end of the session, which terminates everything still running. At most 16 processes run at once, and the 64 most recent finished ones are remembered.

| Tool | Arguments | Result |
| --- | --- | --- |
| `bash_background` | `command`, `cwd` | Starts the command and returns its `id` (`bg_…`) and `pid` without waiting. |
| `bash_output` | `id`, `filter`, `wait_ms` | Output produced since the previous `bash_output` call for that process, then a status line such as `[running]` or `[exited with code 0]`. |
| `bash_kill` | `id` | Stops the process and its descendants, then returns the remaining unread output and final status. Safe to repeat. |
| `bash_list` | none | One line per process: id, status, runtime, unread bytes, command. |

`bash_output` returns each byte once. Output is kept in a ring buffer (64 KiB per process by default); if the process writes more than that between reads, the oldest bytes are lost and the result says how many. If more is buffered than fits in one result, the rest stays for the next call and `remaining_bytes` says how much. `filter` is a regular expression applied per line; lines that do not match are discarded, not kept for later. `wait_ms` (at most 30 seconds) waits for new output or exit before returning.

## Task list

`todo_write` records the session's task list and `todo_read` returns it.

Each item has `content`, a `status` of `pending`, `in_progress` or `completed`, an optional `priority` of `low`, `medium` or `high`, and an `id`. Items without an `id` are numbered automatically. By default `todo_write` replaces the whole list; with `merge: true` it updates items by `id` and appends new ones.

A list is rejected, and the stored list left unchanged, if more than one item is `in_progress`, an `id` repeats, an item is empty, or it has more than 100 items.

Both tools return a checklist and the same data as JSON:

```text
Todos (1/3 completed)
[x] 1. Read the code
[~] 2. Write the fix (high)
[ ] 3. Run the tests
```

```json
{ "todos": [{ "id": "1", "content": "Read the code", "status": "completed" }],
  "counts": { "pending": 1, "in_progress": 1, "completed": 1 } }
```

## Web

### `web_fetch`

Fetches a URL with `GET` and returns its content as text.

| Argument | Meaning |
| --- | --- |
| `url` | Absolute `http://` or `https://` URL. Required. |
| `max_bytes` | Return at most this many bytes of text. |
| `raw` | Return HTML source instead of converting it. |

- **HTML** is converted to Markdown-like text by a small built-in converter (`src/html_text.rs`): headings, links (made absolute), lists, code blocks, quotes and simple tables are kept; `script`, `style`, `nav`, `head`, `svg`, `iframe` and similar elements are dropped.
- **Text, JSON and XML** are returned unchanged.
- **Binary content** is refused, whether declared by `Content-Type` or detected from the bytes.
- An HTTP error status is not a tool error: the status line and body are returned with `ok: false`.

Limits: 5 MiB downloaded, 30 seconds in total, 5 redirects. No cookies or credentials are sent, and URLs containing credentials are refused.

**Destination checks.** By default only public internet addresses can be contacted. Loopback, private, carrier-grade NAT, link-local, multicast, reserved and cloud-metadata addresses are refused, for IPv4 and IPv6, including IPv4 addresses embedded in IPv6 (IPv4-mapped, NAT64, 6to4). The check runs on the addresses the connection actually uses, inside the HTTP client's DNS resolver, so a name cannot pass a lookup and then resolve somewhere else. A host with any non-public address is refused entirely. Redirects are followed by hand, and every hop is checked the same way.

Proxy settings from the environment are ignored, because a proxy would resolve names itself and bypass the check.

`WebFetch::new().allow_host("localhost")` exempts one host, and `allow_private_addresses(true)` turns the check off. With the check off, the tool can reach anything the Harness host can reach.

## Git

All Git tools run with `--no-pager`, `-c core.pager=cat`, `GIT_TERMINAL_PROMPT=0` and without repository-location overrides from the environment. Values supplied by the model cannot become options: paths are resolved inside the workspace and passed after `--`, and revisions are rejected if they start with `-` or contain whitespace.

| Tool | Arguments | Result |
| --- | --- | --- |
| `git_status` | `path` | Branch and staged, unstaged and untracked changes. |
| `git_diff` | `path`, `staged` | Patch for unstaged or staged changes. |
| `git_log` | `max_count` (20, at most 200), `skip`, `rev`, `path` | Commits newest first, one line each, plus `hash`, `author_name`, `author_email`, `date`, `parents`, `refs`, `subject` per commit and `has_more`. |
| `git_show` | `rev` (`HEAD`), `path`, `stat` | A commit's message and patch, or a per-file summary with `stat: true`. `REV:path` prints a file at that revision. |
| `git_blame` | `path`, `start_line`, `end_line`, `rev` | Commit, author, date and summary for each line; at most 500 lines per call. |
| `git_branch` | `all` | Current branch or detached HEAD, and each branch's latest commit and upstream state. Read-only. |
| `git_commit` | `message`, `paths` | Commits the current contents of exactly the listed files or directories. |

`git_commit` stages the listed paths and commits them with `--only`, so anything else that is staged stays staged and out of the commit. The tool has no way to express `-a`, `--amend` or `--no-verify`: hooks always run, and a hook that rejects the commit is reported as the error. If the commit fails after staging, the listed paths remain staged.

## Command risk classification

`classify_command(line)` and `classify_argv(argv)` in `src/process_policy.rs` label a command before it runs, for use by approval logic. They do not run or block anything themselves.

| Risk | Meaning | Examples |
| --- | --- | --- |
| `ReadOnly` | Fully understood, and nothing that changes state was found. | `ls -la`, `git status`, `sed -n '1,20p' f` |
| `Mutating` | Changes files or local state in ordinary ways, or runs project code. | `mkdir out`, `cargo test`, `git commit -m x`, `echo x > f` |
| `Network` | Contacts another machine. | `curl …`, `git push`, `npm install` |
| `Unknown` | Could not be analysed, or runs code whose effect cannot be known. | `./script.sh`, `python x.py`, `if …; then …; fi` |
| `Destructive` | Hard-to-undo loss, privilege escalation, or executing downloaded code. | `rm -rf /`, `sudo …`, `git push --force`, `curl … \| sh` |

When a line has several parts, the riskiest wins, in the order `ReadOnly` < `Mutating` < `Network` < `Unknown` < `Destructive`. `reasons` lists what was noticed.

The shell parser handles pipelines, `&&`, `||`, `;`, `&`, subshells, `$(…)`, backticks, `<(…)`, environment prefixes and redirections, and looks inside `sh -c '…'`, `sudo`, `env`, `timeout`, `xargs` and similar wrappers. Control flow, function definitions, here-documents, arithmetic, `$'…'` quoting and a command name that is a variable or glob are all `Unknown`. So is any command the classifier does not recognise.

Things to know when using the verdict:

- It is a heuristic over the command text. It cannot see aliases, what a script or Makefile does, or what a variable will expand to.
- `ReadOnly` means "does not change anything", not "safe to show". `cat ~/.ssh/id_ed25519` is `ReadOnly`.
- It errs toward the riskier label. For example `git checkout release/1.2` is `Destructive`, because without `--` Git may treat the argument as a path and discard changes.
- After `cd` to somewhere outside the working directory, later commands that change files are `Unknown`, because their relative paths no longer mean what they appear to.

## Wiring

`standard_registry()` registers every tool above with a fresh `SessionToolState`. To share the background process registry and todo list with the rest of a session (for example to show the list in a UI, or to end processes when the session ends), build the state yourself:

```rust
let state = SessionToolState::new();
let mut registry = ToolRegistry::new();
for tool in session_tools(state.clone()) {
    registry.register_shared(tool)?;
}
// state.todos.items() and state.background.list() now reflect what the tools did.
```

`session_tools` returns `bash_background`, `bash_output`, `bash_kill`, `bash_list`, `todo_write` and `todo_read`. The other tools hold no session state and are registered directly.
