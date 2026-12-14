# Example: hooks

Four hooks that cover the common reasons to write one, wired up in a `hooks.json` you can copy into a project.

| Script | Event | What it does |
| --- | --- | --- |
| [`protect-paths.py`](.harness/hooks/protect-paths.py) | `PreToolUse` | Refuses edits to protected paths, including files named inside an `apply_patch`. |
| [`format-after-edit.py`](.harness/hooks/format-after-edit.py) | `PostToolUse` | Formats each edited file and tells the model when the text changed. |
| [`require-tests.sh`](.harness/hooks/require-tests.sh) | `Stop` | Sends the agent back to work while the test command fails. |
| [`add-context.sh`](.harness/hooks/add-context.sh) | `UserPromptSubmit` | Adds the git branch and uncommitted changes to every prompt. |

How hooks work, what they receive, and what they can return is in the [guide](../../docs/guide/extending.md#hooks).

Requirements: a POSIX `sh`, `python3`, and `git`. The formatter hook uses whichever of `rustfmt`, `ruff`, `gofmt`, and `prettier` is installed and skips file types it has no formatter for.

## Install in a project

```sh
cp -R examples/hooks/.harness /path/to/your/project/
```

Then:

1. Edit the `Stop` entry in `.harness/hooks.json`. It runs `./run-tests.sh`, the stand-in suite of this example. Replace that with your test command, for example:

   ```json
   { "type": "command", "command": "\"$HARNESS_PROJECT_DIR\"/.harness/hooks/require-tests.sh cargo test --quiet", "timeout": 300 }
   ```

2. Edit the `PROTECTED` list at the top of `protect-paths.py` and the `FORMATTERS` table at the top of `format-after-edit.py`.

3. Trust the project. Project hooks do not run until the project's path is in `trusted_projects` in your own `~/.harness/settings.json`:

   ```json
   { "trusted_projects": ["/path/to/your/project"] }
   ```

   Until then Harness prints `note: this project defines hooks in .harness/hooks.json; they are disabled until you add the project to trusted_projects …` and runs without them.

To use the hooks in every project instead, copy `hooks.json` to `~/.harness/hooks.json` and the scripts somewhere of your own, and change the commands to those absolute paths. Hooks in your own data directory need no trust.

## Try it offline

This replays a scripted session against a copy of this directory. It needs no API key. Run it from the repository root after `cargo build -p harness`.

```sh
HARNESS=$PWD/target/debug/harness
DEMO=$(mktemp -d)
cp -R examples/hooks "$DEMO/ws" && mkdir "$DEMO/data"
cd "$DEMO/ws"
git init -q . && git add -A
git -c user.name=demo -c user.email=demo@example.invalid commit -qm init

# Trust this copy, and use the offline provider.
printf '{"provider": "mock", "trusted_projects": ["%s"]}' "$PWD" > "$DEMO/data/settings.json"

cat > "$DEMO/script.json" <<'EOF'
[
 {"tool_calls":[{"name":"write_file","arguments":{"path":".env","content":"SECRET=1"}}]},
 {"tool_calls":[{"name":"write_file","arguments":{"path":"./secrets/a.txt","content":"x"}}]},
 {"tool_calls":[{"name":"apply_patch","arguments":{"patch":"*** Begin Patch\n*** Add File: config/prod.env\n+SECRET=1\n*** End Patch"}}]},
 {"tool_calls":[{"name":"write_file","arguments":{"path":"src/lib.rs","content":"pub fn add(a:i32,b:i32)->i32{a+b}\n"}}]},
 {"text":"I am done."},
 {"tool_calls":[{"name":"write_file","arguments":{"path":"answer.txt","content":"42"}}]},
 {"text":"Now the tests pass."}
]
EOF
HARNESS_MOCK_SCRIPT="$DEMO/script.json" "$HARNESS" --data-dir "$DEMO/data" run "add an add function" --mode auto < /dev/null
```

Expected output (session id and timings vary):

```text
session 57490b8b · mock/mock · mode auto
● write_file .env
  └ failed in 0 ms
    Blocked by a hook: .env is protected in this project and must not be changed by the agent. Leave it as it is and tell the user what change is needed.
● write_file ./secrets/a.txt
  └ failed in 0 ms
    Blocked by a hook: ./secrets/a.txt is protected in this project and must not be changed by the agent. Leave it as it is and tell the user what change is needed.
● apply_patch {"patch":"*** Begin Patch\n*** Add File: config/prod.env\n+SECRET=1\n*** End Patch"}
  └ failed in 0 ms
    Blocked by a hook: config/prod.env is protected in this project and must not be changed by the agent. Leave it as it is and tell the user what change is needed.
● write_file src/lib.rs
  └ done in 12 ms
I am done.
● write_file answer.txt
  └ done in 12 ms
Now the tests pass.
  0 in · 0 out
```

What happened:

- The three protected writes were refused before the permission check, and none of the files exists.
- `src/lib.rs` was written on one line and reformatted by `rustfmt` (if it is installed); `cat src/lib.rs` shows the formatted function.
- After "I am done." the `Stop` hook ran `./run-tests.sh`, which failed, so the run continued. Once `answer.txt` held `42` the second attempt to stop went through.
- The prompt reached the model with a second message describing the branch and working tree.

To see the last two, print the stored conversation:

```sh
ID=$("$HARNESS" --data-dir "$DEMO/data" --json sessions | python3 -c 'import json,sys; print(json.load(sys.stdin)[0]["id"])')
"$HARNESS" --data-dir "$DEMO/data" show "$ID"
```

## Things to know before relying on these

- **Hooks fail open.** A hook that times out, crashes, or exits with anything other than `0` or `2` produces a warning and the action goes ahead. `protect-paths.py` exits `2` when it cannot read its input for that reason.
- **`protect-paths.py` guards the file tools, not the shell.** `echo x > .env` in `bash` is not seen by it. Combine it with the permission mode, or with `--sandbox`.
- **`Stop` hooks also run when a sub-agent finishes.** `require-tests.sh` skips the suite when the git working tree is clean, which covers read-only sub-agents.
- **A run can be extended by `Stop` hooks three times.** After that it ends even if the tests still fail, so check the result yourself.
- **Hooks see your whole environment**, including API keys. Only install hooks you have read.
