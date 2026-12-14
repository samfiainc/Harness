# Troubleshooting

Find the message you are seeing, or the symptom. Every message quoted here was produced by the binary while this guide was written. Where a problem is a defect rather than a mistake, the entry links to [known issues](KNOWN_ISSUES.md).

## First steps

```sh
harness doctor          # version, workspace, state directory, which providers are configured
harness -v run "…"      # more logging on standard error; -vv for more still
```

`RUST_LOG` takes a filter such as `harness_runtime=debug` when you want one area only. Logs always go to standard error, so they never mix with `--json` output.

To reproduce a problem without a model or network, script the model's turns; see [the offline provider](getting-started.md#the-offline-provider). A scripted reproduction is the most useful thing to attach to a bug report.

## Starting up

### `error: no model provider is configured. Set ANTHROPIC_API_KEY, OPENAI_API_KEY, or GEMINI_API_KEY, …`

No API key is set and no model was named. Export a key, or name a model that needs none (`-m ollama/<model>`), or use `--provider mock` to try things offline. `harness doctor` shows what Harness can see.

`harness config` shows the model, mode, rules, and sandbox that would be used in this directory and which settings files were read, without starting anything.

### ``error: provider `anthropic` is not configured: set ANTHROPIC_API_KEY to your API key``

The model you chose belongs to a provider with no key. The message names the variable. Check that it is exported in the shell that starts Harness, not only set.

### ``error: provider `ollama` needs a model: pass `--model ollama/<model-id>` or set HARNESS_MODEL``

Only `anthropic`, `openai`, `openai-responses`, and `gemini` have a built-in list to pick a default from. For any other provider, name the model.

### ``error: model `…` is not in the model catalog, so its provider is unknown``

A bare model name is only understood if the catalog lists it. Write it as `provider/model`.

### `error: Network: error sending request for url (http://127.0.0.1:11434/api/chat)`

The provider could not be reached. For Ollama this usually means the server is not running, or is somewhere else: set `OLLAMA_HOST`. `harness doctor` reports `ollama` as `ready` whether or not a server is running, because it needs no key.

### `error: unexpected argument '--provider' found`

Agent options belong to a subcommand. `harness --provider mock` is rejected; `harness tui --provider mock` works.

### `error: the terminal UI needs a terminal` / `error: interactive chat needs a terminal`

Standard input or output is not a terminal (a pipe, a CI job, an editor's task runner). Use `harness run "task"`, or `harness chat "first message"` for a single exchange.

### ``error: parse …/settings.json: unknown field `modle`, expected one of …``

A settings file has a misspelled key, a wrong type, or invalid JSON. Harness stops rather than guess. The message gives the file and position. JSON does not allow comments or trailing commas. See [configuration](configuration.md#mistakes-are-errors).

### ``error: invalid permission rule `bash(`: missing closing `)` ``

A rule from a flag or a settings file does not parse. See [rule syntax](permissions.md#syntax).

### `error: parse mock script …` / `error: Protocol: scripted provider has no response remaining`

Both concern `HARNESS_MOCK_SCRIPT`. The first means the file is not a JSON array of turns, or has an unknown key. The second means the run needed more model turns than the script contains: each tool-calling turn must be followed by another turn, and a context compaction uses one too.

## The agent will not do something

### `Permission denied: … this run is non-interactive so nobody can approve it`

The call needed approval and there was no terminal to ask. Pass `--mode accept-edits` or `--mode auto`, or an `--allow` rule for exactly what you want. With `--json` and `--stream-json` this is always the case, even in a terminal. See [when nobody can answer](permissions.md#when-nobody-can-answer).

`harness run` also prints `note: no terminal to approve tool calls: edits and commands will be refused` in this situation. It prints that even when your settings file or `HARNESS_MODE` already pre-approves; then the note is wrong and can be ignored. ([Known issue](KNOWN_ISSUES.md#the-no-terminal-note-is-printed-even-when-a-settings-file-pre-approves).)

### `Permission denied: plan mode is read-only; …`

The mode is `plan`. It may have come from a project's settings file or `HARNESS_MODE`; the first line of a run shows the mode in force. Allow rules do not widen plan mode.

### ``Permission denied: denied by rule `…` ``

A deny rule matched. It may be in your settings, the project's, or on the command line; the rule is quoted.

### `Permission denied: destructive command (…)` in `auto` mode

Commands classified as destructive ask in every mode. Add an explicit allow rule for the exact command if an unattended job needs it. See [command classification](permissions.md#command-classification).

### An allow rule is not being applied

- **The project is not trusted.** Look for ``note: ignoring N `allow` rule(s) from the project settings file`` at startup. Add the workspace to `trusted_projects` in your own settings. See [project trust](configuration.md#project-trust).
- **The command is chained.** An allow rule with a wildcard never matches a command containing `;`, `|`, `&`, `>`, `<`, backticks, or `$(`. That is deliberate. See [why](permissions.md#why-a-prefix-rule-never-covers-a-chained-command).
- **The text does not match exactly.** Patterns are case-sensitive, match the whole command, and see the command as the model wrote it, including a leading space or a full path to the program.
- **The mode is `plan`.**

### A deny rule is not stopping something

A deny rule is a pattern that must match the whole command line or path: `bash(touch*)` does not stop `ls && touch x`, and `write_file(*.env)` does not stop `PROD.ENV`. `apply_patch` and the destination of `move_file` cannot be matched by path at all. See [limits of deny rules](permissions.md#limits-of-deny-rules) for what to use instead.

### `unknown tool: …`

The model asked for a tool that is not offered in this session:

| Tool | Why it is missing |
| --- | --- |
| `run_command` | The sandbox is on; this tool would bypass it. The model should use `bash`. |
| `task` | `--no-subagents`, or `"subagents": false` in a settings file. |
| `lsp_*` | `--lsp` is not set, or `.harness/lsp.json` in a trusted project is invalid. |
| `mcp__server__tool` | The server is not running: untrusted, failed, disabled, `--no-mcp`, or `tools.deny`. Run `harness mcp list`. |
| `skill` | No skills were found. |

### `error: run stopped: the model repeated the same tool calls 6 times in a row`

The model was stuck in a loop and Harness ended the run. The session is intact. Resume it with a prompt that changes the approach, or start again with more context.

### The run exits with status 2

It reached `--max-steps` (default 200), or its last reply hit the output-token limit. With `--json`, `finish_reason` says which. Continue with `harness run "continue" --resume SESSION`. Status 2 is also what a mistyped flag gives; see [exit status](automation.md#exit-status).

## Project files are being ignored

### `note: ignoring …` lines at startup

The project is not in your `trusted_projects`, and its settings file asks for something that widens what runs. Each ignored item gets a note. [What needs trust](configuration.md#what-an-untrusted-project-can-and-cannot-do).

If you added the project and still see the notes, the path does not match. It must be the workspace directory itself, not a parent, and it is compared after resolving symlinks. Print it with `harness doctor`.

### `note: this project defines hooks in .harness/hooks.json; they are disabled until …`

Project hooks need trust, like allow rules.

### A hook never runs

- It is under `SessionStart`, `SubagentStop`, `PreCompact`, or `Notification`. Those are accepted and never fired. ([Known issue](KNOWN_ISSUES.md#four-hook-events-are-accepted-but-never-fire).)
- The event name or the JSON is wrong. Look for `extensions: warning: … unknown hook event` or `extensions: error: … hooks ignored: invalid JSON` when Harness starts.
- The `matcher` does not match the tool's name. Tool names are things like `write_file`, `edit_file`, `bash`.
- The script is not executable, or the path is wrong. Hooks run with the workspace as their directory; use `"$HARNESS_PROJECT_DIR"/…` for paths.

### A hook runs but does not block

A hook blocks only by exiting with status `2` or printing `{"decision": "block"}`. Any other failure, including a timeout (60 seconds by default) or a crash, is a warning and the action goes ahead. Look for `WARN hook warning` on standard error. See [hooks fail open](extending.md#hooks-fail-open).

### An instruction file, skill, or command is not picked up

- Harness reads the workspace directory only; it does not look in parent directories. Start it from the directory that holds `AGENTS.md` and `.harness/`.
- Startup prints `extensions: …` for every file it skipped, with the reason.
- Custom slash commands work in `harness chat` only, not in the terminal UI or `harness run`. ([Known issue](KNOWN_ISSUES.md#custom-slash-commands-do-not-work-in-the-terminal-ui).)
- A skill needs a `description` in its front matter.

## Sandbox

### `Operation not permitted` from a command

With `--sandbox` on, a command tried to write outside the workspace and its private temporary directory, or to read a denied credential path. The message names the path.

- A build tool's cache: add it with `--sandbox-writable DIR`, or point the tool at `$TMPDIR`. See [troubleshooting toolchains](sandbox.md#troubleshooting-toolchains).
- `/tmp/…`: the shared temporary directory is not writable. Use `$TMPDIR`.
- `.git/…` under `strict` or `read-only`: `.git` is read-only there. Commit with the `git_commit` tool, or use `workspace`.
- `~/.ssh`, `~/.aws`, `~/.npmrc`, and the rest of the [denied list](sandbox.md#denied-credential-paths): unreadable by design.

Some tools turn this into misleading advice of their own. npm suggests `sudo chown`; do not.

### `curl: (7) Failed to connect …` or name-resolution errors under `strict`

`strict` has no network at all, including loopback and DNS.

### `error: --sandbox Workspace cannot be enforced on this machine: sandbox unavailable: …`

The operating system's sandbox could not be set up, so Harness refused to start rather than run unconfined. On macOS this happens when Harness is itself inside a sandbox that forbids `sandbox-exec`. On Linux it means `bwrap` is missing or unprivileged user namespaces are disabled, which is common in containers. Run without `--sandbox`, or fix the platform. The `danger-full-access` in the message is not a flag.

### ``error: build the sandbox policy: writable_roots path `…` must be absolute``

`--sandbox-writable` and `sandbox_writable` need absolute paths to directories that exist. `~` is not expanded inside `settings.json`.

### The sandbox is on and the agent still changed a file outside what I expected

The sandbox confines shell commands. The file tools, the git tools, `web_fetch`, MCP servers, and language servers are not inside it. See [what is confined](sandbox.md#what-is-confined-and-what-is-not).

## Sessions and undo

### ``error: no session matches `…` `` / ``error: `…` matches N sessions; use more characters of the id``

Commands take a full session id or any prefix of one, as listed by `harness sessions`. The first message means no stored session starts with what you typed (check `--data-dir`); the second means several do, so type more of it.

### ``error: … is not a session id; use an id or id prefix from `harness sessions` ``

The argument is not made of hex digits. This usually means a title or a file name was passed where an id belongs.

### `error: session ses_… is in use by process … on … since …`

Another `harness` process has that session open: a run in another terminal, the terminal UI, or `harness serve`. Only one process uses a session at a time. Wait for it to finish, or `harness fork` the session and continue in the copy. A lock left by a process that died is taken over automatically.

### `error: no earlier session for … to continue`

`--continue` looks for a session whose workspace is exactly this directory. Run it from the same directory as before, or use `--resume ID`.

### `note: the previous run of this session was interrupted; continuing from its last saved state`

Harness was killed mid-run last time. The session has been repaired and is usable. The tool call that was in flight is marked as interrupted, so check what state it left things in.

### `error: checkpoint failed: rollback would overwrite later changes to …; inspect the files or use --force`

A file changed after the run you are rolling back. Nothing was restored. Look at the file; `--force` discards the later change. The same message appears if you roll back the same checkpoint twice, because the first rollback already changed the files.

### Rollback did not bring back a deleted or moved file

`delete_file` and `move_file` are not recorded in checkpoints, and neither is anything a shell command did. ([Known issue](KNOWN_ISSUES.md#delete_file-and-move_file-are-not-checkpointed).) Recover from git.

### `harness verify` says `INVALID`

- `MissingTerminal` and `MissingToolResult`: a run was killed before it finished. Expected after a crash, and it stays that way after the session is resumed.
- `SequenceMismatch`, `UndeclaredToolCall`, or `snapshot …` lines: `events.jsonl` or `session.json` was changed or damaged after it was written.
- `error: storage serialization failed`: a line of the log is not valid JSON, for example cut off by a full disk.

See [verify](sessions.md#verify).

### `warning: context compacted: N earlier messages summarised`

Not an error. The conversation outgrew the model's context window and the oldest part was summarised. The full transcript is still on disk. If the model has forgotten something it needs, tell it again. See [long sessions](sessions.md#long-sessions-pruning-and-compaction).

## MCP and language servers

### ``mcp: NAME [stdio] needs trust (run `harness mcp trust NAME`)``

A server defined by the project has not been approved, or its definition changed since you approved it. Run the command it names. `harness mcp list` says `needs trust` even for a project in `trusted_projects`, where the server does start. ([Known issue](KNOWN_ISSUES.md#harness-mcp-list-ignores-trusted_projects).)

### `NAME [stdio] failed: MCP server failed to start: could not run "…": No such file or directory`

The command is not installed, or not on the `PATH` Harness was started with. An absolute path in the definition avoids the question.

### ``NAME [invalid] failed: `…`: environment variable X is not set; …``

The definition uses `${X}` and the variable is not exported. Export it, or give a default with `${X:-value}`.

### An MCP server works when run by hand but fails under Harness

It probably needs an environment variable. Servers do not inherit Harness's environment; pass what they need in the definition's `env` block. `harness mcp list` shows the end of a failed server's standard error.

### ``lsp_… could not get an answer from a language server: …``

The tool tells you why: no server is configured for that file type, the server is not installed, or it failed to start (its error output is included). Install the server, or let the model fall back to text search, which it is told to do.

### No diagnostics appear after edits

`--lsp` must be on, a server for the file type must be installed, and the server must answer within three seconds. A large project that is still indexing will often miss the first few edits.

## The HTTP API

### `error: refusing to serve on non-loopback address … without an auth token`

Set `HARNESS_SERVER_TOKEN`, or bind `127.0.0.1`.

### `401 unauthorized` / `401 invalid_token`

The server was started with a token. Send `Authorization: Bearer <token>`.

### `403 host_not_allowed` / `403 origin_not_allowed`

The request's `Host` is not `localhost`/`127.0.0.1`/`[::1]` (add your name to `HARNESS_SERVER_ALLOWED_HOSTS`), or it came from a browser page whose origin is not in `HARNESS_SERVER_ALLOWED_ORIGINS`.

### `409 session_busy`

That session already has an active run. Wait, cancel it, or use another session. `409 session_locked` is the same situation across processes: a `harness run` or the terminal UI has the session open.

### A run stays `running` for ever

It is probably waiting for an approval. `GET /v1/sessions/{id}/approvals` lists pending calls. Runs started by sub-agents cannot ask and are refused instead, so this applies to the main agent only.

## The terminal UI

### The screen is garbled

`Ctrl+L` redraws. If the terminal is left in a bad state after a hard kill, run `reset`.

### I cannot select text

The UI captures the mouse. Hold `Shift` (or `Option` in iTerm2 and Terminal.app) while dragging, or start with `--no-mouse`.

### `Shift+Enter` sends instead of adding a line

Your terminal cannot distinguish it from `Enter`. Use `Alt+Enter`, `Ctrl+J`, or end the line with `\`.

### `/model NAME` or `/compact` says "not available"

Those commands are listed but not implemented yet. There is also no `/mode`; restart with `--mode … --continue`. See [what the terminal UI does not have](tui.md#what-the-terminal-ui-does-not-have).

## Reporting a problem

Include:

1. `harness --version` and `harness doctor` output. It prints the names of the variables that are set, not their values, and the base URLs in use.
2. The exact command, and the settings files involved.
3. A scripted reproduction if you can make one, in the style of [known issues](KNOWN_ISSUES.md).
4. If a session is involved, `harness export SESSION --events -o session.md`. Exports are redacted, but read the file before sharing it.
