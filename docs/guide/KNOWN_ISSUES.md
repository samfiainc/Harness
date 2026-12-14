# Known issues

Places where the binary, the code, and the existing documentation disagree, found while writing this guide. Each entry has a reproduction that runs offline. Nothing here has been fixed; the guide documents the behaviour as it is.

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
