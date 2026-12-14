# The HTTP API: `harness serve`

`harness serve` puts the same agent behind an HTTP API, for editor extensions, web interfaces, and scripts that want more control than `harness run` gives: start a run and watch it live, answer approval requests, send guidance mid-run, cancel.

This page is a guide to using it. The complete route list, error codes, and WebSocket protocol are in [`crates/harness-server`](../../crates/harness-server/README.md), and the running server describes itself at `/v1/openapi.json`.

Everything shown as output below was captured from a real local server driven with `curl` and the scripted provider. The WebSocket interface was not exercised for this page.

## Starting it

```sh
harness serve
```

```text
harness listening on http://127.0.0.1:4096
mock/mock · mode ask · workspace /tmp/demo/ws
no token set: only this machine can connect (set HARNESS_SERVER_TOKEN to require one)
API description: http://127.0.0.1:4096/v1/openapi.json
```

`serve` takes the same agent options as `run` and `chat`: `--model`, `--mode`, `--allow` / `--ask` / `--deny`, `--sandbox`, and so on. They are fixed for the life of the server and apply to every session it runs. `--resume` and `--continue` are accepted and ignored; clients name the session in each request.

| Setting | Flag | Environment variable | Default |
| --- | --- | --- | --- |
| Listen address | `--bind ADDR` | `HARNESS_SERVER_BIND` | `127.0.0.1:4096` |
| Bearer token | | `HARNESS_SERVER_TOKEN` | none |
| Extra accepted `Host` names | | `HARNESS_SERVER_ALLOWED_HOSTS` (comma-separated) | none |
| Accepted browser origins | | `HARNESS_SERVER_ALLOWED_ORIGINS` (comma-separated) | none |

`Ctrl-C` stops it: new runs are refused, active runs are cancelled and given up to ten seconds to record their end, streams are closed, and it prints `stopped (N run(s) cancelled)`.

## Authentication and exposure

An agent server can read and change files and run commands as you. Treat access to it as access to your account.

**By default only this machine can connect.** It binds `127.0.0.1`, and it refuses to start on any other address without a token:

```sh
harness serve --bind 0.0.0.0:4097
```

```text
error: refusing to serve on non-loopback address 0.0.0.0:4097 without an auth token; set ServerConfig::auth_token (or HARNESS_SERVER_TOKEN) or bind a loopback address
```

**With `HARNESS_SERVER_TOKEN` set, every request must carry it**, except `GET /v1/health`:

```sh
export HARNESS_SERVER_TOKEN="$(openssl rand -hex 32)"
harness serve --bind 127.0.0.1:4098
```

```text
requests must carry the bearer token from HARNESS_SERVER_TOKEN
```

```sh
curl -s http://127.0.0.1:4098/v1/health
curl -s -i http://127.0.0.1:4098/v1/sessions
curl -s -H "Authorization: Bearer wrong" http://127.0.0.1:4098/v1/sessions
curl -s -H "Authorization: Bearer $HARNESS_SERVER_TOKEN" http://127.0.0.1:4098/v1/sessions
```

```text
{"status":"ok","version":"0.1.0"}

HTTP/1.1 401 Unauthorized
www-authenticate: Bearer realm="harness"
{"type":"urn:harness:problem:unauthorized","title":"Unauthorized","status":401,"code":"unauthorized","detail":"this server requires an Authorization: Bearer token"}

{"type":"urn:harness:problem:invalid_token","title":"Unauthorized","status":401,"code":"invalid_token","detail":"the bearer token was not accepted"}

{"sessions":[…],"next_cursor":null}
```

**Requests from web pages are refused** unless you opt in. This is what stops a page open in your browser from driving a server on `localhost`:

```sh
curl -s -H 'Host: evil.example' http://127.0.0.1:4096/v1/health
curl -s -H 'Origin: https://evil.example' http://127.0.0.1:4096/v1/version
```

```text
{"type":"urn:harness:problem:host_not_allowed","title":"Forbidden","status":403,"code":"host_not_allowed","detail":"the Host header does not name this server; add the name to allowed_hosts if it should"}
{"type":"urn:harness:problem:origin_not_allowed","title":"Forbidden","status":403,"code":"origin_not_allowed","detail":"cross-origin browser requests are only accepted from origins in allowed_origins"}
```

Only `localhost`, `127.0.0.1`, and `[::1]` are accepted as `Host` unless you add names with `HARNESS_SERVER_ALLOWED_HOSTS`. A request with an `Origin` header is accepted only if the origin is in `HARNESS_SERVER_ALLOWED_ORIGINS`. Command-line and editor clients send no `Origin` and are unaffected.

What to keep in mind when exposing it:

- **The token is the whole access control.** There are no users or per-session permissions. Anyone with the token can use every session.
- **A client chooses the directory.** `POST /v1/sessions` takes a `workspace` path, and the agent then works there. It need not be the directory `serve` was started in. Whoever can call the API can point the agent at any directory your account can read.
- **Permissions come from the server's start-up options**, not from the client. A server started with `--mode auto` runs commands for any caller without asking. Start it in the default `ask` mode and let clients approve, or add `--sandbox`.
- **There is no TLS.** The server speaks plain HTTP. For anything beyond loopback, put it behind a reverse proxy or an SSH tunnel that provides encryption, and add the public name to `HARNESS_SERVER_ALLOWED_HOSTS`.
- **Limits**: request bodies up to 64 KiB, four runs at once across all sessions (`429` with `Retry-After` beyond that), one run at a time per session.

## A complete session with curl

The server below was started in the default mode with one extra rule, so that the `sleep` commands in the scripted run need no approval:

```sh
harness serve --allow 'bash(sleep *)'
```

```sh
BASE=http://127.0.0.1:4096
# With a token, add  -H "Authorization: Bearer $HARNESS_SERVER_TOKEN"  to every call below.
```

### 1. Check it is up

```sh
curl -s $BASE/v1/health
curl -s $BASE/v1/version
```

```json
{"status":"ok","version":"0.1.0"}
{"name":"harness-server","version":"0.1.0","api_version":"v1","json_rpc":"2.0"}
```

### 2. Create a session

```sh
curl -s -H 'content-type: application/json' \
  -d "{\"workspace\": \"$PWD\"}" $BASE/v1/sessions
```

```json
{"id":"e5e5385f-4a1c-4341-8309-f07007e853d8","title":"New session","workspace":"/tmp/demo/ws","model":"mock","status":"idle","created_at":"2026-12-14T05:35:27.808528Z","updated_at":"2026-12-14T05:35:27.827353Z","messages":[],"usage":{"input_tokens":0,"output_tokens":0,"cache_read_tokens":0,"cache_write_tokens":0},"next_sequence":2}
```

```sh
SESSION=e5e5385f-4a1c-4341-8309-f07007e853d8
```

The workspace must be an existing directory; otherwise `400 invalid_workspace`.

### 3. Open the event stream

In another terminal, follow the session with server-sent events. `-N` stops `curl` from buffering.

```sh
curl -s -N $BASE/v1/sessions/$SESSION/stream
```

Each event is one frame: its type, the event as JSON, and its sequence number as the SSE `id`. The stream first replays what has already happened, then stays open for what happens next.

```text
event: session_created
data: {"id":"7c23f406-…","session_id":"e5e5385f-…","sequence":1,"timestamp":"2026-12-14T05:35:27.821274Z","kind":{"type":"session_created","data":{"title":"New session","workspace":"/tmp/demo/ws","model":"mock"}}}
id: 1

event: run_started
data: {"id":"af8782f9-…","session_id":"e5e5385f-…","sequence":2,"timestamp":"2026-12-14T05:35:27.920746Z","run_id":"77fa1f1e-…","kind":{"type":"run_started","data":{"model":"mock"}}}
id: 2

event: message
data: {"id":"c6de25ae-…","session_id":"e5e5385f-…","sequence":3,"timestamp":"2026-12-14T05:35:27.931692Z","run_id":"77fa1f1e-…","kind":{"type":"message","data":{"id":"2b0f8f9f-…","role":"user","content":[{"type":"text","text":"write hello.txt"}],"created_at":"2026-12-14T05:35:27.931688Z"}}}
id: 3

event: text_delta
data: {"id":"bf75d249-…","session_id":"e5e5385f-…","sequence":4,"timestamp":"2026-12-14T05:35:27.942127Z","run_id":"77fa1f1e-…","kind":{"type":"text_delta","data":{"message_id":"73702fb3-…","delta":"Writing the file."}}}
id: 4
```

The `data` payload is the event format documented in the [automation guide](automation.md#event-reference). Over the three runs of this walkthrough the stream carried 32 events: `session_created`, `run_started`, `message`, `text_delta`, `tool_call_started`, `approval_requested`, `approval_resolved`, `tool_call_finished`, and `run_finished`.

**Reconnecting.** If the connection drops, reconnect with the last `id` you saw, and the stream resumes after it, with nothing missed and nothing repeated:

```sh
curl -s -N -H 'Last-Event-ID: 30' $BASE/v1/sessions/$SESSION/stream
```

```text
event: message
id: 31
event: run_finished
id: 32
```

(Only the `event` and `id` lines are shown.) `?after=30` does the same and takes precedence over the header. An idle stream sends a comment line (`: keepalive`) every fifteen seconds. A cursor beyond the end of the log is `409 resync_required`, whose `details.latest_sequence` tells you where the log ends.

If you would rather poll than stream, `GET /v1/sessions/$SESSION/events?after=N&limit=M` returns the same events as a JSON page. Pass the response's `next_after` back as `after` while `has_more` is true.

### 4. Start a run

```sh
curl -s -i -H 'content-type: application/json' \
  -d '{"prompt": "write hello.txt"}' $BASE/v1/sessions/$SESSION/runs
```

```text
HTTP/1.1 202 Accepted
content-type: application/json
location: /v1/sessions/e5e5385f-4a1c-4341-8309-f07007e853d8/runs/77fa1f1e-a5b3-4b66-9aee-b4ff55a73384
x-content-type-options: nosniff
cache-control: no-store

{"run_id":"77fa1f1e-a5b3-4b66-9aee-b4ff55a73384","session_id":"e5e5385f-4a1c-4341-8309-f07007e853d8","status":"running","cancel_requested":false,"started_at":"2026-12-14T05:35:27.920746Z"}
```

```sh
RUN=77fa1f1e-a5b3-4b66-9aee-b4ff55a73384
```

The answer comes back as soon as the run has an id; the work continues in the background. A session runs one thing at a time, so a second `POST …/runs` while this one is active gets:

```json
{"type":"urn:harness:problem:session_busy","title":"Conflict","status":409,"code":"session_busy","detail":"another run is already active for this session"}
```

### 5. Answer an approval

The scripted model asked to write a file, which needs approval in the default mode. The stream shows an `approval_requested` event; the pending calls can also be listed:

```sh
curl -s $BASE/v1/sessions/$SESSION/approvals
```

```json
{"pending":["call_b923246a9dd046beb242851fe2263c01"]}
```

While it waits, the run's status is still `running`. Approve the call:

```sh
curl -s -H 'content-type: application/json' -d '{"decision": "approve"}' \
  $BASE/v1/sessions/$SESSION/approvals/call_b923246a9dd046beb242851fe2263c01
```

```json
{"session_id":"e5e5385f-4a1c-4341-8309-f07007e853d8","call_id":"call_b923246a9dd046beb242851fe2263c01","decision":"approve"}
```

The run carries on and finishes:

```sh
curl -s $BASE/v1/sessions/$SESSION/runs/$RUN
```

```json
{"run_id":"77fa1f1e-a5b3-4b66-9aee-b4ff55a73384","session_id":"e5e5385f-4a1c-4341-8309-f07007e853d8","status":"completed","cancel_requested":false,"started_at":"2026-12-14T05:35:27.920746Z","finished_at":"2026-12-14T05:35:42.956872Z","reason":"completed","usage":{"input_tokens":0,"output_tokens":0,"cache_read_tokens":0,"cache_write_tokens":0},"steps":2,"response":"Wrote hello.txt."}
```

See [Approvals](#approvals) for denying and for the limits.

### 6. Steer a run in progress

Start a second run. The scripted model runs a three-second command first:

```sh
curl -s -H 'content-type: application/json' -d '{"prompt": "run the checks"}' \
  $BASE/v1/sessions/$SESSION/runs
RUN2=0f7c1fc4-1282-4f55-98ef-5cba5e6fd010

curl -s -o /dev/null -w '%{http_code}\n' -H 'content-type: application/json' \
  -d '{"message": "After the check, start the long job."}' \
  $BASE/v1/sessions/$SESSION/runs/$RUN2/steer
```

```text
202
```

Steering is queued and delivered at the next step boundary: after the tool calls in flight have finished and before the model's next turn. It arrives as a user message. The transcript afterwards (`GET /v1/sessions/$SESSION/messages`) shows it in place:

```text
user      | run the checks
assistant | Running the slow check.            [bash]
tool      | (no output)
user      | After the check, start the long job.
assistant | The check finished.
```

A run does not end while steering is queued. Steering a run that has already ended is refused:

```json
{"type":"urn:harness:problem:run_not_active","title":"Conflict","status":409,"code":"run_not_active","detail":"run run_0f7c1fc412824f5598ef5cba5e6fd010 is not active","details":{"status":"completed"}}
```

### 7. Cancel a run

A third run starts a thirty-second command. Cancel it:

```sh
curl -s -H 'content-type: application/json' -d '{"prompt": "now the long job"}' \
  $BASE/v1/sessions/$SESSION/runs
RUN3=900ecd28-5b97-4287-841b-578ce110feaa

curl -s -X POST $BASE/v1/sessions/$SESSION/runs/$RUN3/cancel
```

```json
{"run_id":"900ecd28-5b97-4287-841b-578ce110feaa","session_id":"e5e5385f-4a1c-4341-8309-f07007e853d8","status":"running","cancel_requested":true,"started_at":"2026-12-14T05:36:04.876076Z"}
```

Cancellation is a request: `cancel_requested` turns true at once, and the run winds down, killing the command and recording a result for it. A moment later:

```sh
curl -s $BASE/v1/sessions/$SESSION/runs/$RUN3
```

```json
{"run_id":"900ecd28-5b97-4287-841b-578ce110feaa","session_id":"e5e5385f-4a1c-4341-8309-f07007e853d8","status":"cancelled","cancel_requested":false,"started_at":"2026-12-14T05:36:04.876076Z","finished_at":"2026-12-14T05:36:05.987171Z","reason":"cancelled","error":{"code":"run_cancelled","detail":"the run was cancelled before it completed","status":409,"title":"Conflict","type":"urn:harness:problem:run_cancelled"}}
```

The session is `idle` again and can take another run. Cancelling a run that has already ended is `409 run_not_active`.

### 8. Afterwards

```sh
curl -s "$BASE/v1/sessions?limit=5"
curl -s "$BASE/v1/sessions/$SESSION/messages?limit=50"
curl -s "$BASE/v1/sessions/$SESSION/export?format=markdown"
curl -s -X POST $BASE/v1/sessions/$SESSION/fork
curl -s -X DELETE $BASE/v1/sessions/$SESSION        # 204
```

```json
{"sessions":[{"id":"e5e5385f-4a1c-4341-8309-f07007e853d8","title":"write hello.txt","status":"idle","updated_at":"2026-12-14T05:36:05.982829Z","message_count":12}],"next_cursor":null}
```

List responses carry `next_cursor`; pass it back as `cursor` until it is `null`.

`DELETE` removes the session from the data directory, as [`harness delete SESSION`](sessions.md#delete) does: its event log and snapshot are gone, `harness sessions` no longer lists it, and a restarted server does not serve it. Sessions it spawned as sub-agents are kept. A session with a run in progress answers `409 session_busy`; one in use by another process, `409 session_locked`.

Sessions created through the API are ordinary sessions. `harness show`, `export`, `verify`, and `--resume` work on them, and the server can run sessions that were started from the command line.

## Runs

| `status` | Meaning |
| --- | --- |
| `running` | In progress, including while it waits for an approval. `cancel_requested` says whether it is winding down. |
| `completed` | Finished. See `reason` (`completed`, `max_steps`, `max_tokens`), `response`, `usage`, `steps`. |
| `failed` | A provider, tool, or internal failure. See `error`. |
| `cancelled` | Ended by a cancel request or a server shutdown. |
| `interrupted` | The event log shows it started, but the process that ran it is gone. |

Poll `GET …/runs/{run_id}` or watch the stream for `run_finished`; both are reliable. `completed` with reason `max_steps` is the API's equivalent of `harness run` exiting `2`.

## Approvals

When a call needs approval, the run waits and the session's stream carries `approval_requested` with the `call_id` and the reason. The tool's name and arguments are in the `tool_call_started` event just before it, and in the assistant `message` that declared the call.

`POST /v1/sessions/{session_id}/approvals/{call_id}` takes:

```json
{"decision": "approve"}
{"decision": "deny", "reason": "write it under docs/ instead"}
```

`reason` is optional. On a denial it is passed to the model, exactly as typed text is at the terminal prompt:

```text
tool | The user denied this tool call and said: write it under docs/ instead
```

Things that differ from the terminal:

- **There is no "always allow".** The decision is `approve` or `deny`; anything else is `422 invalid_request`. To avoid repeated prompts, start the server with allow rules.
- **A run waits for as long as it takes.** There is no approval timeout. Cancel the run if nobody is going to answer.
- **Sub-agents cannot ask.** A sub-agent's request would appear on its own session's stream, where a client following the parent would never see it. So a sub-agent's call that needs approval is refused at once, and the sub-agent reports that back. Allow rules and the mode apply to sub-agents as usual.
- Answering twice, or answering a call that is not waiting, is `404 approval_not_found`.

## Errors

Every error, on every route, is an `application/problem+json` document with a stable `code`:

```json
{"type":"urn:harness:problem:invalid_prompt","title":"Unprocessable Entity","status":422,"code":"invalid_prompt","detail":"prompt must contain non-whitespace characters"}
```

Branch on `code`; `detail` is for people and may change. Seen in this walkthrough:

| Status | `code` | When |
| --- | --- | --- |
| 400 | `invalid_session_id` | The id in the path is not a UUID. |
| 400 | `invalid_workspace` | The workspace is not an existing directory. |
| 401 | `unauthorized`, `invalid_token` | Missing or wrong bearer token. |
| 403 | `host_not_allowed`, `origin_not_allowed` | A `Host` or `Origin` the server does not accept. |
| 404 | `route_not_found`, `session_not_found`, `approval_not_found` | |
| 409 | `session_busy` | The session already has an active run. |
| 409 | `session_locked` | Another process (a `harness run`, the terminal UI) is using the session. |
| 409 | `run_not_active` | Steering or cancelling a run that has ended. |
| 409 | `resync_required` | A stream or replay cursor outside the log. |
| 422 | `invalid_prompt`, `invalid_request` | An empty prompt; a body that does not match. |

The full table is in the [crate documentation](../../crates/harness-server/README.md#errors).

## Other interfaces

- `GET /v1/events` is one SSE stream of live events from **all** sessions, for discovering activity. It has no ids and cannot be resumed; follow an individual session's stream for exactness.
- `GET /v1/ws` is a JSON-RPC 2.0 WebSocket with the methods `session.create`, `run.start`, `run.cancel`, `run.steer`, and `approval.respond`, and every event pushed as a notification. Browsers, which cannot set headers on a WebSocket, may pass the token as the subprotocol `harness.bearer.<token>`.
- `POST /v1/sessions/{id}/admissions` runs and waits for the result in one request. It is deprecated in favour of `…/runs`.

These are described in the crate documentation and were not exercised here.
