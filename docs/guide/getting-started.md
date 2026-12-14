# Getting started

This page takes you from a source checkout to a first run in each of the three interfaces. Every command and every block of output on it was produced by the real binary. The offline examples need no API key and no network, so you can try them before configuring anything.

Related pages: [permissions](permissions.md), [configuration](configuration.md), [troubleshooting](troubleshooting.md).

## Install

Harness is not yet released, so you build it from source. You need Rust 1.88 or newer.

```sh
git clone https://github.com/samfiainc/Harness
cd Harness
cargo install --path crates/harness --locked
harness --version
```

```text
harness 0.1.0
```

To try it without installing, build it and call the binary by path:

```sh
cargo build -p harness
target/debug/harness --version
```

`scripts/install.sh` installs a checksum-verified release archive. It is there for when releases exist; none has been published yet.

## A scratch setup for the examples

The examples in this guide use a throwaway workspace and a throwaway state directory, so they never touch your real `~/.harness`:

```sh
export DEMO=$(mktemp -d)
mkdir -p "$DEMO/ws" "$DEMO/data"
export HARNESS_DATA_DIR="$DEMO/data"    # same as passing --data-dir
cd "$DEMO/ws"
echo "# Demo" > README.md
```

In the output below, `$DEMO` appears as `/tmp/demo`.

## Check the setup: `harness doctor`

`doctor` prints the version, the workspace, the state directory, and one line per model provider. It makes no network requests; it only looks at environment variables.

```sh
harness doctor
```

```text
harness 0.1.0
workspace       /tmp/demo/ws
data directory  /tmp/demo/data
providers
  anthropic          provider `anthropic` is not configured: set ANTHROPIC_API_KEY to your API key
  openai             provider `openai` is not configured: set OPENAI_API_KEY to your API key
  openai-responses   provider `openai-responses` is not configured: set OPENAI_API_KEY to your API key
  gemini             provider `gemini` is not configured: set GEMINI_API_KEY or GOOGLE_API_KEY to your API key
  ollama             ready (no key needed)
  openrouter         provider `openrouter` is not configured: set OPENROUTER_API_KEY to your API key
  groq               provider `groq` is not configured: set GROQ_API_KEY to your API key
  deepseek           provider `deepseek` is not configured: set DEEPSEEK_API_KEY to your API key
  xai                provider `xai` is not configured: set XAI_API_KEY to your API key
  mistral            provider `mistral` is not configured: set MISTRAL_API_KEY to your API key
  together           provider `together` is not configured: set TOGETHER_API_KEY to your API key
  fireworks          provider `fireworks` is not configured: set FIREWORKS_API_KEY to your API key
  cerebras           provider `cerebras` is not configured: set CEREBRAS_API_KEY to your API key
  openai-compatible  provider `openai-compatible` is not configured: set OPENAI_COMPATIBLE_BASE_URL to the server's base URL, for example http://localhost:8000/v1
  mock               ready (offline scripted provider)
```

Things to know when reading it:

- A provider with a key set shows `ready (ANTHROPIC_API_KEY is set)`, naming the variable it found.
- `ollama` always shows `ready`, because it needs no key. That says nothing about whether an Ollama server is running.
- `data directory … (will be created)` appears when the state directory does not exist yet.
- `harness --json doctor` prints the same facts as JSON.

## Choose a model

A model is written `provider/model`. There are three ways to say which one you want, and one fallback:

| You pass | What runs |
| --- | --- |
| `-m anthropic/claude-fable-5-2` | Exactly that provider and model. |
| `-m claude-sonnet-5-5` | A bare name is looked up in the built-in catalog to find its provider. |
| `--provider anthropic` | That provider's first catalog model. |
| nothing | The first provider that has an API key set, with its first catalog model. |

`--provider` and `--model` also read `HARNESS_PROVIDER` and `HARNESS_MODEL`, and both can be set in [`settings.json`](configuration.md).

`harness models` lists the catalog with each model's context window and output limit:

```sh
harness models
```

```text
anthropic/claude-fable-5-2                   1000000 ctx 128000 out  (provider not configured)
anthropic/claude-fable-5-1                   1000000 ctx 128000 out  (provider not configured)
anthropic/claude-fable-5                     1000000 ctx 128000 out  (provider not configured)
…
Any other model works as `<provider>/<model-id>`; see `harness doctor`.
```

The catalog covers `anthropic`, `openai`, `openai-responses`, and `gemini`. Every other provider works too, but you must name the model, because Harness has no list to pick a default from:

```sh
harness run "hi" --provider ollama
```

```text
error: provider `ollama` needs a model: pass `--model ollama/<model-id>` or set HARNESS_MODEL
```

For a model the catalog does not know, Harness assumes a 128,000-token context window. Pass `--context-window TOKENS` if the real one differs.

The messages you get when a selection is wrong:

| Command | Error |
| --- | --- |
| `harness run "hi"` with no key set | `no model provider is configured. Set ANTHROPIC_API_KEY, OPENAI_API_KEY, or GEMINI_API_KEY, or choose one explicitly, …` |
| `harness run "hi" -m claude-sonnet-5-5` with no key | ``provider `anthropic` is not configured: set ANTHROPIC_API_KEY to your API key`` |
| `harness run "hi" -m nonsense-model` | ``model `nonsense-model` is not in the model catalog, so its provider is unknown; write it as `<provider>/nonsense-model` using one of: anthropic, openai, …`` |
| `harness run "hi" --provider nope` | ``unknown provider `nope` (expected one of: anthropic, openai, …, mock)`` |
| `harness run "hi" --provider openai -m anthropic/claude-x` | `--provider openai conflicts with the provider in --model (anthropic)` |

> Live providers cannot be exercised offline. The selection rules and error messages above were run through the binary; what happens after a request is sent to a real API is documented from the code in [`crates/harness-provider`](../../crates/harness-provider/README.md), and the project has not yet verified its adapters against the real services.

### The offline provider

`--provider mock` needs no key and no network. With nothing else set it answers every prompt with one fixed sentence, which makes it a quick end-to-end check:

```sh
harness run "hello" --provider mock
```

```text
session 0a5ecfb0 · mock/mock · mode ask
note: no terminal to approve tool calls: edits and commands will be refused. Pass --mode accept-edits or --mode auto to pre-approve them.
Harness is operational. This is the deterministic offline provider; configure a real provider (for example ANTHROPIC_API_KEY) for live coding runs.
  0 in · 0 out
```

(The `note:` line appears because this was captured without a terminal attached. See [non-interactive behaviour](permissions.md#when-nobody-can-answer).)

To make the mock provider do something, give it a script: a JSON array of model turns, each with optional `text` and optional `tool_calls`. Point `HARNESS_MOCK_SCRIPT` at the file.

```sh
cat > "$DEMO/script.json" <<'EOF'
[
  {"text": "Reading the README.",
   "tool_calls": [{"name": "read_file", "arguments": {"path": "README.md"}}]},
  {"text": "The README has one heading: Demo."}
]
EOF
export HARNESS_MOCK_SCRIPT="$DEMO/script.json"
```

Each turn may also carry `"usage": {"input_tokens": 10, "output_tokens": 3}` to simulate token counts. An unknown key, an empty array, or invalid JSON is an error that names the file. The provider plays one turn per model request and does not look at what it is sent, so a script replays the same way every time. The rest of this guide uses scripts like this one wherever it shows a run.

## First run: `harness run`

`run` takes one task, works until it is finished, and exits.

```sh
harness run "summarise the readme" --provider mock
```

```text
session 1e706319 · mock/mock · mode ask
Reading the README.
● read_file README.md
  └ done in 0 ms
The README has one heading: Demo.
  0 in · 0 out
```

The model's text goes to standard output. Everything else (the session line, tool activity, token counts) goes to standard error, so `harness run "…" > answer.txt` captures only the answer.

`harness run -` reads the task from standard input. `--json` and `--stream-json` produce machine-readable output; see [automation](automation.md).

## First run: `harness chat`

`chat` is a line-oriented conversation for terminals where a full-screen interface is unwelcome. Type a task at the `›` prompt, or give the first message on the command line:

```sh
harness chat "summarise the readme" --provider mock
```

```text
harness 0.1.0 · mock/mock · mode ask · session 692944eb
Type a task, or /help for commands.
Reading the README.
● read_file README.md
  └ done in 0 ms
The README has one heading: Demo.
  0 in · 0 out

› 
```

Commands inside `chat`:

| Command | What it does |
| --- | --- |
| `/help`, `/?` | List the commands, including your [custom ones](extending.md#slash-commands). |
| `/mode [name]` | Show the permission mode, or change it to `plan`, `ask`, `accept-edits`, or `auto`. |
| `/status`, `/cost`, `/usage` | Session, model, mode, workspace, message count, tokens, and what you have allowed for the session. |
| `/undo`, `/rollback` | Restore the files changed by the last run. |
| `/new`, `/clear` | Start a fresh session and forget session approvals. |
| `/quit`, `/exit`, `/q` | Leave. `Ctrl-D` also works. |

`Ctrl-C` cancels the run in progress; a second `Ctrl-C` quits immediately. On exit, `chat` prints the command that resumes the conversation:

```text
resume with: harness chat --resume ses_692944eb185a48d4ae0c2ccc4da1b75e
```

Without a terminal and without a first message there is nothing `chat` can do, so it says so:

```text
error: interactive chat needs a terminal; use `harness run "task"` in scripts
```

## First run: the terminal UI

`harness` with no arguments, or `harness tui`, opens the full-screen interface. It needs a real terminal on both standard input and standard output.

```sh
harness tui --provider mock
```

Agent options such as `--provider`, `--model`, and `--mode` belong to a subcommand: `harness --provider mock` is rejected with `unexpected argument '--provider' found`. A bare `harness` takes its model and mode from the environment (`HARNESS_PROVIDER`, `HARNESS_MODEL`, `HARNESS_MODE`), then from `settings.json`, then from whichever API key is set. `HARNESS_PROVIDER=mock harness` opens the same screen as `harness tui --provider mock`.

This is the screen after typing `summarise the readme` and pressing `Enter`, captured from a real session in a 110-column pseudo-terminal:

```text
❯ summarise the readme

● Reading the README.

◇ read_file README.md  ✓ 0ms
  ⎿      1    # Demo

● The README has one heading: Demo.



╭────────────────────────────────────────────────────────────────────────────────────────────────────────────╮
│❯ Ask Harness anything                                                                                      │
╰─────────────────────────────────────────────────── enter send · shift+enter newline · / commands · @ files ╯
 mock · 996c5236 · tui/ws                                                                     ctx ~0% · ↑0 ↓0
```

Type `/` for commands, `@` to attach a file by fuzzy search, and `/quit` to leave. The full key and command reference is in [tui.md](tui.md).

Outside a terminal it refuses to start:

```text
error: the terminal UI needs a terminal; use `harness run "task"` in scripts
```

## Where state lives

Everything Harness stores is under one directory: `~/.harness` by default, or wherever `--data-dir` or `HARNESS_DATA_DIR` points. If no home directory can be found, it is `.harness` in the current directory.

| Path under the data directory | What it is | Written by |
| --- | --- | --- |
| `sessions/<id>/session.json` | Snapshot of one conversation, rewritten atomically. | every run |
| `sessions/<id>/events.jsonl` | Append-only event log of that conversation. | every run |
| `checkpoints/<run id>/` | Original contents of the files a run changed, for [undo](sessions.md#checkpoints-and-rollback). | every run, unless `--no-checkpoint` |
| `settings.json` | Your settings. | you |
| `mcp.json` | Your MCP servers. | you |
| `mcp-trust.json` | Project MCP servers you approved. | `harness mcp trust` |
| `hooks.json` | Your hooks. | you |
| `AGENTS.md`, `CLAUDE.md`, `HARNESS.md`, `rules/*.md` | Your standing instructions. | you |
| `skills/`, `commands/`, `agents/` | Your skills, slash commands, and sub-agents. | you |
| `tui-history.jsonl` | Prompt history of the terminal UI. | the terminal UI |

A project keeps its own configuration in the repository: `.harness/settings.json`, `.harness/hooks.json`, `.mcp.json`, and so on. Those files are covered in [configuration](configuration.md) and [extending](extending.md). Project files that could widen what runs are ignored until you trust the project.

After the three runs above:

```sh
harness sessions
```

```text
ID         STATUS    MSGS  UPDATED   TITLE
692944eb   idle         4  just now  summarise the readme
1e706319   idle         4  just now  summarise the readme
0a5ecfb0   idle         2  just now  hello
```

The first column is a shortened id. Every command that takes a session accepts it, or any shorter prefix that is still unique: `harness show 692944eb`, `harness run "and then?" --resume 6929`. See [sessions](sessions.md).

## Flags you will use most

These work on `run`, `chat`, `tui`, and `serve`:

```text
-m, --model provider/model     which model to use
    --provider NAME            provider, when the model name alone is not enough
    --mode MODE                plan | ask (default) | accept-edits | auto
    --allow / --ask / --deny   permission rules, e.g. --allow 'bash(cargo test*)'
-c, --continue                 resume the latest session for this workspace
-r, --resume SESSION           resume a specific session
    --sandbox LEVEL            workspace | strict | read-only
    --max-steps N              model turns per run (default 200)
```

And these work on every command, before or after the subcommand:

```text
-C, --workspace DIR            the directory the agent works in (default: .)
    --data-dir DIR             state directory (default: ~/.harness)
    --json                     machine-readable output
-v, -vv                        more diagnostic logging, on standard error
```

Every command has `--help`.

## Next steps

- Decide how much the agent may do without asking: [permissions](permissions.md).
- Confine what its commands can touch: [sandbox](sandbox.md).
- Save your preferences: [configuration](configuration.md).
- Teach it about your project: [extending](extending.md).
