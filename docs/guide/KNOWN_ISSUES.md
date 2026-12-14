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
