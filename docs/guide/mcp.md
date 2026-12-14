# MCP servers

The [Model Context Protocol](https://modelcontextprotocol.io) lets a separate program offer tools to the agent: a database client, an issue tracker, a browser. Harness starts the servers you configure and adds their tools to the model's tool list.

The stdio examples on this page were run with the server in [`examples/mcp`](../../examples/mcp/README.md), a complete MCP server in about a hundred lines of Python. The HTTP and SSE transports were not exercised while writing this page; they are described from [`crates/harness-mcp`](../../crates/harness-mcp/README.md), which also has the protocol details.

## Configuration

Servers are defined in JSON files with the `mcpServers` shape other MCP clients use. Three files are read; a server name defined in a later one replaces the earlier definition entirely.

| Order | File | Scope | Needs trust |
| --- | --- | --- | --- |
| 1 | `<data dir>/mcp.json` (`~/.harness/mcp.json`) | user | no |
| 2 | `<workspace>/.mcp.json` | project | **yes** |
| 3 | `<workspace>/.harness/mcp.json` | project | **yes** |

```json
{
  "mcpServers": {
    "demo": {
      "command": "python3",
      "args": ["server.py"]
    },
    "github": {
      "command": "github-mcp-server",
      "args": ["stdio"],
      "env": { "GITHUB_PERSONAL_ACCESS_TOKEN": "${GITHUB_TOKEN}" },
      "tools": { "allow": ["get_*", "list_*", "search_*"], "deny": ["*delete*"] }
    },
    "docs": {
      "type": "http",
      "url": "https://mcp.example.com/mcp",
      "bearer_token": "${DOCS_MCP_TOKEN}"
    },
    "legacy": {
      "type": "sse",
      "url": "http://localhost:8931/sse",
      "enabled": false
    }
  }
}
```

| Field | Applies to | Meaning |
| --- | --- | --- |
| `command`, `args` | stdio | Program and arguments. No shell is involved. |
| `env` | stdio | Extra environment variables for the server. |
| `cwd` | stdio | Working directory. For a project server it defaults to the workspace, and a relative path is resolved against it. |
| `type` | all | `"stdio"`, `"http"` (Streamable HTTP), or `"sse"` (the older HTTP+SSE transport). Optional: `command` implies `stdio`, `url` implies `http`. |
| `url` | http, sse | `http://` or `https://` endpoint. |
| `headers` | http, sse | Headers sent with every request. |
| `bearer_token` | http, sse | Shorthand for `Authorization: Bearer <token>`. |
| `enabled` | all | `false` keeps the definition without starting it. |
| `timeout_ms` | all | Budget for each request, including tool calls. Default 60000. |
| `startup_timeout_ms` | all | Budget for starting, initializing, and listing tools. Default 30000. |
| `tools.allow`, `tools.deny` | all | Patterns over the server's own tool names; `*` matches any run of characters. Deny wins. Without `allow`, everything not denied is offered. |

Unknown fields are ignored, so a file shared with another MCP client keeps working.

A server name may use letters, digits, `_`, and `-`, up to 32 characters, and may not contain `__`, because tools are named `mcp__<server>__<tool>`.

### Environment variables in a definition

`command`, `args`, `env` values, `cwd`, `url`, `headers` values, and `bearer_token` may contain `${VAR}` or `${VAR:-default}`. An unset variable without a default makes that one server fail with a message naming the field:

```text
needs-env [invalid] failed: `bearer_token`: environment variable DOCS_MCP_TOKEN is not set; export it or provide a default with ${DOCS_MCP_TOKEN:-value}
```

A stdio server does **not** inherit Harness's environment, which usually holds your model API keys. It gets a short list of basics (`PATH`, `HOME`, locale, temporary directory, proxy settings) plus its own `env` block. To give a server a credential, name it explicitly as in the `github` example.

## `harness mcp list`

`list` starts every configured server, waits for them to settle, prints their state and tools, and stops them again. It is the way to check a configuration.

```sh
cd examples/mcp
harness mcp list
```

```text
demo [stdio] needs trust (run `harness mcp trust demo`)
```

One line per server, then the tool names of the ones that are ready. The states, from a deliberately mixed configuration:

```text
issue: /tmp/demo/data/mcp.json: server "bad__name": server name "bad__name" must not contain `__`, which separates the server from the tool name; rename it
bad__name [invalid] failed: server name "bad__name" must not contain `__`, …
broken [stdio] failed: MCP server failed to start: could not run "definitely-not-a-real-binary": No such file or directory (os error 2); check that the command is installed and on PATH
demo [stdio] needs trust (run `harness mcp trust demo`)
mine [stdio] ready, 1 tool(s)
off [stdio] disabled
  mcp__mine__add
```

| State | Meaning |
| --- | --- |
| `ready, N tool(s)` | Connected. Its tools are available. |
| `needs trust` | A project server you have not approved. Not started. |
| `disabled` | `"enabled": false`. Not started. |
| `failed: …` | Not running. The message says why and includes the end of a stdio server's standard error. |
| `still starting` | It had not finished initializing when the 15-second startup wait ended. |

One bad definition never stops the others from loading. With nothing configured:

```text
No MCP servers are configured. Add them to /tmp/demo/data/mcp.json or to .mcp.json in the workspace.
```

`harness --json mcp list` prints the same information as JSON:

```json
{
  "issues": [],
  "servers": [
    {
      "name": "demo",
      "state": "demo [stdio] ready, 2 tool(s)",
      "summary": "stdio: python3 server.py",
      "tool_count": 2,
      "transport": "stdio"
    }
  ],
  "tools": [
    "mcp__demo__add",
    "mcp__demo__word_count"
  ]
}
```

## Trust

A project's MCP file is repository content, and a stdio definition is a command to execute. A server from `.mcp.json` or `.harness/mcp.json` is therefore not started until you approve it. Servers in your own `mcp.json` need no approval.

There are two ways to approve:

**One server**, with `harness mcp trust`:

```sh
harness mcp trust demo
harness mcp list
```

```text
trusted `demo`: stdio: python3 server.py
demo [stdio] ready, 2 tool(s)
  mcp__demo__add
  mcp__demo__word_count
```

The command prints what you are approving. The approval is stored in `<data dir>/mcp-trust.json`, readable only by you, keyed by workspace path and server name:

```json
{
  "version": 1,
  "trusted": {
    "/tmp/demo/ws": {
      "demo": "sha256:6bc55596ddabc677f347d3c60c9dd91e5fd8d838092215ea5409fb14863b3c70"
    }
  }
}
```

The value is a fingerprint of the definition as written. **Editing the definition revokes the approval**: after adding an argument to `args`, `list` shows `needs trust` again until you re-run `trust`. Reverting the edit restores the old fingerprint and the approval with it. The fingerprint is taken before `${VAR}` expansion, so rotating a token does not revoke anything and no secret is stored.

The fingerprint covers the definition, not the program it names. Approving `python3 server.py` approves whatever `server.py` contains each time it runs.

**The whole project**, by adding the workspace to [`trusted_projects`](configuration.md#project-trust) in your settings. All of its servers then start. `harness mcp list` does not take `trusted_projects` into account and still reports such servers as `needs trust`, although runs start them; see [known issues](KNOWN_ISSUES.md#harness-mcp-list-ignores-trusted_projects).

Withdraw an approval with `untrust`:

```sh
harness mcp untrust demo
```

```text
`demo` is no longer trusted for this workspace
```

Other answers you may see:

| Command | Output |
| --- | --- |
| `harness mcp trust nope` | ``error: no MCP server named `nope` is configured (known: demo)`` |
| `harness mcp trust mine` (a server from your own `mcp.json`) | `` `mine` comes from your own configuration and needs no trust`` |
| `harness mcp untrust demo` (again) | `` `demo` was not trusted for this workspace`` |

## In a session

When Harness starts, servers are started in parallel and given up to 15 seconds between them to become ready; a slow one is left behind rather than delaying the session. Any server that is not ready or disabled is mentioned once on standard error:

```text
mcp: demo [stdio] needs trust (run `harness mcp trust demo`)
```

That line is not printed with `--json` or `--stream-json`. A model that then asks for the server's tool gets `unknown tool: mcp__demo__add`.

For each ready server:

- every tool it offers (after `tools.allow` and `tools.deny`) is added as `mcp__<server>__<tool>`;
- the `instructions` it returned at initialization, if any, are added to the system prompt:

  ```text
  # MCP servers
  ## demo
  Use `add` for arithmetic and `word_count` to measure text.
  ```

- if any ready server offers resources, two more tools appear: `mcp_list_resources` and `mcp_read_resource`.

A scripted run that calls the example server three times, the last with a bad argument:

```sh
harness run "add and count" --provider mock --mode auto
```

```text
session 8e624e4d · mock/mock · mode auto
● mcp__demo__add {"a":2,"b":3}
  └ done in 0 ms
● mcp__demo__word_count {"text":"the quick brown fox"}
  └ done in 0 ms
● mcp__demo__add {"a":"two","b":3}
  └ failed in 0 ms
    I/O failed for mcp__demo__add: `a` and `b` must both be numbers
2 + 3 = 5, and the sentence has 4 words.
  0 in · 0 out
```

When a tool reports an error, the server's message reaches the model, here behind the prefix `I/O failed for …`. The prefix is misleading (nothing went wrong with input or output); the text after it is the server's own.

### Permissions

Harness does not know what an MCP tool does, so every one is of kind "other":

| Mode | MCP tool call |
| --- | --- |
| `plan` | refused: `plan mode is read-only; other tools are unavailable until the plan is approved` |
| `ask`, `accept-edits` | asks; without a terminal, `other tool requires approval, and this run is non-interactive …` |
| `auto` | runs |

Use [rules](permissions.md#rules) to pre-approve the ones you are comfortable with:

```sh
harness run "…" --allow 'mcp__demo__*'                 # every tool of one server
harness run "…" --allow mcp__github__get_issue          # one tool
harness run "…" --mode auto --deny 'mcp__github__*delete*'
```

To keep a tool away from the model altogether, rather than refusing it when called, use `tools.deny` in the server's definition.

MCP servers are not confined by the [sandbox](sandbox.md), which wraps only shell commands.

### Turning MCP off

`--no-mcp`, or `"mcp": false` in settings, starts no servers for that session.

## Limits

- **Startup wait**: 15 seconds for all servers together when a session starts. A server still starting then is skipped for the session, whatever its own `startup_timeout_ms` says.
- **Per-request timeout**: `timeout_ms`, 60 seconds by default.
- **Reconnection**: a server that was ready and then exits is restarted with backoff, up to five times. A server that never became ready is not retried.
- **Authentication**: only static credentials (`headers`, `bearer_token`). The OAuth flow is not implemented, so servers that require it cannot be used unless they also accept a token.
- **Not supported**: sampling, elicitation, and roots (requests a server makes of the client), and resource subscriptions. A server's prompts are not turned into slash commands.
- **Sizes** (defaults): 4 MiB per message, 1024 tools per server, 8 KiB of tool description passed to the model, 64 KiB of captured standard error, 1 MiB and 256 servers per configuration file.
- A stdio server must write only JSON-RPC to standard output. Stray output lines are skipped; put diagnostics on standard error, where `list` will show their tail if the server fails.

## Writing a server

[`examples/mcp/server.py`](../../examples/mcp/server.py) is a working starting point: it answers `initialize`, `tools/list`, `tools/call`, and `ping`, ignores notifications, and reports tool failures with `isError`. Its README walks through trusting it and calling it offline.
