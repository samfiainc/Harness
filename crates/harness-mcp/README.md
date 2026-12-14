# harness-mcp

A [Model Context Protocol](https://modelcontextprotocol.io) client layer for Harness. It loads
server definitions, connects over stdio, Streamable HTTP or legacy HTTP+SSE, supervises the
connections, and exposes every server's tools as `harness_tools::Tool`s.

It speaks protocol revision **2025-06-18** and also accepts servers that answer with
**2025-03-26** or **2024-11-05**.

## Configuration

Servers are defined in JSON files using the widely shared `mcpServers` shape. Three locations are
read, later ones overriding earlier ones server by server:

| Order | File | Scope |
| --- | --- | --- |
| 1 | `~/.harness/mcp.json` | user |
| 2 | `<workspace>/.mcp.json` | project |
| 3 | `<workspace>/.harness/mcp.json` | project |

A name defined in a later file replaces the earlier definition entirely, even when the later one
is invalid, so a mistake is reported rather than silently papered over by an older definition.

```json
{
  "mcpServers": {
    "filesystem": {
      "command": "npx",
      "args": ["-y", "@modelcontextprotocol/server-filesystem", "${HOME}/projects"]
    },

    "github": {
      "command": "github-mcp-server",
      "args": ["stdio"],
      "env": { "GITHUB_PERSONAL_ACCESS_TOKEN": "${GITHUB_TOKEN}" },
      "cwd": "tools",
      "timeout_ms": 120000,
      "startup_timeout_ms": 20000,
      "tools": { "allow": ["get_*", "list_*", "search_*"], "deny": ["*delete*"] }
    },

    "docs": {
      "type": "http",
      "url": "https://mcp.example.com/mcp",
      "headers": { "X-Workspace": "${DOCS_WORKSPACE:-default}" },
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

### Fields

| Field | Applies to | Meaning |
| --- | --- | --- |
| `type` | all | `"stdio"`, `"http"` (Streamable HTTP; `"streamable-http"` also accepted) or `"sse"` (legacy HTTP+SSE). Optional: `command` implies `stdio`, `url` implies `http`. |
| `command`, `args` | stdio | Program and arguments. No shell is involved. |
| `env` | stdio | Extra environment variables for the server. |
| `cwd` | stdio | Working directory. Relative paths in a project file resolve against the workspace, which is also the default for project servers. |
| `url` | http, sse | `http://` or `https://` endpoint. |
| `headers` | http, sse | Static headers sent with every request. |
| `bearer_token` | http, sse | Shorthand for `Authorization: Bearer <token>`. |
| `enabled` | all | `false` keeps the definition but does not start it. `"disabled": true` is accepted as an alias. |
| `timeout_ms` | all | Budget for each request, including tool calls. Default 60000. |
| `startup_timeout_ms` | all | Budget for spawning or connecting, initializing and listing tools. Default 30000. |
| `tools.allow`, `tools.deny` | all | Patterns over the server's own tool names; `*` matches any run of characters. Deny wins. Without `allow`, everything not denied is exposed. |

Unknown fields are ignored so files shared with other MCP clients keep working.

Server names may contain ASCII letters, digits, `_` and `-`, up to 32 characters. They may not
contain `__` or start or end with `_`, because tools are exposed as `mcp__<server>__<tool>` and
the name must be recoverable from that.

### Environment expansion

`command`, `args`, `env` values, `cwd`, `url`, `headers` values and `bearer_token` are expanded:

| Syntax | Result |
| --- | --- |
| `${VAR}` | The variable's value. An unset variable is an error naming the field and the variable. |
| `${VAR:-default}` | The value, or `default` when the variable is unset or empty. |
| `$${` | A literal `${`. |

Any other `$` is left alone. Expansion goes through the `EnvLookup` trait, so embedders and tests
can supply variables without touching the process environment.

### What a stdio server inherits

Harness's own environment usually contains model-provider API keys. A server started from
configuration therefore does **not** inherit it wholesale. It receives the variables listed in
`INHERITED_ENV_VARS` (identity, `PATH`, locale, temp directories, proxy and CA settings) plus its
`env` block. To hand a server a credential, say so explicitly:

```json
"env": { "GITHUB_PERSONAL_ACCESS_TOKEN": "${GITHUB_TOKEN}" }
```

### Validation

Loading never fails as a whole. A file that cannot be parsed, or one bad definition, becomes a
`ConfigIssue` and every other server still loads. `McpManager` shows a server with an invalid
definition as `Failed` with the message, for example:

```text
.mcp.json: server "github": `env.GITHUB_PERSONAL_ACCESS_TOKEN`: environment variable GITHUB_TOKEN
is not set; export it or provide a default with ${GITHUB_TOKEN:-value}
```

## Trust for project servers

A project file is repository content, and a stdio definition runs an arbitrary command. Servers
from project scope therefore `requires_trust()` and are not started until the user agrees once.

Each definition has a `fingerprint()`: a SHA-256 over the server name and the definition exactly
as written, before environment expansion. Key order and whitespace do not matter; any real edit
changes it. Because it is computed before expansion, rotating a token does not invalidate trust
and no secret is hashed into the trust file.

`TrustStore` persists approvals in `~/.harness/mcp-trust.json`, keyed by workspace path and
server name, written atomically with owner-only permissions. A corrupt store is an error rather
than an empty store, so saving cannot silently drop earlier approvals.

```rust
use harness_mcp::*;

async fn start(workspace: &std::path::Path) -> Result<McpManager, McpError> {
    let locations = McpConfigLocations::from_env(Some(workspace.to_path_buf()), &ProcessEnv);
    let servers = load_mcp_config(&locations, &ProcessEnv);
    for issue in &servers.issues {
        eprintln!("mcp: {issue}");
    }

    let store_path = locations.trust_store_path().expect("home directory");
    let mut store = TrustStore::load(store_path)?;
    let options = McpManagerOptions {
        trusted_fingerprints: store.trusted_fingerprints(workspace),
        ..McpManagerOptions::default()
    };
    let manager = McpManager::start(servers.clone(), options);
    manager.wait_until_settled().await;

    for status in manager.statuses() {
        if status.state == McpServerState::NeedsTrust {
            // Ask the user, showing `status.summary`; then, if they agree:
            let server = servers.get(&status.name).expect("listed server");
            store.trust(workspace, server);
            store.save()?;
            manager.approve(&status.name).await?;
        }
    }
    Ok(manager)
}
```

## Using the manager

`McpManager::start` returns immediately and starts every enabled, trusted server concurrently.
Servers are independent: one that is slow, crashes, or is misconfigured never delays the others.

| State | Meaning |
| --- | --- |
| `Starting` | Spawning or connecting, initializing, listing tools. Bounded by `startup_timeout_ms`. |
| `Ready` | Connected; its tools are in `tools()`. |
| `Failed { error }` | Not running. The message says why, includes the tail of a stdio server's stderr, and says when a reconnect is scheduled. |
| `Disabled` | `"enabled": false`. |
| `NeedsTrust` | A project definition awaiting `approve()`. |

* `statuses()` / `status(name)` — snapshots for a status display, including the server's
  `instructions` for the system prompt.
* `tools()` — one `SharedTool` per exposed tool, plus the resource meta-tools when any ready
  server offers resources. Register them in a `ToolRegistry`.
* `subscribe()` — a `watch` counter that changes whenever a state or tool list changes; rebuild
  the registry when it does.
* `restart(name)` / `approve(name)` — (re)start one server and wait for the outcome.
* `client(name)` — the live `McpClient`, for prompts, resources and logging.
* `stderr(name)` — recent stderr of a stdio server, live or last exited.
* `shutdown()` — stop everything gracefully. Dropping the manager stops everything immediately.

A tool handed out earlier stays valid across reconnects: each call goes to the current
connection, and fails with an explanation while the server is down.

### Reconnection

When a server that was `Ready` loses its connection (a stdio process exits, a legacy event
stream ends), it is restarted with exponential backoff per `ReconnectPolicy` (500 ms doubling to
30 s, five attempts by default). A connection must stay up for `stable_after` to reset the
attempt counter, so a server that starts and immediately crashes is not restarted forever. A
server that never became ready is not retried automatically; fix it and call `restart`.

## Tools

Each server tool becomes a `McpToolAdapter` implementing `harness_tools::Tool`:

* **Name** — `mcp__<server>__<tool>`. Characters outside `[a-zA-Z0-9_-]` become `_`. If that
  changed the name, or the result would exceed 64 bytes, the name is cut and suffixed with `_`
  and eight hex digits of a hash of the original names. The result depends only on the server
  and tool names, so it is stable across runs.
* **Schema** — passed through. A missing or non-object schema becomes `{"type": "object"}`.
* **Cancellation** — when the context's token fires, the timeout elapses, or the call's future is
  dropped (as `ToolRegistry` does at its deadline), the server receives
  `notifications/cancelled`.
* **Output** — text blocks joined by newlines; images, audio and binary resources replaced by a
  one-line placeholder with type and size; `structuredContent` rendered as JSON when there is no
  text. Everything is bounded by `ToolContext::max_output_bytes`, with a note when truncated.
  `ToolOutput::structured` carries the server and tool names, per-block metadata and
  `structuredContent` when it fits.
* **Errors** — a result with `isError: true` and protocol failures become `ToolError`s.
  JSON-RPC "invalid params" maps to `InvalidArguments`; cancellation and timeouts map to their
  own variants.

Two meta-tools cover resources across all servers: `mcp_list_resources` (optionally filtered by
`server`) and `mcp_read_resource` (`server`, `uri`).

## Using a client directly

```rust
use harness_mcp::*;
use tokio_util::sync::CancellationToken;

async fn demo() -> Result<(), McpError> {
    let headers = Default::default();
    let client = McpClient::connect_http("http://localhost:3000/mcp", &headers, McpConfig::default()).await?;
    let tools = client.list_tools(CancellationToken::new()).await?;
    let result = client
        .call_tool(&tools[0].name, serde_json::json!({}), CancellationToken::new())
        .await?;
    println!("{}", render_tool_result(&result, 16 * 1024).text);
    client.shutdown().await;
    Ok(())
}
```

`McpClient` covers `tools/list` (paginated) and `tools/call`, `resources/list`,
`resources/templates/list`, `resources/read`, `prompts/list`, `prompts/get`, `ping`,
`logging/setLevel`, and `request` for anything else. `RequestOptions` sets a per-request timeout,
a cancellation token and a channel for `notifications/progress`. Server notifications, including
log messages and list changes, are available from `subscribe_notifications`.

## Transports

**stdio** — newline-delimited JSON-RPC over a child's stdin/stdout. stderr is captured into a
bounded ring buffer (64 KiB by default) instead of reaching the terminal. Shutdown closes stdin,
waits `shutdown_grace` (2 s), then kills; the child is also killed if the client is dropped.

**Streamable HTTP** — every message is a POST accepting `application/json` and
`text/event-stream`. The session ID from initialization is echoed in `Mcp-Session-Id`, and the
negotiated revision in `MCP-Protocol-Version`. An optional GET stream delivers server-initiated
messages and resumes with `Last-Event-ID`; a `405` simply means the server has none. When the
server answers `404` for a known session, the transport initializes a new session, retries the
request, and emits `notifications/tools/list_changed` so cached tool lists are refreshed.
Shutdown sends `DELETE`.

**HTTP+SSE (legacy)** — a GET event stream whose first event names the POST endpoint. The
endpoint must be on the same origin as the stream.

### Authentication

Only static credentials from configuration are supported: `headers` and `bearer_token`. A `401`
or `403` is reported with a hint naming those settings.

**OAuth is future work.** The 2025-06-18 authorization flow (protected-resource metadata
discovery from `WWW-Authenticate`, authorization-server metadata, dynamic client registration,
PKCE, resource indicators, token refresh and storage) is not implemented. Servers that require it
cannot be used yet unless they also accept a static token.

### Not implemented

* Client features servers may request: `roots/list`, `sampling/createMessage` and
  `elicitation/create` are answered with "method not found". The client advertises no
  capabilities, so compliant servers do not ask.
* Resource subscriptions and argument completion.
* Falling back from Streamable HTTP to HTTP+SSE automatically; choose with `type`.

## Limits

Nothing a server sends is buffered without bound. Defaults, all adjustable through `McpConfig`:

| Limit | Default |
| --- | --- |
| One message, either direction, any transport | 4 MiB |
| Queued outbound messages | 32 |
| Received messages awaiting routing (then the transport stops reading) | 64 |
| Notifications retained per subscriber (older ones are dropped) | 64 |
| Tools per server | 1024 |
| Resources, templates or prompts per listing | 10000 |
| Pages per listing | 100 |
| Captured stderr | 64 KiB |
| Tool description passed to the model | 8 KiB |
| Configuration file | 1 MiB, 256 servers |

Messages that are not valid JSON-RPC are counted (`malformed_message_count`) and skipped, so a
server that prints to stdout does not break the session. A line or event over the size limit
closes the connection. A response whose ID is unknown or already answered is ignored.
