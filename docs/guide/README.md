# Harness user guide

How to install, configure, and use Harness, written against the binary as it behaves today. Commands and output in these pages were produced by running `harness`; where something could not be exercised offline (live model providers, Linux), the page says so.

New here? Read [getting started](getting-started.md), then [permissions](permissions.md).

## Using Harness

| Page | What it covers |
| --- | --- |
| [Getting started](getting-started.md) | Install, `harness doctor`, choosing a model, a first run in each interface, where state lives. |
| [The terminal UI](tui.md) | Keys, commands, the approval dialog, the session picker. |
| [Sessions](sessions.md) | Resume, fork, export, verify, checkpoints and rollback, what happens in long sessions. |
| [Troubleshooting](troubleshooting.md) | Error messages and symptoms, and what to do about each. |

## Controlling what it may do

| Page | What it covers |
| --- | --- |
| [Permissions](permissions.md) | Modes, rules, command classification, approval prompts, unattended runs. |
| [Sandbox](sandbox.md) | Confining shell commands with the operating system: levels, what is and is not confined, toolchain fixes. |
| [Configuration](configuration.md) | `settings.json` reference, precedence, environment variables, project trust. |

## Extending it

| Page | What it covers |
| --- | --- |
| [Extending](extending.md) | Instruction files, skills, slash commands, custom agents, hooks. |
| [MCP servers](mcp.md) | Adding tools from Model Context Protocol servers; `harness mcp list`, `trust`, `untrust`. |
| [Language servers](lsp.md) | `--lsp`: diagnostics after edits and code navigation. |

## Building on it

| Page | What it covers |
| --- | --- |
| [Automation](automation.md) | `harness run` in scripts and CI: JSON report, event stream, exit codes, GitHub Actions, pre-commit. |
| [The HTTP API](server.md) | `harness serve`: authentication, and a complete session with `curl`. |

## Examples

Ready-to-copy setups under [`examples/`](../../examples), each with a README and an offline walkthrough that was run against the binary:

| Example | What it is |
| --- | --- |
| [`rust-project`](../../examples/rust-project/README.md) | A crate with settings, cargo permission rules, a skill, a `/review` command, and a formatter hook. |
| [`hooks`](../../examples/hooks/README.md) | Four hooks: protect paths, format after edits, require passing tests before stopping, add context to prompts. |
| [`mcp`](../../examples/mcp/README.md) | A minimal MCP server in Python with its configuration. |
| [`strict-ci`](../../examples/strict-ci/README.md) | A plan-mode review bot for CI, with a script that turns the JSON report into an exit status. |

## Known issues

[KNOWN_ISSUES.md](KNOWN_ISSUES.md) lists the places where the binary and the existing documentation disagree, and defects found while writing this guide, each with a reproduction. The guide documents the behaviour as it is; read that page before relying on deny rules, project trust, or undo for anything important.

## Conventions

Examples use a throwaway workspace and state directory so they never touch your real `~/.harness`:

```sh
export DEMO=$(mktemp -d)
mkdir -p "$DEMO/ws" "$DEMO/data"
export HARNESS_DATA_DIR="$DEMO/data"
cd "$DEMO/ws"
```

Output that includes a path shows `$DEMO` as `/tmp/demo`. Session ids, run ids, timestamps, and durations differ on every run.

Most examples use the offline provider (`--provider mock`) with a script of model turns in `HARNESS_MOCK_SCRIPT`, so that they are reproducible without an API key. It is described in [getting started](getting-started.md#the-offline-provider).

## Checking this guide

[`test_docs.sh`](test_docs.sh) re-runs the offline examples from these pages against a freshly built binary and fails if the documented output no longer matches:

```sh
cargo build -p harness
sh docs/guide/test_docs.sh
```

## Related documents

- [README](../../README.md): overview and status.
- [ARCHITECTURE.md](../ARCHITECTURE.md): how the pieces fit together.
- [TOOLS.md](../TOOLS.md): the process, planning, web, and git tools in detail.
- Crate READMEs under [`crates/`](../../crates): file formats and library APIs.
