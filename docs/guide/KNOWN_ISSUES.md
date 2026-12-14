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
