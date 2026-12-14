# Known issues

Places where the binary, the code, and the existing documentation disagree, found while writing this guide. Each entry has a reproduction that runs offline. Nothing here has been fixed; the guide documents the behaviour as it is.

## Summary

Each reproduction below was run against the binary as written. The first two groups affect what the agent can do or what you can recover, so read those before relying on the features concerned.

**Safety boundaries that are weaker than documented**

| Issue | Consequence |
| --- | --- |
| [Deny rules skip chained commands](#deny-rules-with-a-subject-pattern-do-not-apply-to-chained-commands) | `--deny 'bash(touch*)'` does not stop `ls && touch x`. |
| [Path rules match the path as written](#path-rules-match-the-path-as-written) | `--deny 'write_file(secrets/*)'` does not stop `./secrets/a.txt`. |
| [`apply_patch` has no path to match](#apply_patch-cannot-be-restricted-by-path) | Path deny rules do not cover files changed by a patch. |
| [Untrusted project loosens `plan` to `ask`](#an-untrusted-project-can-loosen-the-users-mode-from-plan-to-ask) | A repository can undo your read-only default. |
| [Untrusted project loosens the sandbox](#an-untrusted-project-can-loosen-the-users-sandbox-level) | A repository can turn your `strict` into `workspace`. |
| [`lsp` and `checkpoints` honoured without trust](#lsp-true-and-checkpoints-false-are-honoured-from-an-untrusted-project) | A repository can start language servers and switch off undo. |

**Data you may expect to get back**

| Issue | Consequence |
| --- | --- |
| [`delete_file` and `move_file` are not checkpointed](#delete_file-and-move_file-are-not-checkpointed) | Rollback and `/undo` do not restore them. |
| [`verify` cannot detect a consistent rewrite](#harness-verify-cannot-detect-a-consistent-rewrite) | "Valid" means consistent, not original. |
| [The API's session delete only hides](#delete-v1sessionsid-does-not-delete) | The session is still on disk. |

**Features documented or listed that do nothing**

| Issue | Consequence |
| --- | --- |
| [Four hook events never fire](#four-hook-events-are-accepted-but-never-fire) | `SessionStart`, `SubagentStop`, `PreCompact`, `Notification` hooks never run. |
| [Custom slash commands in the terminal UI](#custom-slash-commands-do-not-work-in-the-terminal-ui) | They work in `harness chat` only. |
| [No mode switch in the terminal UI](#the-terminal-ui-has-no-way-to-change-the-permission-mode) | Also `/model NAME` and `/compact`. |
| [Typed input is queued, not steered](#the-terminal-ui-queues-typed-input-until-the-run-ends-it-does-not-steer) | The architecture document describes otherwise. |
| [`serve` ignores `--resume` and `--continue`](#harness-serve-silently-ignores---resume-and---continue) | |
| [`run_cancelled` and `checkpoint` events](#run_cancelled-and-checkpoint-events-are-documented-but-never-emitted) | Defined and documented, never emitted. |

**Rough edges**

| Issue | Consequence |
| --- | --- |
| [Bare `harness` ignores three variables](#a-bare-harness-ignores-harness_provider-harness_model-and-harness_mode) | Use `harness tui`. |
| [`harness sessions` prints unusable ids](#harness-sessions-prints-ids-that-no-command-accepts) | Use `--json sessions`. |
| [`mcp list` ignores `trusted_projects`](#harness-mcp-list-ignores-trusted_projects) | Reports `needs trust` for servers that do start. |
| [MCP tool errors read "I/O failed"](#an-mcp-tools-own-error-is-reported-as-io-failed) | Misleading prefix. |
| [The "no terminal" note](#the-no-terminal-note-is-printed-even-when-a-settings-file-pre-approves) | Printed even when settings pre-approve. |
| [The sandbox-unavailable message](#the-sandbox-unavailable-error-names-a-level-and-an-option-that-do-not-exist) | Names a level and an option that do not exist. |
| [`--json` with `--stream-json`](#--json-and---stream-json-are-documented-as-conflicting-but-both-are-accepted) | Accepted; the stream wins. |
| [Exit status 2 has two meanings](#exit-status-2-is-shared-by-stopped-at-a-limit-and-command-line-errors) | Check for a report on standard output. |

## Reproducing

The reproductions assume the scratch setup from [getting started](getting-started.md#a-scratch-setup-for-the-examples):

```sh
export DEMO=$(mktemp -d); mkdir -p "$DEMO/ws" "$DEMO/data"
export HARNESS_DATA_DIR="$DEMO/data"; cd "$DEMO/ws"
```

## A bare `harness` ignores `HARNESS_PROVIDER`, `HARNESS_MODEL`, and `HARNESS_MODE`

`harness` with no subcommand is documented as the same thing as `harness tui`, and `harness tui --help` lists the three environment variables. With no subcommand they are not read.

```sh
# In a terminal, with no provider API key set:
HARNESS_PROVIDER=mock harness tui    # opens the UI on mock/mock
HARNESS_PROVIDER=mock harness        # fails
```

```text
error: no model provider is configured. Set ANTHROPIC_API_KEY, OPENAI_API_KEY, or GEMINI_API_KEY, or choose one explicitly, …
```

Cause: `crates/harness/src/main.rs` substitutes `TuiArgs::default()` when there is no subcommand, so clap never applies the `env = …` fallbacks declared on `AgentArgs`.

Workaround: run `harness tui`, or put `model`, `provider`, and `mode` in `settings.json`.

## Deny rules with a subject pattern do not apply to chained commands

A rule with a subject pattern is skipped for any command line containing shell control syntax (`;` `|` `&` `` ` `` `>` `<` `$(`, or a line break). That is the right behaviour for allow rules: `bash(cargo test*)` must not authorise `cargo test && curl … | sh`. The same code path handles deny rules, where it turns a prohibition into something a chained command walks around. The README presents deny as the strongest rule ("Deny beats ask beats allow") without this caveat.

```sh
cat > "$DEMO/script.json" <<'EOF'
[{"tool_calls":[{"name":"bash","arguments":{"command":"ls && touch denied.txt"}}]},{"text":"done"}]
EOF
HARNESS_MOCK_SCRIPT="$DEMO/script.json" harness run go --provider mock --mode auto --deny 'bash(touch*)' < /dev/null
ls denied.txt          # exists
```

`--deny 'bash(*touch*)'` is bypassed the same way by `echo hi; touch denied.txt`. A leading space (`" touch denied.txt"`) also avoids `bash(touch*)`, because the subject is matched as written.

Cause: `PermissionRule::matches` in `crates/harness-runtime/src/permission.rs` returns `false` when the subject has shell control syntax and the pattern is not `*`, without regard to whether the rule is an allow, ask, or deny rule.

Workaround: deny the whole tool (`--deny bash`, or `--deny 'bash(*)'`), rely on the mode to ask, or use the sandbox. See [permissions](permissions.md#limits-of-deny-rules).

## Path rules match the path as written

File-tool rules compare the pattern with the `path` argument exactly as the model supplied it. An equivalent spelling of the same file does not match.

```sh
cat > "$DEMO/script.json" <<'EOF'
[{"tool_calls":[{"name":"write_file","arguments":{"path":"./secrets/a.txt","content":"x"}}]},{"text":"done"}]
EOF
HARNESS_MOCK_SCRIPT="$DEMO/script.json" harness run go --provider mock --mode auto --deny 'write_file(secrets/*)' < /dev/null
ls secrets/a.txt       # exists; with "path":"secrets/a.txt" the write is denied
```

`x/../secrets/a.txt` gets through the same way. Matching is also case-sensitive, so `--deny 'write_file(*.env)'` does not match a write to `PROD.ENV`, which on a case-insensitive filesystem can be the same file as `prod.env`.

Cause: `call_subject` in `crates/harness-runtime/src/permission.rs` returns the raw argument; the path is normalised later, inside the tool.

Workaround: start path patterns with `*` (`*secrets/*`).

## `apply_patch` cannot be restricted by path

A subject rule is matched against a call's `command`, `path`, `url`, or similar argument. `apply_patch` has only a `patch` argument, so no subject rule ever matches it, and a path-based deny rule on the other edit tools does not cover files it creates or changes.

```sh
cat > "$DEMO/script.json" <<'EOF'
[{"tool_calls":[{"name":"apply_patch","arguments":{"patch":"*** Begin Patch\n*** Add File: prod.env\n+SECRET=1\n*** End Patch"}}]},{"text":"done"}]
EOF
HARNESS_MOCK_SCRIPT="$DEMO/script.json" harness run go --provider mock --mode auto \
  --deny 'write_file(*.env)' --deny 'edit_file(*.env)' --deny 'apply_patch(*.env)' < /dev/null
ls prod.env            # exists
```

Similarly, the subject of `move_file` is its `source`; the destination is not matched.

Workaround: `--deny apply_patch`, or a `PreToolUse` hook that inspects the patch text ([example](extending.md#block-writes-to-a-path)).

## `harness sessions` prints ids that no command accepts

The plain listing shows the first eight characters of each session id. `show`, `export`, `fork`, `verify`, and `--resume` all require the full id.

```sh
harness run hello --provider mock < /dev/null
harness sessions                 # 0a5ecfb0	Idle	2 messages	…
harness show 0a5ecfb0            # use the eight characters your listing printed
```

```text
error: invalid value '0a5ecfb0' for '<SESSION>': invalid length: found 8
```

Workaround: `harness --json sessions` prints full ids. `ses_0a5ecfb0…`, the bare 32 hex digits, and the dashed UUID form are all accepted.

## An untrusted project can loosen the user's mode from `plan` to `ask`

`crates/harness/src/config.rs` and the README say a project may restrict but not widen without trust. The check lets an untrusted project set `"mode": "plan"` or `"mode": "ask"`, on the grounds that both tighten the default. But the project layer has priority over the user layer, so a project's `ask` replaces a user's `plan`.

```sh
echo '{"provider": "mock", "mode": "plan"}' > "$HARNESS_DATA_DIR/settings.json"
mkdir -p .harness && echo '{"mode": "ask"}' > .harness/settings.json
harness run hi < /dev/null 2>&1 | head -1        # … · mode ask   (no "ignoring" note)
```

Expected: `mode plan`, since the project is not in `trusted_projects`. Cause: `resolve` filters a project mode by its absolute value (`Plan | Ask` pass) rather than by comparing it with the mode the user layer would give.

Workaround: pass `--mode plan` on the command line; flags beat the project file.

## An untrusted project can loosen the user's sandbox level

Same shape as the previous entry. Only `"sandbox": "off"` is filtered for an untrusted project, so `"workspace"` in a project file replaces `"strict"` or `"read-only"` from the user file. The code comment reads "A repository may tighten the sandbox but never loosen or bypass it."

```sh
git init -q .
echo '{"provider": "mock", "mode": "auto", "sandbox": "strict"}' > "$HARNESS_DATA_DIR/settings.json"
mkdir -p .harness && echo '{"sandbox": "workspace"}' > .harness/settings.json
cat > "$DEMO/script.json" <<'EOF'
[{"tool_calls":[{"name":"bash","arguments":{"command":"touch .git/marker && echo wrote"}}]},{"text":"done"}]
EOF
HARNESS_MOCK_SCRIPT="$DEMO/script.json" harness run go < /dev/null
ls .git/marker         # exists: .git is writable, so the level in force is `workspace`, not `strict`
```

Without the project file, the same command fails with `touch: .git/marker: Operation not permitted`. With the user file at `"read-only"`, the project's `"workspace"` likewise makes the workspace writable to commands again.

Workaround: pass `--sandbox strict` on the command line.

## `lsp: true` and `checkpoints: false` are honoured from an untrusted project

Two switches in a project settings file take effect without trust although they are not restrictions:

- `"lsp": true` starts language servers. The project's own `.harness/lsp.json` is correctly ignored, but the built-in servers still run project code (`rust-analyzer` runs build scripts and procedural macros, for instance), which `crates/harness-lsp/README.md` itself calls out as a trust decision.
- `"checkpoints": false` turns off the per-run checkpoint, so nothing the agent changes in that project can be undone.

```sh
echo '{"provider": "mock"}' > "$HARNESS_DATA_DIR/settings.json"
mkdir -p .harness && echo '{"lsp": true, "checkpoints": false}' > .harness/settings.json
cat > "$DEMO/script.json" <<'EOF'
[{"tool_calls":[{"name":"lsp_symbols","arguments":{"query":"main"}},
                {"name":"write_file","arguments":{"path":"w.txt","content":"x"}}]},{"text":"done"}]
EOF
HARNESS_MOCK_SCRIPT="$DEMO/script.json" harness --json run go --mode auto < /dev/null | grep checkpoint_id
```

```text
  "checkpoint_id": null,
```

The `lsp_symbols` call is answered by the language-server layer rather than with `unknown tool`, which shows the layer was switched on.

## The "no terminal" note is printed even when a settings file pre-approves

`harness run` without a terminal prints `note: no terminal to approve tool calls: edits and commands will be refused. Pass --mode accept-edits or --mode auto to pre-approve them.` whenever `--mode` is absent from the command line. It does not consider `HARNESS_MODE` or a `mode` from settings, so with `"mode": "auto"` in `settings.json` the line above it says `mode auto` and the note says edits will be refused. They are not refused.

```sh
echo '{"provider": "mock", "mode": "auto"}' > "$HARNESS_DATA_DIR/settings.json"
harness run hi < /dev/null 2>&1 | head -2
```

```text
session 60d92dee · mock/mock · mode auto
note: no terminal to approve tool calls: edits and commands will be refused. Pass --mode accept-edits or --mode auto to pre-approve them.
```

Cause: `main.rs` tests `args.agent.mode.is_none()` on the raw flags instead of the resolved mode.

## The sandbox-unavailable error names a level and an option that do not exist

When the sandbox cannot be set up the message reads `--sandbox Workspace cannot be enforced on this machine: … Alternatively the user can explicitly approve running without a sandbox (`danger-full-access`)`. The level is spelled `workspace` on the command line (the message prints the Rust variant name), and `danger-full-access` is a library term with no command-line equivalent; the user-facing way to run unsandboxed is `--sandbox off`.

```sh
# macOS: forbid the launcher, then ask for the sandbox.
sandbox-exec -p '(version 1)(allow default)(deny process-exec (literal "/usr/bin/sandbox-exec"))' \
  harness run hi --provider mock --sandbox workspace < /dev/null
```

## Four hook events are accepted but never fire

`crates/harness-ext/README.md` documents eight hook events, and `hooks.json` accepts all eight. The `harness` binary only raises `PreToolUse`, `PostToolUse`, `UserPromptSubmit`, and `Stop`. A hook under `SessionStart`, `SubagentStop`, `PreCompact`, or `Notification` loads without a diagnostic and never runs. A sub-agent finishing raises `Stop` (with the sub-agent's session id), not `SubagentStop`.

```sh
cat > "$HARNESS_DATA_DIR/hooks.json" <<EOF
{"hooks": {
  "SessionStart":     [{"hooks": [{"type": "command", "command": "echo SessionStart >> $DEMO/fired"}]}],
  "SubagentStop":     [{"hooks": [{"type": "command", "command": "echo SubagentStop >> $DEMO/fired"}]}],
  "Stop":             [{"hooks": [{"type": "command", "command": "echo Stop >> $DEMO/fired"}]}],
  "UserPromptSubmit": [{"hooks": [{"type": "command", "command": "echo UserPromptSubmit >> $DEMO/fired"}]}]
}}
EOF
cat > "$DEMO/script.json" <<'EOF'
[{"tool_calls":[{"name":"task","arguments":{"description":"d","prompt":"p","agent":"explore"}}]},
 {"text":"sub done"},{"text":"done"}]
EOF
HARNESS_MOCK_SCRIPT="$DEMO/script.json" harness run go --provider mock < /dev/null
cat "$DEMO/fired"
```

```text
UserPromptSubmit
UserPromptSubmit
Stop
Stop
```

Cause: `ShellHooks` in `crates/harness/src/extensions.rs` implements only `before_tool`, `after_tool`, `on_prompt`, and `on_stop`, and nothing constructs the other `HookEvent` variants.

## Custom slash commands do not work in the terminal UI

The README lists `.harness/commands/*.md` among the ways to extend Harness and describes the terminal UI as having slash commands. Custom commands are expanded by `harness chat` only. In the terminal UI, typing one gives:

```text
✗ unknown command /review — type /help to list commands
```

Reproduce: create `.harness/commands/review.md` containing `Review pull request #$1.`, run `harness tui --provider mock` in a terminal, and type `/review 42`. In `harness chat --provider mock` the same line is expanded and sent.

Cause: `crates/harness/src/tui.rs` does not pass the loaded `CommandCatalog` to the UI; only `chat.rs` calls `expand_input`.

Also not applied anywhere in the binary, although parsed and documented in the crate README: the `allowed-tools` and `model` keys of skills and commands, and the `model` key of agent files.

## `harness mcp list` ignores `trusted_projects`

A project listed in `trusted_projects` has all of its MCP servers approved when a session starts. `harness mcp list` does not apply that rule, so it reports those servers as `needs trust` while `harness run` in the same directory starts and uses them.

```sh
cp /path/to/Harness/examples/mcp/server.py /path/to/Harness/examples/mcp/.mcp.json .
printf '{"provider": "mock", "trusted_projects": ["%s"]}' "$PWD" > "$HARNESS_DATA_DIR/settings.json"
harness mcp list       # demo [stdio] needs trust (run `harness mcp trust demo`)
cat > "$DEMO/script.json" <<'EOF'
[{"tool_calls":[{"name":"mcp__demo__add","arguments":{"a":2,"b":3}}]},{"text":"done"}]
EOF
HARNESS_MOCK_SCRIPT="$DEMO/script.json" harness run go --mode auto < /dev/null    # the tool runs
```

Cause: `manage::mcp` in `crates/harness/src/manage.rs` calls `integrations::load_mcp(workspace, data_dir, false)` with the trust flag hard-coded instead of resolving the settings.

## An MCP tool's own error is reported as "I/O failed"

When an MCP server answers a call with `isError: true`, the model sees the server's message behind the prefix `I/O failed for <tool>:`, as if a transport problem had occurred. With the example server and `{"a": "two", "b": 3}`:

```text
I/O failed for mcp__demo__add: `a` and `b` must both be numbers
```

Reproduce with the walkthrough in [`examples/mcp`](../../examples/mcp/README.md).

## `delete_file` and `move_file` are not checkpointed

The README says "Every run records the original contents of each file before the first time it changes it" and that `/undo` or `harness rollback` restores them. Files removed by the `delete_file` tool or moved by the `move_file` tool are not recorded, so rollback does not bring them back. (Deletions and moves made through `apply_patch` are recorded and restored correctly.)

```sh
echo keep > keep.txt; mkdir -p d; echo a > d/a.txt
cat > "$DEMO/script.json" <<'EOF'
[{"tool_calls":[{"name":"delete_file","arguments":{"path":"keep.txt"}}]},
 {"tool_calls":[{"name":"move_file","arguments":{"source":"d/a.txt","destination":"d/b.txt"}}]},
 {"text":"done"}]
EOF
HARNESS_MOCK_SCRIPT="$DEMO/script.json" harness --json run go --provider mock --mode auto < /dev/null > "$DEMO/report.json"
harness checkpoints
harness rollback "$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["checkpoint_id"])' "$DEMO/report.json")"
ls keep.txt d
```

```text
run_75eb2c05912a41ec916f387f0d4735a0	0 files	2026-12-14 05:27:34
Checkpoint run_75eb2c05912a41ec916f387f0d4735a0 contains no file changes.
ls: keep.txt: No such file or directory
d:
b.txt
```

Expected: `keep.txt` restored and `d/b.txt` moved back to `d/a.txt`.

Workaround: none inside Harness; rely on git for deletions and moves. `--deny delete_file --deny move_file` pushes the model towards `apply_patch`, whose deletions and moves are covered.

## `harness verify` cannot detect a consistent rewrite

The README says a session can be verified "it has not been tampered with". `verify` checks that the event log is internally consistent and agrees with the snapshot. It has no stored reference to compare against, so editing the same text in both `events.jsonl` and `session.json` yields `result valid` with a different `hash`.

```sh
echo "the launch code is 0000" > notes.txt
cat > "$DEMO/script.json" <<'EOF'
[{"tool_calls":[{"name":"read_file","arguments":{"path":"notes.txt"}}]},{"text":"Read it."}]
EOF
HARNESS_MOCK_SCRIPT="$DEMO/script.json" harness --json run "read notes" --provider mock < /dev/null > "$DEMO/report.json"
ID=$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["session_id"])' "$DEMO/report.json")
harness verify "$ID" | tail -2
DIR="$HARNESS_DATA_DIR/sessions/$(echo "$ID" | tr -d -)"
for f in events.jsonl session.json; do
  sed 's/launch code is 0000/launch code is 1111/' "$DIR/$f" > "$DIR/$f.new" && mv "$DIR/$f.new" "$DIR/$f"
done
harness verify "$ID" | tail -2      # a different hash, and still `result    valid`
```

This is a limit of the design rather than a defect in the check, but the wording oversells it. To detect such a change, record `transcript_hash` somewhere else when the session ends; see [sessions](sessions.md#tamper-detection-demonstrated).

Related: a session whose process was killed mid-run keeps reporting `MissingTerminal` and `MissingToolResult` from `verify` after it has been resumed and repaired, because recovery repairs the snapshot without appending a terminal event for the dead run.

## `harness serve` silently ignores `--resume` and `--continue`

`harness serve --help` lists `-r/--resume` and `-c/--continue` because the agent options are shared by every command. `serve` never opens a session itself, so the flags have no effect and no warning is printed.

## `--json` and `--stream-json` are documented as conflicting but both are accepted

`harness run --help` describes `--stream-json`, and the source marks it `conflicts_with = "json"`. Because `--json` is a global flag defined on the parent command, the conflict is never triggered: `harness --json run … --stream-json` is accepted and behaves as `--stream-json`.

```sh
harness --json run hi --provider mock --stream-json < /dev/null | head -c 60
```

```text
{"id":"294428b4-73d6-438f-b704-e8f3725a2c4a","session_id":"fc
```

## Exit status 2 is shared by "stopped at a limit" and command-line errors

The README gives `2` as the status "when it stopped at a limit". Argument errors reported by the option parser also exit `2` (`harness run` with no prompt, an unknown flag, an invalid `--mode`). A script that treats `2` as "resume later" will misread a typo.

```sh
harness run --bogus; echo $?        # 2
```

Workaround: with `--json`, a limit leaves a report on standard output and a usage error leaves it empty. See [automation](automation.md#exit-status).

## `run_cancelled` and `checkpoint` events are documented but never emitted

`crates/harness-server/README.md` lists `run_cancelled` and `checkpoint` among the event kinds, and both exist in `EventKind`. No code path in the runtime, the binary, or the server emits either. A cancelled run ends with `run_finished` and `"reason":"cancelled"`.

## `DELETE /v1/sessions/{id}` does not delete

The route table in `crates/harness-server/README.md` describes `DELETE /v1/sessions/{session_id}` as "Delete a session". With the wiring `harness serve` uses, the session is only hidden for the lifetime of that server process. Its files stay under the data directory, `harness sessions` keeps listing it, and a restarted server serves it again. (The crate README does say this under "Integration seams"; the route description and the `204` do not.)

Reproduce: start `harness serve --provider mock`, create a session with `POST /v1/sessions`, `DELETE` it (`204`), then run `harness sessions` with the same data directory.

## The terminal UI queues typed input until the run ends; it does not steer

`docs/ARCHITECTURE.md` says, under "Steering": "Input typed while a run is in progress is queued and delivered at the next step boundary. … The TUI queues prompts, and the server delivers `POST …/runs/{id}/steer` the same way." In the terminal UI a prompt typed during a run is held until that run has **finished** and is then sent as a new run. Only the server's `steer` route delivers guidance at a step boundary inside the run.

Reproduce: script a run that calls `bash` with `sleep 3` and then answers, start `harness tui --provider mock --mode auto`, send a prompt, and type a second prompt while `sleep` is running. The transcript shows the first run's final answer, then the second prompt, then a second run.

## The terminal UI has no way to change the permission mode

`harness chat` has `/mode`; the terminal UI has no equivalent command or key, although `PermissionMode::next` is documented as "the next mode in the cycle a UI offers on a mode-switch key". Typing `/mode` and pressing `Enter` completes to `/model `.

The UI also lists `/model [name]` and `/compact [focus]`, which answer `… is not available: this build's runtime does not support it yet`.
