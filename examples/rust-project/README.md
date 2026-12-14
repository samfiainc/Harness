# Example: a Rust project set up for Harness

A small crate with the `.harness/` directory a real Rust project might commit: permission rules for cargo, a skill, a slash command, and a hook that keeps edited files formatted.

```text
rust-project/
├── AGENTS.md                           standing instructions for the agent
├── Cargo.toml, src/lib.rs              a tiny crate to build and test
└── .harness/
    ├── settings.json                   mode and permission rules
    ├── skills/release/SKILL.md         how to cut a release, loaded on demand
    ├── commands/review.md              /review [base-ref]
    ├── hooks.json                      runs the hook below after edits
    └── hooks/rustfmt-changed.sh        formats changed .rs files
```

Copy `AGENTS.md` and `.harness/` into your own crate and adjust them. Each piece is explained in the [guide](../../docs/guide/README.md).

Requirements: a Rust toolchain with `rustfmt`, `git`, and a POSIX `sh`.

## What the settings do

[`.harness/settings.json`](.harness/settings.json):

| Setting | Effect |
| --- | --- |
| `"mode": "accept-edits"` | File edits run without asking; commands still ask unless a rule allows them. |
| `allow`: `cargo build`, `check`, `test`, `clippy`, `fmt`, `doc`, `tree` | The everyday commands run without a prompt. |
| `ask`: `cargo publish`, `cargo install`, `git push` | Always confirmed with you, even if you start Harness in `auto` mode. |
| `deny`: the edit tools on `Cargo.lock` | The lockfile is changed by cargo, never by hand. |

Two things about the rules are worth knowing:

- An allow rule covers the simple command only. `cargo test --quiet` runs unprompted; `cargo test && rm -rf target` does not, because a prefix rule never authorises a chained command. See [permissions](../../docs/guide/permissions.md#why-a-prefix-rule-never-covers-a-chained-command).
- `cargo build` and `cargo test` run build scripts and tests, which is code from the repository. That is why a project's allow rules need your trust.

There is no `sandbox` entry, because the directories cargo needs to write to (`~/.cargo/registry` when it downloads a crate) are specific to your machine. To add the sandbox, put this in your **own** `~/.harness/settings.json`, with your real home directory:

```json
{ "sandbox": "workspace", "sandbox_writable": ["/Users/you/.cargo/registry", "/Users/you/.cargo/git"] }
```

## Trust

The `mode`, the `allow` rules, and the hook all widen what runs without asking, so Harness ignores them until you trust the project. Add its path to `trusted_projects` in your own settings file:

```json
{ "trusted_projects": ["/path/to/your/crate"] }
```

Untrusted, the project still works; you are told what was left out, and the `ask` and `deny` rules, the instructions, the skill, and the command all apply:

```text
note: ignoring 7 `allow` rule(s) from the project settings file; add this project to `trusted_projects` in your own settings to honour them
note: ignoring `mode: accept-edits` from the project settings file; add this project to `trusted_projects` in your own settings to honour it
note: this project defines hooks in .harness/hooks.json; they are disabled until you add the project to `trusted_projects` in /tmp/demo/data/settings.json
```

## Try it offline

This replays a scripted session against a copy of the example, trusted, with a throwaway state directory. It needs no API key and no network. Run it from the repository root after `cargo build -p harness`.

```sh
HARNESS=$PWD/target/debug/harness
DEMO=$(mktemp -d)
cp -R examples/rust-project "$DEMO/ws" && mkdir "$DEMO/data"
cd "$DEMO/ws"
export HARNESS_DATA_DIR="$DEMO/data"
git init -q -b main . && git add -A
git -c user.name=demo -c user.email=demo@example.invalid commit -qm init
cargo generate-lockfile --offline

printf '{"provider": "mock", "trusted_projects": ["%s"]}' "$PWD" > "$DEMO/data/settings.json"

cat > "$DEMO/script.json" <<'EOF'
[
 {"tool_calls":[{"name":"skill","arguments":{"name":"release"}}]},
 {"tool_calls":[{"name":"write_file","arguments":{"path":"src/lib.rs","content":"//! A tiny crate.\n\n/// Adds two numbers.\npub fn add(a:i32,b:i32)->i32{a+b}\n\n/// Doubles a number.\npub fn double(a:i32)->i32{add(a,a)}\n\n#[cfg(test)]\nmod tests {\n    use super::*;\n    #[test]\n    fn doubles() { assert_eq!(double(4), 8); }\n}\n"}}]},
 {"tool_calls":[{"name":"bash","arguments":{"command":"cargo test --offline --quiet"}}]},
 {"tool_calls":[{"name":"bash","arguments":{"command":"cargo publish --dry-run"}}]},
 {"tool_calls":[{"name":"write_file","arguments":{"path":"Cargo.lock","content":"hand-edited"}}]},
 {"tool_calls":[{"name":"bash","arguments":{"command":"cargo test --offline --quiet && rm -rf target"}}]},
 {"text":"Added `double` with a test; the suite passes."}
]
EOF
HARNESS_MOCK_SCRIPT="$DEMO/script.json" "$HARNESS" run "add a double function" < /dev/null
cat src/lib.rs
```

```text
session 09415f8a · mock/mock · mode accept-edits
● skill {"name":"release"}
  └ done in 0 ms
● write_file src/lib.rs
  └ done in 32 ms
● bash cargo test --offline --quiet
  └ done in 353 ms
● bash cargo publish --dry-run
  └ failed in 0 ms
    Permission denied: rule `bash(cargo publish*)` requires approval, and this run is non-interactive so nobody can approve it. Continue without this tool or explain what is blocked.
● write_file Cargo.lock
  └ failed in 0 ms
    Permission denied: denied by rule `write_file(*Cargo.lock)`. Do not retry this call.
● bash cargo test --offline --quiet && rm -rf target
  └ failed in 0 ms
    Permission denied: execute tool requires approval, and this run is non-interactive so nobody can approve it. Continue without this tool or explain what is blocked.
Added `double` with a test; the suite passes.
```

(The first `cargo test` takes longer on a cold build, and a `note:` about there being no terminal is printed too.)

Line by line:

| Call | Outcome | Why |
| --- | --- | --- |
| `skill release` | ran | Loading a skill only reads. |
| `write_file src/lib.rs` | ran | `accept-edits` mode. The hook then ran `rustfmt` on it. |
| `cargo test --offline --quiet` | ran | The `bash(cargo test*)` allow rule. |
| `cargo publish --dry-run` | asked, so refused here | The `ask` rule; nobody was there to answer. |
| `write_file Cargo.lock` | refused | The `deny` rule. |
| `cargo test … && rm -rf target` | asked, so refused here | A chained command is not covered by the allow rule. |

The file was written on single lines and comes out formatted:

```rust
//! A tiny crate.

/// Adds two numbers.
pub fn add(a: i32, b: i32) -> i32 {
    a + b
}

/// Doubles a number.
pub fn double(a: i32) -> i32 {
    add(a, a)
}
```

and the model was told so, in the result of its `write_file` call:

```text
Overwrote src/lib.rs (+6 -8; now 14 lines, 239 B)

rustfmt reformatted: src/lib.rs. Re-read a file before editing it again.
```

## The slash command

`/review` works in `harness chat`:

```sh
"$HARNESS" chat "/review main" < /dev/null
```

The text of [`commands/review.md`](.harness/commands/review.md) is sent as the prompt, with `main` in place of `$ARGUMENTS`. Custom commands are not available in the full-screen UI or in `harness run`.

## Notes on the hook

[`rustfmt-changed.sh`](.harness/hooks/rustfmt-changed.sh) formats every `.rs` file that git reports as modified or new, not only the one just edited. If you have unformatted changes of your own in the working tree, they are formatted too. It needs the project to be a git repository; outside one it does nothing. It never blocks: if `rustfmt` cannot parse a file, the file is left alone.
