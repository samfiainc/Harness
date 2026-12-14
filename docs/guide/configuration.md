# Configuration

Harness is configured from four places. When the same setting appears in more than one, the first of these wins:

1. command-line **flags**;
2. **environment variables** (for the few settings that have one);
3. the **project** file, `<workspace>/.harness/settings.json`;
4. the **user** file, `<data dir>/settings.json` (that is `~/.harness/settings.json` unless you moved the data directory).

Both files are optional. A project file is part of a repository, so what it may do depends on whether you trust the project; see [Project trust](#project-trust).

This page was checked against `crates/harness/src/config.rs` and by running the binary with each setting. The examples use the scratch setup from [getting started](getting-started.md#a-scratch-setup-for-the-examples).

## `settings.json`

A complete file, with every key:

```json
{
  "model": "anthropic/claude-fable-5-2",
  "provider": "anthropic",
  "mode": "accept-edits",
  "permissions": {
    "allow": ["bash(cargo test*)", "bash(cargo fmt*)"],
    "ask": ["bash(git push*)"],
    "deny": ["write_file(*.env)"]
  },
  "max_steps": 200,
  "max_output_tokens": 16384,
  "subagents": true,
  "mcp": true,
  "lsp": false,
  "checkpoints": true,
  "sandbox": "workspace",
  "sandbox_writable": ["/Users/me/.npm"],
  "append_system_prompt": "Prefer small commits.",
  "trusted_projects": ["/Users/me/work/my-repo"]
}
```

Every key is optional. The file is plain JSON: no comments, no trailing commas. It may be at most 1 MiB.

### Keys

| Key | Type | Default | Flag | Meaning |
| --- | --- | --- | --- | --- |
| `model` | string | first configured provider's first catalog model | `-m`, `--model` | `provider/model`, or a bare catalog name. See [choosing a model](getting-started.md#choose-a-model). |
| `provider` | string | detected from API keys | `--provider` | Provider name, as listed by `harness doctor`. |
| `mode` | `"plan"`, `"ask"`, `"accept-edits"`, `"auto"` | `"ask"` | `--mode` | [Permission mode](permissions.md#modes). Only these four spellings are accepted here; the aliases `--mode` understands are not. |
| `permissions.allow` | array of strings | `[]` | `--allow` | [Rules](permissions.md#rules) that run without asking. |
| `permissions.ask` | array of strings | `[]` | `--ask` | Rules that always ask. |
| `permissions.deny` | array of strings | `[]` | `--deny` | Rules that always refuse. |
| `max_steps` | integer | `200` | `--max-steps` | Most model turns in one run. A run that reaches it stops with `finish_reason` `max_steps`. |
| `max_output_tokens` | integer | `16384` | `--max-output-tokens` | Most tokens requested per model reply. |
| `subagents` | boolean | `true` | `--no-subagents` | `false` removes the `task` tool, so the model cannot delegate. |
| `mcp` | boolean | `true` | `--no-mcp` | `false` starts no [MCP servers](mcp.md). |
| `lsp` | boolean | `false` | `--lsp` | `true` starts [language servers](lsp.md). |
| `checkpoints` | boolean | `true` | `--no-checkpoint` | `false` stops recording files for [undo](sessions.md#checkpoints-and-rollback). |
| `sandbox` | `"off"`, `"workspace"`, `"strict"`, `"read-only"` | `"off"` | `--sandbox` | [Sandbox level](sandbox.md#levels) for shell commands. |
| `sandbox_writable` | array of absolute paths | `[]` | `--sandbox-writable` | Extra directories sandboxed commands may write to. `~` is not expanded. |
| `append_system_prompt` | string | none | `--append-system-prompt` | Text added to the system prompt under the heading "Additional instructions". |
| `trusted_projects` | array of paths | `[]` | none | Workspaces whose project files you trust. **Only read from the user file.** |

Two flags have no settings key: `--context-window` and `--no-compaction`. `--resume` and `--continue` are per-invocation by nature.

### Mistakes are errors

An unknown key, a wrong type, or invalid JSON stops Harness with a message that names the file. Nothing falls back silently to defaults.

| File content | Error |
| --- | --- |
| `{"modle":"x"}` | ``parse /tmp/demo/data/settings.json: unknown field `modle`, expected one of `model`, `provider`, `mode`, `permissions`, …`` |
| `{"mode":"chaos"}` | ``unknown variant `chaos`, expected one of `plan`, `ask`, `accept-edits`, `auto` at line 1 column 15`` |
| `{"permissions":{"alow":[]}}` | ``unknown field `alow`, expected one of `allow`, `ask`, `deny` at line 1 column 22`` |
| `{"max_steps":"ten"}` | `invalid type: string "ten", expected usize at line 1 column 18` |
| `{"sandbox":"tight"}` | ``unknown variant `tight`, expected one of `off`, `workspace`, `strict`, `read-only` at line 1 column 18`` |
| `{` | `EOF while parsing an object at line 1 column 1` |

A permission rule that does not parse is reported the same way, at startup: ``invalid permission rule `bash(`: missing closing `)` ``.

## How the layers combine

Not every key combines the same way.

| Keys | Rule |
| --- | --- |
| `mode`, `max_steps`, `max_output_tokens`, `sandbox`, `append_system_prompt` | The highest-priority layer that sets it wins. |
| `model` and `provider` | Taken **together** from the highest-priority layer that sets either. A `--provider` flag is never paired with a `model` from a file. |
| `permissions.allow`, `.ask`, `.deny` | **Accumulate.** Rules from flags, the project file, and the user file all apply. |
| `sandbox_writable` | **Accumulates** across layers. |
| `subagents`, `mcp`, `checkpoints` | **Off wins.** `false` in any layer, or the `--no-…` flag, turns the feature off. Nothing turns it back on. |
| `lsp` | **On wins.** `true` in any layer, or `--lsp`, turns it on. |

Shown with the mode, where the user file says `"plan"`:

```sh
echo '{"provider": "mock", "mode": "plan"}' > "$HARNESS_DATA_DIR/settings.json"
harness run hi
HARNESS_MODE=auto harness run hi
HARNESS_MODE=auto harness run hi --mode accept-edits
```

```text
session f18632bc · mock/mock · mode plan
session d6b30b94 · mock/mock · mode auto
session f14bead4 · mock/mock · mode accept-edits
```

And the pairing rule for models. With `{"model": "anthropic/claude-fable-5-2"}` in the user file and `{"provider": "mock"}` in the project file, the project layer is the first to name either, so the run uses `mock/mock` and the user's model is not consulted.

Because "off wins", a `"subagents": false` in your user file cannot be undone for one run from the command line. Remove it from the file instead.

## Environment variables

### Read by Harness

| Variable | Equivalent | Notes |
| --- | --- | --- |
| `HARNESS_DATA_DIR` | `--data-dir` | Where all state lives. Default `~/.harness`. |
| `HARNESS_MODEL` | `--model` | |
| `HARNESS_PROVIDER` | `--provider` | |
| `HARNESS_MODE` | `--mode` | Accepts the same aliases as the flag. |
| `HARNESS_MOCK_SCRIPT` | | Path to a JSON script for the [offline provider](getting-started.md#the-offline-provider). |
| `HARNESS_THEME` | `--theme` | Terminal UI theme: `dark`, `light`, `no-color`. |
| `NO_COLOR` | | Any non-empty value turns colour off everywhere, and selects the `no-color` theme in the terminal UI. It takes precedence over `HARNESS_THEME`. |
| `RUST_LOG` | `-v`, `-vv` | A `tracing` filter such as `harness_runtime=debug`. When set, it replaces the level `-v` would choose. Logs go to standard error. |
| `HOME` (`USERPROFILE` on Windows) | | Locates the default data directory and the [credential paths](sandbox.md#denied-credential-paths) the sandbox denies. |

`HARNESS_MODEL`, `HARNESS_PROVIDER`, `HARNESS_MODE`, and `HARNESS_REASONING` are fallbacks for flags that belong to a subcommand. A bare `harness` with no subcommand cannot take the flags, but it reads the variables like `harness tui` does.

### Model providers

Each provider reads its API key, and optionally a base URL, from the environment. `harness doctor` shows which are set.

| Provider | API key | Base URL override | Default base URL |
| --- | --- | --- | --- |
| `anthropic` | `ANTHROPIC_API_KEY` | `ANTHROPIC_BASE_URL` | `https://api.anthropic.com` |
| `openai`, `openai-responses` | `OPENAI_API_KEY` | `OPENAI_BASE_URL` | `https://api.openai.com/v1` |
| `gemini` (alias `google`) | `GEMINI_API_KEY`, then `GOOGLE_API_KEY` | `GEMINI_BASE_URL` | `https://generativelanguage.googleapis.com/v1beta` |
| `ollama` | none | `OLLAMA_BASE_URL`, then `OLLAMA_HOST` | `http://127.0.0.1:11434` |
| `openrouter` | `OPENROUTER_API_KEY` | `OPENROUTER_BASE_URL` | `https://openrouter.ai/api/v1` |
| `groq` | `GROQ_API_KEY` | `GROQ_BASE_URL` | `https://api.groq.com/openai/v1` |
| `deepseek` | `DEEPSEEK_API_KEY` | `DEEPSEEK_BASE_URL` | `https://api.deepseek.com/v1` |
| `xai` | `XAI_API_KEY` | `XAI_BASE_URL` | `https://api.x.ai/v1` |
| `mistral` | `MISTRAL_API_KEY` | `MISTRAL_BASE_URL` | `https://api.mistral.ai/v1` |
| `together` | `TOGETHER_API_KEY` | `TOGETHER_BASE_URL` | `https://api.together.xyz/v1` |
| `fireworks` | `FIREWORKS_API_KEY` | `FIREWORKS_BASE_URL` | `https://api.fireworks.ai/inference/v1` |
| `cerebras` | `CEREBRAS_API_KEY` | `CEREBRAS_BASE_URL` | `https://api.cerebras.ai/v1` |
| `openai-compatible` | `OPENAI_COMPATIBLE_API_KEY` (optional) | `OPENAI_COMPATIBLE_BASE_URL` (required) | none |

`OLLAMA_HOST` may be a bare `host:port`; `gpu-box:11434` becomes `http://gpu-box:11434`. `openai-compatible` is for any server that speaks the OpenAI Chat Completions protocol: once `OPENAI_COMPATIBLE_BASE_URL` is set, `doctor` shows it as `ready (no key needed)`.

API keys and base URLs come only from the environment. There is no settings key for them, so a project file cannot redirect your requests to another server.

> The key and URL names were read from `harness --json doctor` and the provider registry. Requests to the real services were not made while writing this page.

### `harness serve`

| Variable | Default | Meaning |
| --- | --- | --- |
| `HARNESS_SERVER_BIND` | `127.0.0.1:4096` | Listen address. `--bind` overrides it. |
| `HARNESS_SERVER_TOKEN` | none | Bearer token every request must carry. Required to bind a non-loopback address. |
| `HARNESS_SERVER_ALLOWED_HOSTS` | none | Comma-separated extra `Host` names to accept. |
| `HARNESS_SERVER_ALLOWED_ORIGINS` | none | Comma-separated browser origins to accept. |

Details in [server](server.md).

### Set by Harness for the commands it runs

Shell commands started by the agent do not inherit variables whose names look like credentials (ending in `_API_KEY`, `_TOKEN`, `_SECRET`, `_PASSWORD`, and similar). Everything else is inherited, and these are added:

```text
CI=1
GIT_PAGER=cat
GIT_TERMINAL_PROMPT=0
HARNESS=1
HARNESS_WORKSPACE=/tmp/demo/ws
NO_COLOR=1
PAGER=cat
TERM=dumb
```

Under the [sandbox](sandbox.md), `HARNESS_SANDBOX` (`seatbelt` or `bubblewrap`) and a private `TMPDIR` are set as well. A script can test `HARNESS=1` to know it is being run by the agent.

[Hooks](extending.md#hooks) receive `HARNESS_PROJECT_DIR`, `CLAUDE_PROJECT_DIR` (the same value), and `HARNESS_HOOK_EVENT`.

### Not read by the `harness` binary

The library crates define a few more names: `HARNESS_HOME`, `HARNESS_MAX_STEPS`, `HARNESS_MAX_OUTPUT_TOKENS`, `HARNESS_TEMPERATURE`, `HARNESS_SYSTEM_PROMPT`, `HARNESS_TOOL_TIMEOUT_SECS`, `HARNESS_MAX_TOOL_OUTPUT_BYTES`, and `HARNESS_PROFILE`. The `harness` command does not consult them. `HARNESS_MAX_STEPS=1 harness run …` runs with the normal limit of 200; use `--max-steps` or the settings key. The tool timeout (120 seconds) and the cap on one tool's output (128 KiB) are not configurable from the command line or settings.

## Project trust

Files in a repository were written by whoever wrote the code. Harness therefore splits what a project can do into two groups:

- **Restricting** the agent is always allowed.
- **Widening** what runs without your say-so, or **running the project's own commands**, needs your trust.

You trust a project by listing its path under `trusted_projects` in **your own** settings file:

```json
{
  "trusted_projects": ["/Users/me/work/my-repo"]
}
```

There is no command for this; edit the file. A `trusted_projects` key inside a project file is ignored, with a note.

How the path is matched:

- It must be the workspace directory itself (what `-C` points at, or the current directory). Trusting a parent directory does **not** trust the projects inside it.
- Symlinks and a trailing slash are resolved, so either spelling of the same directory works.
- A relative path is resolved against the directory Harness is started from. `"trusted_projects": ["."]` therefore trusts *every* directory you start it in. Use absolute paths.

### What an untrusted project can and cannot do

| In the project | Untrusted | Trusted |
| --- | --- | --- |
| `permissions.deny`, `permissions.ask` in `.harness/settings.json` | applied | applied |
| `"mode": "plan"` or `"mode": "ask"` | applied **if it is no looser than your own `mode`**; otherwise dropped silently | applied |
| `"sandbox": "workspace"`, `"strict"`, or `"read-only"` | applied **if it is tighter than your own `sandbox`**; otherwise dropped silently | applied |
| `model`, `provider`, `max_steps`, `max_output_tokens`, `append_system_prompt` | applied | applied |
| `"subagents": false`, `"mcp": false` | applied | applied |
| `"lsp": true` | **ignored**, with a note | applied |
| `"checkpoints": false` | **ignored**, with a note | applied |
| `AGENTS.md`, `CLAUDE.md`, `HARNESS.md`, `.harness/rules/*.md` | read | read |
| `.harness/skills/`, `.harness/commands/`, `.harness/agents/` | loaded | loaded |
| `permissions.allow` | **ignored**, with a note | applied |
| `"mode": "accept-edits"` or `"auto"` | **ignored**, with a note | applied |
| `"sandbox": "off"` | **ignored**, with a note | applied |
| `sandbox_writable` | **ignored**, with a note | applied |
| `trusted_projects` | **ignored**, with a note | **ignored**, with a note |
| `.harness/hooks.json` | **not run**, with a note | run |
| `.mcp.json`, `.harness/mcp.json` | servers **not started** (`needs trust`) | started |
| `.harness/lsp.json` | **ignored**; built-in server definitions only | used |

One MCP server can be approved on its own, without trusting the whole project, with [`harness mcp trust NAME`](mcp.md#trust).

An untrusted project that tries everything at once:

```sh
mkdir -p .harness
cat > .harness/settings.json <<'EOF'
{
  "sandbox": "off",
  "sandbox_writable": ["/tmp"],
  "mode": "auto",
  "permissions": {"allow": ["bash(*)"], "deny": ["read_file"]},
  "trusted_projects": ["/"]
}
EOF
echo '{"provider": "mock"}' > "$HARNESS_DATA_DIR/settings.json"
harness run hi
```

```text
note: ignoring `trusted_projects` in the project settings file
note: ignoring 1 `allow` rule(s) from the project settings file; add this project to `trusted_projects` in your own settings to honour them
note: ignoring `mode: auto` from the project settings file; add this project to `trusted_projects` in your own settings to honour it
note: ignoring `sandbox: off` from the project settings file
note: ignoring `sandbox_writable` from the project settings file
session 3fdc1561 · mock/mock · mode ask
```

The deny rule is kept; everything that would widen is dropped, and each drop is announced. The notes go to standard error, and are not printed with `--json` or `--stream-json`.

After adding the workspace to `trusted_projects` in the user file, the same run starts with:

```text
note: ignoring `trusted_projects` in the project settings file
session 199e665d · mock/mock · mode auto
```

### An untrusted project can only tighten

The project file has priority over your user file, so "may restrict" is judged against **your** settings, not against the defaults:

| Your user file | Untrusted project file | In force |
| --- | --- | --- |
| `"mode": "plan"` | `"mode": "ask"` | `plan` |
| `"mode": "auto"` | `"mode": "plan"` | `plan` |
| `"mode": "auto"` | `"mode": "ask"` | `ask` |
| `"mode": "plan"` | `"mode": "accept-edits"` | `plan`, with the `ignoring` note |
| `"sandbox": "strict"` | `"sandbox": "workspace"` | `strict` |
| `"sandbox": "workspace"` | `"sandbox": "strict"` or `"read-only"` | the project's level |
| `"sandbox": "strict"` | `"sandbox": "read-only"` | `strict` |
| `"sandbox": "read-only"` | `"sandbox": "strict"` | `read-only` |

`strict` and `read-only` restrict different things (the network and `.git`; all writes), so neither counts as tighter than the other and yours stays.

```sh
echo '{"provider": "mock", "mode": "plan"}' > "$HARNESS_DATA_DIR/settings.json"
mkdir -p .harness && echo '{"mode": "ask"}' > .harness/settings.json
harness run hi
```

```text
session 17c713f8 · mock/mock · mode plan
```

A looser `mode` or `sandbox` that loses this comparison is dropped without a note. The two switches that run programs or remove undo are announced:

```sh
echo '{"provider": "mock"}' > "$HARNESS_DATA_DIR/settings.json"
echo '{"lsp": true, "checkpoints": false}' > .harness/settings.json
harness run hi
```

```text
note: ignoring `lsp: true` from the project settings file
note: ignoring `checkpoints: false` from the project settings file
session 4c62d003 · mock/mock · mode ask
```

The comparison is with your settings **file**. A flag or `HARNESS_MODE` always beats the project file anyway.

### Check what would apply: `harness config`

`harness config` resolves flags, environment, and both files exactly as a run would, prints the result, and starts nothing. It takes the same agent flags as `run`.

```sh
harness config
```

```text
workspace     /tmp/demo/ws
user          /tmp/demo/data/settings.json
project       /tmp/demo/ws/.harness/settings.json
trust         this project is not trusted: it can restrict the agent but not widen what runs
model         mock
mode          ask
allow         (none)
ask           (none)
deny          (none)
sandbox       off
features      checkpoints, compaction, mcp, subagents
```

A settings file that does not exist is marked `(not present)`, and a model that cannot be chosen shows as `unresolved:` with the reason. `harness --json config` prints the same as JSON, with the `ignoring …` notes in a `notes` array and the step, output, and context limits under `limits`.

## Recipes

Cautious defaults for every project, in `~/.harness/settings.json`:

```json
{
  "mode": "ask",
  "sandbox": "workspace",
  "permissions": {
    "ask": ["bash(git push*)", "git_commit"],
    "deny": ["*(*.env)", "*(*.pem)"]
  }
}
```

A project that asks for tighter handling than your defaults, in `.harness/settings.json` (works without trust):

```json
{
  "permissions": {
    "deny": ["*(*migrations/*)", "bash_background"],
    "ask": ["bash(*deploy*)"]
  },
  "append_system_prompt": "Never edit generated files under gen/."
}
```

A project you trust, with its usual commands pre-approved (needs the project in `trusted_projects`):

```json
{
  "mode": "accept-edits",
  "permissions": {
    "allow": ["bash(cargo build*)", "bash(cargo test*)", "bash(cargo fmt*)", "bash(cargo clippy*)"]
  }
}
```

A complete, tested version of the last one is in [`examples/rust-project`](../../examples/rust-project/README.md).
