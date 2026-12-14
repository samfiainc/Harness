# harness-server

Headless remote-control API for the Harness runtime: a versioned REST surface,
resumable server-sent event streams and a JSON-RPC WebSocket over one
`harness_runtime::Agent`. It is what IDE extensions, web UIs and CI jobs talk
to when there is no terminal.

- **REST under `/v1`** for sessions, runs, transcripts, approvals and export.
- **SSE** with `Last-Event-ID` resume: durable replay, then live, with no gaps
  and no duplicates.
- **WebSocket** speaking JSON-RPC 2.0, with every runtime event pushed as a
  notification.
- **Safe by default**: loopback bind, `Host`/`Origin` validation, optional
  bearer token, body limits, per-route timeouts and run concurrency limits.
- **One error shape**: RFC 9457 problem details with a stable `code`.
- **OpenAPI 3.1** at `/v1/openapi.json` ([`openapi.json`](openapi.json)).

## Embedding

```rust,no_run
use std::sync::Arc;

use harness_core::RuntimeConfig;
use harness_provider::ScriptedProvider;
use harness_runtime::{Agent, MemoryStore};
use harness_server::{Server, ServerConfig};
use harness_tools::ToolRegistry;

# async fn run() -> Result<(), Box<dyn std::error::Error>> {
let agent = Agent::new(
    Arc::new(ScriptedProvider::text("hello")),
    Arc::new(MemoryStore::new()),
    ToolRegistry::new(),
    RuntimeConfig::default(),
);

// Defaults overlaid with HARNESS_SERVER_* environment variables.
let server = Server::with_config(agent, ServerConfig::from_env()?)?;
let handle = server.bind().await?;
println!("listening on {}", handle.url());

tokio::signal::ctrl_c().await?;
let report = handle.shutdown().await?;
println!("cancelled {} run(s)", report.cancelled_runs);
# Ok(())
# }
```

`Server::router()` returns the plain `axum::Router` if you want to mount it in
your own application; `Server::serve(listener, shutdown_signal)` serves on a
listener you already own.

## Configuration

| `ServerConfig` field | Default | Environment variable |
| --- | --- | --- |
| `bind_addr` | `127.0.0.1:4096` | `HARNESS_SERVER_BIND` |
| `auth_token` | none | `HARNESS_SERVER_TOKEN` |
| `allowed_hosts` | none besides loopback | `HARNESS_SERVER_ALLOWED_HOSTS` (comma-separated) |
| `allowed_origins` | none | `HARNESS_SERVER_ALLOWED_ORIGINS` (comma-separated) |
| `max_body_bytes` | 64 KiB | |
| `request_timeout` | 30 s | |
| `admission_timeout` | 120 s | |
| `max_concurrent_runs` | 4 | |
| `run_retry_after` | 1 s | |
| `max_retained_runs` | 1024 | |
| `keep_alive_interval` | 15 s | |
| `shutdown_grace` | 10 s | |

## Security model

A local agent server can read and write your working tree, so it must not be
reachable by anything other than the clients you intend.

- **Loopback by default.** Serving on a non-loopback address without
  `auth_token` is refused (`ServeError::InsecureBind`).
- **`Host` validation** stops DNS rebinding. Only `localhost`, `127.0.0.1`,
  `[::1]` and names in `allowed_hosts` are accepted; anything else is
  `403 host_not_allowed`.
- **`Origin` validation** stops drive-by requests from web pages, including
  WebSocket upgrades, which CORS does not protect. A request carrying an
  `Origin` that is not in `allowed_origins`, or a cross-site
  `Sec-Fetch-Site`, is `403 origin_not_allowed`. CLI and IDE clients send
  neither header and are unaffected.
- **CORS** headers and preflight answers are only produced for origins in
  `allowed_origins`. There is no wildcard.
- **Bearer auth.** With `auth_token` set, every route except `GET /v1/health`
  requires `Authorization: Bearer <token>` and answers `401` with
  `WWW-Authenticate` otherwise. The server keeps only a SHA-256 digest of the
  token and compares digests in constant time. Browsers, which cannot set
  headers on WebSocket upgrades, may offer the subprotocols
  `harness.v1, harness.bearer.<token>` instead.
- **Limits.** Bodies and WebSocket messages over `max_body_bytes` are rejected
  (`413` / close code 1009); ordinary routes are bound by `request_timeout`;
  at most `max_concurrent_runs` runs execute at once (`429` with
  `Retry-After`).
- **No secrets in errors.** Provider and storage failures are logged and
  reduced to a generic description; credentials are never echoed.

## Routes

| Method | Path | Purpose |
| --- | --- | --- |
| GET | `/v1/health` | Liveness (never needs a token) |
| GET | `/v1/version` | Server and protocol versions |
| GET | `/v1/openapi.json` | OpenAPI 3.1 document |
| GET | `/v1/sessions` | List sessions: `limit`, `cursor`, `status`, `workspace` |
| POST | `/v1/sessions` | Create a session: `{"workspace": "/abs/path"}` |
| GET | `/v1/sessions/{session_id}` | Session snapshot |
| DELETE | `/v1/sessions/{session_id}` | Delete a session |
| GET | `/v1/sessions/{session_id}/messages` | Transcript pages: `limit`, `cursor` |
| GET | `/v1/sessions/{session_id}/events` | Durable event replay: `after`, `limit` |
| GET | `/v1/sessions/{session_id}/stream` | SSE: replay after `Last-Event-ID`, then live |
| GET | `/v1/events` | SSE: live events of every session |
| GET | `/v1/ws` | JSON-RPC 2.0 over WebSocket |
| POST | `/v1/sessions/{session_id}/runs` | Start a run; returns the run id immediately |
| GET | `/v1/sessions/{session_id}/runs/{run_id}` | Run status and report |
| POST | `/v1/sessions/{session_id}/runs/{run_id}/cancel` | Cancel an active run |
| POST | `/v1/sessions/{session_id}/runs/{run_id}/steer` | Queue guidance for an active run |
| POST | `/v1/sessions/{session_id}/fork` | Copy a session and its history |
| GET | `/v1/sessions/{session_id}/export` | Transcript: `format=json\|markdown`, `include_events` |
| GET | `/v1/sessions/{session_id}/approvals` | Tool calls awaiting a decision |
| POST | `/v1/sessions/{session_id}/approvals/{call_id}` | Approve or deny a tool call |
| POST | `/v1/sessions/{session_id}/admissions` | Deprecated: run and wait for the result |

Identifiers are UUIDs and may carry their display prefix (`ses_…`, `run_…`).
`Server::routes()` returns this table programmatically; a test keeps it, the
router and `openapi.json` in agreement.

## curl walkthrough

```sh
BASE=http://127.0.0.1:4096
# Only needed when the server was started with HARNESS_SERVER_TOKEN:
AUTH="Authorization: Bearer $HARNESS_SERVER_TOKEN"

curl -s $BASE/v1/health
# {"status":"ok","version":"0.1.0"}

# Create a session for a workspace directory.
SESSION=$(curl -s -H "$AUTH" -H 'content-type: application/json' \
  -d "{\"workspace\": \"$PWD\"}" $BASE/v1/sessions | jq -r .id)

# Start a run. The response arrives as soon as the run id exists.
RUN=$(curl -s -H "$AUTH" -H 'content-type: application/json' \
  -d '{"prompt": "Summarise the README"}' \
  $BASE/v1/sessions/$SESSION/runs | jq -r .run_id)

# Follow the session live (Ctrl-C to stop) ...
curl -N -H "$AUTH" $BASE/v1/sessions/$SESSION/stream
# event: run_started
# id: 2
# data: {"id":"…","session_id":"…","sequence":2,"run_id":"…","kind":{"type":"run_started","data":{"model":"…"}}}

# ... and resume after a disconnect without missing or repeating anything.
curl -N -H "$AUTH" -H 'Last-Event-ID: 2' $BASE/v1/sessions/$SESSION/stream

# Poll the run instead of streaming.
curl -s -H "$AUTH" $BASE/v1/sessions/$SESSION/runs/$RUN
# {"run_id":"…","session_id":"…","status":"completed","cancel_requested":false,
#  "reason":"completed","steps":1,"response":"…","usage":{…}, …}

# Cancel, steer, or answer an approval while a run is active.
curl -s -X POST -H "$AUTH" $BASE/v1/sessions/$SESSION/runs/$RUN/cancel
curl -s -H "$AUTH" -H 'content-type: application/json' \
  -d '{"message": "Prefer the smaller change"}' \
  $BASE/v1/sessions/$SESSION/runs/$RUN/steer
curl -s -H "$AUTH" -H 'content-type: application/json' \
  -d '{"decision": "approve"}' \
  $BASE/v1/sessions/$SESSION/approvals/call_123

# Page through history.
curl -s -H "$AUTH" "$BASE/v1/sessions?limit=20&status=idle"
curl -s -H "$AUTH" "$BASE/v1/sessions/$SESSION/messages?limit=50"
curl -s -H "$AUTH" "$BASE/v1/sessions/$SESSION/events?after=0&limit=100"

# Fork, export, delete.
curl -s -X POST -H "$AUTH" $BASE/v1/sessions/$SESSION/fork
curl -s -H "$AUTH" "$BASE/v1/sessions/$SESSION/export?format=markdown"
curl -s -X DELETE -H "$AUTH" $BASE/v1/sessions/$SESSION
```

### Pagination

List responses carry `next_cursor`; pass it back as `cursor` until it is
`null`. Sessions are ordered by most recent update, so a session updated
between two page requests can move; use a `status`/`workspace` filter or
re-list when exactness matters. `limit` defaults to 50 and is clamped to 200.
Event replay uses the event sequence itself: pass the response's `next_after`
as `after` while `has_more` is true.

## Event streams

Every event has a per-session `sequence` starting at 1 with no holes.

`GET /v1/sessions/{id}/stream` sends one SSE frame per event with
`id: <sequence>`, `event: <kind>` and the JSON event as `data`. On connect it
replays everything after `?after=<sequence>` or `Last-Event-ID` (the query
parameter wins; neither means "from the start"), then switches to live
delivery. The handoff, and recovery when a slow consumer falls behind the
runtime's broadcast buffer, are both served from the durable log, so a client
sees each sequence exactly once and in order. Other frames:

| `event` | Meaning |
| --- | --- |
| `: keepalive` (comment) | Sent every `keep_alive_interval` while idle |
| `resync` | Durable history moved backwards; the stream restarts from sequence 1 |
| `stream_error` | A problem document; the stream ends, reconnect with your cursor |

A cursor outside the available history is `409 resync_required`, with
`details.latest_sequence` to restart from.

`GET /v1/events` multiplexes all sessions from the moment of connection. It
has no global order and therefore no `id` and no resume; it does preserve
per-session order and completeness. Use it to discover activity and the
per-session stream to follow a session exactly.

Event kinds: `session_created`, `run_started`, `run_finished`,
`run_cancelled`, `message`, `text_delta`, `reasoning_delta`,
`tool_call_started`, `tool_call_finished`, `approval_requested`,
`approval_resolved`, `warning`, `error`, `checkpoint` (after `run_started`,
naming the run's rollback point). `run_cancelled` is reserved: a cancelled run
ends with `run_finished` and reason `cancelled`.

## WebSocket (JSON-RPC 2.0)

Connect to `GET /v1/ws` (subprotocol `harness.v1`, optional).

| Method | Params | Result |
| --- | --- | --- |
| `session.create` | `{workspace}` | Session |
| `run.start` | `{session_id, prompt}` | Run |
| `run.cancel` | `{session_id, run_id}` | Run |
| `run.steer` | `{session_id, run_id, message}` | `{accepted: true}` |
| `approval.respond` | `{session_id, call_id, decision, reason?}` | Receipt |

```text
--> {"jsonrpc":"2.0","id":1,"method":"run.start","params":{"session_id":"…","prompt":"hi"}}
<-- {"jsonrpc":"2.0","id":1,"result":{"run_id":"…","status":"running", …}}
<-- {"jsonrpc":"2.0","method":"event","params":{"sequence":2,"kind":{"type":"run_started", …}, …}}
```

The server pushes every event of every session as an `event` notification
(same guarantees as `/v1/events`). Batches of up to 16 requests are supported;
requests without an `id` are notifications and are never answered. Errors use
the standard codes (`-32700`, `-32600`, `-32601`, `-32602`, `-32603`);
requests that were valid but failed use `-32000` and carry the REST problem
document in `error.data`, so `error.data.code` is the same stable code.

## Errors

Every failure, on every route, is `application/problem+json`:

```json
{
  "type": "urn:harness:problem:session_busy",
  "title": "Conflict",
  "status": 409,
  "code": "session_busy",
  "detail": "another run is already active for this session"
}
```

Branch on `code`; `detail` is for people and may change. Some codes add a
`details` object (for example `resync_required`, `run_not_active`,
`provider_error`).

| Status | Codes |
| --- | --- |
| 400 | `bad_request`, `invalid_call_id`, `invalid_cursor`, `invalid_export_format`, `invalid_host`, `invalid_json`, `invalid_path`, `invalid_query`, `invalid_run_id`, `invalid_session_id`, `invalid_workspace` |
| 401 | `unauthorized`, `invalid_token` |
| 403 | `host_not_allowed`, `origin_not_allowed` |
| 404 | `approval_not_found`, `route_not_found`, `run_not_found`, `session_not_found` |
| 405 | `method_not_allowed` |
| 409 | `approval_conflict`, `invalid_session_state`, `resync_required`, `run_cancelled`, `run_not_active`, `session_busy` |
| 413 | `payload_too_large` |
| 415 | `unsupported_media_type` |
| 422 | `invalid_message`, `invalid_prompt`, `invalid_request` |
| 426 | `websocket_upgrade_required` |
| 429 | `run_limit_exceeded`, `steering_queue_full` (both with `Retry-After`) |
| 500 | `internal_error` |
| 501 | `steering_unsupported` |
| 502 | `provider_error`, `run_failed` (only inside a Run's `error`) |
| 503 | `approval_gateway_unavailable`, `event_history_unavailable`, `run_controller_unavailable`, `server_shutting_down` |
| 504 | `request_timeout` |

## Runs

`POST .../runs` admits the run, waits only until the runtime has assigned its
id, and answers `202` with the `Run` resource and a `Location` header. A
session executes one run at a time (`409 session_busy`).

| `status` | Meaning |
| --- | --- |
| `running` | Executing in this process (`cancel_requested` tells you if it is winding down) |
| `completed` | Finished normally; see `reason`, `response`, `usage`, `steps` |
| `failed` | Provider, tool or internal failure; see `error` |
| `cancelled` | Ended by a cancel request, a shutdown or a timed-out admission |
| `interrupted` | Started according to the event log but never finished: its process stopped |

Reports for the most recent `max_retained_runs` runs are kept in memory;
older runs, and runs from earlier processes, are reconstructed from the
durable event log.

## Graceful shutdown

`ServerHandle::shutdown()` (or the future passed to `Server::serve`):

1. stops accepting connections and refuses new runs with `503`;
2. cancels active runs and waits up to `shutdown_grace` for each to persist
   its terminal event, which open streams still receive;
3. ends SSE streams and closes WebSockets (code 1001), then waits up to
   `shutdown_grace` again for remaining connections.

The returned `ShutdownReport` says how many runs were cancelled and whether
both waits completed in time.

## Integration seams

The runtime `Agent` does not yet expose approvals, live steering or session
deletion, so the server reaches them through three small traits. Each has an
in-memory default, replaceable via `Server::builder`:

| Trait | Default | Replace it to |
| --- | --- | --- |
| `ApprovalGateway` | `InMemoryApprovalGateway`: the runtime calls `request(session, call)` and awaits the receiver | persist approvals or bridge to the runtime's approval store |
| `RunController` | `InMemoryRunController`: a bounded per-run mailbox the runtime drains with `drain(run)` | inject guidance into the live agent loop |
| `SessionDeleter` | `StoreDeleter`: removes the session through `SessionStore::delete`, hiding it for the process lifetime only if the store cannot delete | archive, soft-delete, or audit deletions (`TombstoneDeleter` only hides) |

```rust,ignore
let server = Server::builder(agent)
    .config(config)
    .approval_gateway(my_gateway)
    .run_controller(my_controller)
    .session_deleter(my_deleter)
    .build()?;
```
