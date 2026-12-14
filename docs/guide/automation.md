# Automation: `harness run` in scripts and CI

`harness run` does one task and exits, which makes it the interface for scripts, CI jobs, and other programs. This page covers its three output modes, the report and event formats field by field, exit codes, and two worked integrations.

Every JSON sample here is real output from the binary, driven by the scripted provider. The examples assume the scratch setup from [getting started](getting-started.md#a-scratch-setup-for-the-examples).

## The essentials

```sh
harness run "summarise the readme"                 # the answer on stdout, activity on stderr
harness --json run "summarise the readme"          # one JSON report on stdout at the end
harness run "summarise the readme" --stream-json   # one JSON event per line as it happens
echo "summarise the readme" | harness run -        # the task from standard input
```

Four things to get right in an unattended job:

1. **Decide what the agent may do.** Nobody can answer an approval prompt, so anything that would ask is refused. Pass `--mode` and rules explicitly; see [permissions](permissions.md#when-nobody-can-answer).
2. **Check the exit status and `finish_reason`**, not just the output.
3. **Bound the work** with `--max-steps`.
4. **Use a fresh `--data-dir`** when the code is not yours (a pull request), so no stored trust or approval applies.

## Output modes

| Mode | Standard output | Standard error |
| --- | --- | --- |
| default | The model's text, as it streams. | The session line, tool activity, warnings, token counts. |
| `--json` | One pretty-printed JSON report, after the run ends. | Only errors and `WARN` log lines. |
| `--stream-json` | One compact JSON object per line: every event, then a final `result` line. | Only errors and `WARN` log lines. |

With `--json` or `--stream-json`:

- nothing can be approved, even if a terminal is attached;
- startup notes (ignored project settings, untrusted hooks, MCP servers needing trust) are **not** printed, so check your configuration interactively first;
- if the run fails before finishing, standard output has no report (`--json`) or no `result` line (`--stream-json`), and the reason is on standard error.

`--json` is a global flag and can go before or after `run`. `--stream-json` belongs to `run`. Giving both is an error: `--json and --stream-json cannot be used together` (exit status 1) when `--json` comes before `run`, and the option parser's `the argument '--stream-json' cannot be used with '--json'` (exit status 2) when both follow it.

## Prompts from standard input

`harness run -` reads the whole of standard input as the task. Use it for long or generated prompts; nothing needs shell quoting.

```sh
{
  echo "Explain what this diff changes, in three sentences."
  git diff HEAD~1
} | harness run - --mode plan
```

A prompt that is empty or only whitespace is an error: `error: the prompt is empty` (exit `1`).

Slash commands are not expanded by `run`; the text is sent as it is.

## The `--json` report

```sh
harness --json run "read it" --provider mock
```

```json
{
  "checkpoint_id": "9fbcce3e-6801-4e1d-a581-f2ab3bbec5f5",
  "finish_reason": "completed",
  "response": "It says hello.",
  "run_id": "9fbcce3e-6801-4e1d-a581-f2ab3bbec5f5",
  "session_id": "011012e7-33a9-4149-9233-ddfaf67ea2ae",
  "steps": 3,
  "usage": {
    "cache_read_tokens": 0,
    "cache_write_tokens": 0,
    "input_tokens": 42,
    "output_tokens": 5
  }
}
```

| Field | Type | Meaning |
| --- | --- | --- |
| `session_id` | string (UUID) | The session the run belongs to. Pass it to `--resume`, `show`, `export`, `verify`. |
| `run_id` | string (UUID) | This run. |
| `checkpoint_id` | string (UUID) or `null` | The checkpoint to give `harness rollback`. Equal to `run_id`. `null` with `--no-checkpoint`. |
| `finish_reason` | string | Why the run ended; see below. |
| `steps` | integer | Model turns taken. |
| `response` | string | The model's final text. Empty if the run ended without one (for example at a step limit, mid tool use). |
| `usage.input_tokens` | integer | Input tokens for the whole run, sub-agents and compaction included. |
| `usage.output_tokens` | integer | Output tokens, likewise. |
| `usage.cache_read_tokens` | integer | Input tokens served from the provider's prompt cache. |
| `usage.cache_write_tokens` | integer | Input tokens written to the cache. |

There is no cost field. The default text mode prints an estimated cost on standard error when the catalog has a price for the model.

### `finish_reason`

| Value | Meaning | Exit status |
| --- | --- | --- |
| `completed` | The model finished its reply. | `0` |
| `max_steps` | The run reached `--max-steps` (default 200). | `3` |
| `max_tokens` | The model's last reply was cut off by the output-token limit. | `3` |

A run that is cancelled, that fails on a provider or internal error, or that is stopped for repeating itself produces no report; see [exit status](#exit-status). In the event stream such runs end with `run_finished` carrying `cancelled`, `provider_error`, or `tool_error`.

**Repetition.** A run that issues the identical tool calls turn after turn is warned from the third repetition and stopped at the sixth:

```text
error: run stopped: the model repeated the same tool calls 6 times in a row
```

That exits `1`, with `"reason":"tool_error"` in the stream.

"Completed" means the model stopped, not that it succeeded. A run in which every edit was refused still completes. Judge success by the response, by the tool results in the event stream, or by checking the workspace yourself.

## The `--stream-json` stream

```sh
harness run "read it" --provider mock --stream-json
```

Each line is one event:

```json
{"id":"1a9003ab-1189-4d8f-be00-2fa54911b2e5","session_id":"011012e7-33a9-4149-9233-ddfaf67ea2ae","sequence":2,"timestamp":"2026-12-14T05:30:50.710302Z","run_id":"9fbcce3e-6801-4e1d-a581-f2ab3bbec5f5","kind":{"type":"run_started","data":{"model":"mock"}}}
```

| Field | Meaning |
| --- | --- |
| `id` | Unique id of the event. |
| `session_id` | The session. |
| `sequence` | Position in the session's event log. Consecutive within the stream. A new session's stream starts at `2`, because event `1` (`session_created`) is written before the run begins; a resumed session continues from where its log ended. |
| `timestamp` | UTC, RFC 3339. |
| `run_id` | The run. Absent on events that are not part of a run. |
| `kind.type` | The event type, below. |
| `kind.data` | The payload for that type. |

The last line is different: it is the same report as `--json`, on one line, with `"type": "result"` added at the top level and no `kind`:

```json
{"checkpoint_id":"9fbcce3e-6801-4e1d-a581-f2ab3bbec5f5","finish_reason":"completed","response":"It says hello.","run_id":"9fbcce3e-6801-4e1d-a581-f2ab3bbec5f5","session_id":"011012e7-33a9-4149-9233-ddfaf67ea2ae","steps":3,"type":"result","usage":{"cache_read_tokens":0,"cache_write_tokens":0,"input_tokens":42,"output_tokens":5}}
```

So a consumer can tell the two shapes apart with one test: a line with a top-level `type` of `result` is the report; any other line is an event whose type is at `kind.type`.

The order of a run that reads a file, has a write refused, and answers:

```text
run_started
message              (user: the prompt)
text_delta
message              (assistant, with tool_calls)
tool_call_started
tool_call_finished
message              (tool: the result)
message              (assistant, with tool_calls)
tool_call_started
tool_call_finished   (is_error: true — permission denied)
message              (tool)
text_delta
message              (assistant: the final text)
run_finished
{"type":"result", …}
```

### Event reference

The same event format is used by the stored log (`events.jsonl`), by `harness export --events`, and by the [server](server.md)'s streams. Each example below is a real line; long values are shortened with `…`.

#### `run_started`

A run began. `data.model` is the model id sent to the provider.

```json
{"id":"596d147b-…","session_id":"4c25110b-…","sequence":2,"timestamp":"2026-12-14T05:24:39.633826Z","run_id":"54dffad4-…","kind":{"type":"run_started","data":{"model":"test"}}}
```

#### `message`

A complete message was added to the conversation. `data.role` is `user`, `assistant`, or `tool`. This is the durable record; deltas only preview it.

A user message:

```json
{"id":"8f2ff568-…","session_id":"011012e7-…","sequence":3,"timestamp":"2026-12-14T05:30:50.718496Z","run_id":"9fbcce3e-…","kind":{"type":"message","data":{"id":"6a75aa45-86a9-4976-bdb3-74a782dfa4c3","role":"user","content":[{"type":"text","text":"read it"}],"created_at":"2026-12-14T05:30:50.718493Z"}}}
```

An assistant message that calls a tool carries `tool_calls`:

```json
{"…":"…","kind":{"type":"message","data":{"id":"61145ef9-…","role":"assistant","content":[{"type":"text","text":"Reading."}],"tool_calls":[{"id":"call_0787238fc03a4f13b4af3e524e2b272e","name":"read_file","arguments":{"path":"a.txt"}}],"created_at":"…"}}}
```

A tool message carries `tool_call_id`, `name`, and `metadata`:

```json
{"…":"…","kind":{"type":"message","data":{"id":"929471f1-…","role":"tool","content":[{"type":"text","text":"     1\thello"}],"tool_call_id":"call_0787238fc03a4f13b4af3e524e2b272e","name":"read_file","created_at":"…","metadata":{"duration_ms":0,"is_error":false,"structured":{…},"truncated":false}}}}
```

Hook-added context, a `Stop` hook's feedback, and compaction summaries also arrive as `user` messages.

#### `text_delta`

A piece of the assistant's text as it streams. Concatenate the `delta`s that share a `message_id` to show progress; the `message` event that follows has the full text. With a real provider there are many per reply.

```json
{"id":"93d1a731-…","session_id":"011012e7-…","sequence":4,"timestamp":"2026-12-14T05:30:50.728236Z","run_id":"9fbcce3e-…","kind":{"type":"text_delta","data":{"message_id":"61145ef9-3283-49d9-b69b-ae8e59f0cf75","delta":"Reading."}}}
```

#### `reasoning_delta`

A piece of the model's reasoning, from providers that stream it. Same shape as `text_delta`: `{"message_id": …, "delta": …}`. The scripted provider never produces reasoning, so no line could be captured for this page; the shape is from `crates/harness-core/src/event.rs`.

#### `tool_call_started`

A tool call is about to be checked and run. `data` is the call: `id`, `name`, `arguments`.

```json
{"id":"1a68b687-…","session_id":"011012e7-…","sequence":6,"timestamp":"2026-12-14T05:30:50.736764Z","run_id":"9fbcce3e-…","kind":{"type":"tool_call_started","data":{"id":"call_0787238fc03a4f13b4af3e524e2b272e","name":"read_file","arguments":{"path":"a.txt"}}}}
```

#### `tool_call_finished`

The call's outcome. `call_id` matches the `id` of the `tool_call_started`. `output` is the text the model receives. `is_error` is true for failures of any kind, including a refused permission. `duration` is in milliseconds. `structured`, when present, is the tool's machine-readable result.

```json
{"id":"9e142b0e-…","session_id":"011012e7-…","sequence":7,"timestamp":"2026-12-14T05:30:50.745708Z","run_id":"9fbcce3e-…","kind":{"type":"tool_call_finished","data":{"call_id":"call_0787238fc03a4f13b4af3e524e2b272e","output":"     1\thello","structured":{"next_offset":null,"offset":1,"path":"a.txt","returned_lines":1,"total_lines":1,"total_lines_exact":true,"truncated":false},"is_error":false,"duration":0,"truncated":false}}}
```

A refused call:

```json
{"…":"…","kind":{"type":"tool_call_finished","data":{"call_id":"call_22b4f77d6598431c8b6de5ae6f65f376","output":"Permission denied: edit tool requires approval, and this run is non-interactive so nobody can approve it. Continue without this tool or explain what is blocked.","is_error":true,"duration":0,"truncated":false}}}
```

#### `approval_requested` and `approval_resolved`

A call is waiting for a person, and then their answer. These appear only where someone can answer: an interactive terminal, the terminal UI, or the server. They never appear in a `--stream-json` run, where such calls are refused instead.

```json
{"id":"e9930ef3-…","session_id":"eed0eb5c-…","sequence":22,"timestamp":"2026-12-14T05:06:31.092583Z","run_id":"5266065a-…","kind":{"type":"approval_requested","data":{"call_id":"call_39a5c3d7a85f4159b4a028faafd18af3","reason":"edit tool requires approval"}}}
```

```json
{"id":"b9c36b07-…","session_id":"eed0eb5c-…","sequence":7,"timestamp":"2026-12-14T05:06:30.639614Z","run_id":"5266065a-…","kind":{"type":"approval_resolved","data":{"call_id":"call_67afbe57569944188665c4c8bd162a5a","approved":true}}}
```

#### `warning`

Something the user should know that did not stop the run: a context compaction, a recovered interruption, a run that is starting to repeat itself.

```json
{"id":"1d8df540-…","session_id":"cb12f80f-…","sequence":7,"timestamp":"2026-12-14T05:28:36.877895Z","kind":{"type":"warning","data":{"message":"the previous run was interrupted before it finished; recovered"}}}
```

#### `error`

A failure. `recoverable` is `false` for a provider failure. It is `true` for a run stopped for repeating itself, which also ends the run; the flag describes whether the session can simply be continued, not whether this run goes on.

```json
{"id":"09775545-…","session_id":"894d6889-…","sequence":7,"timestamp":"2026-12-14T05:20:34.923322Z","run_id":"b1380329-…","kind":{"type":"error","data":{"message":"Protocol: scripted provider has no response remaining","recoverable":false}}}
```

#### `run_finished`

The run's single terminal event. `reason` is one of `completed`, `max_steps`, `max_tokens`, `cancelled`, `provider_error`, `tool_error`. `usage` is the run's total.

```json
{"id":"2b4b28fd-…","session_id":"011012e7-…","sequence":15,"timestamp":"2026-12-14T05:30:50.808316Z","run_id":"9fbcce3e-…","kind":{"type":"run_finished","data":{"reason":"completed","usage":{"input_tokens":42,"output_tokens":5,"cache_read_tokens":0,"cache_write_tokens":0}}}}
```

After a provider failure the stream ends with an `error` event, then `run_finished` with `"reason":"provider_error"`, and **no** `result` line.

#### `session_created`

The first event of every session's log. It is in `events.jsonl` and exports, but not in a `--stream-json` stream, which begins with the run.

```json
{"id":"05f423ed-…","session_id":"b9b6c85a-…","sequence":1,"timestamp":"2026-12-14T05:15:03.638861Z","kind":{"type":"session_created","data":{"title":"New session","workspace":"/tmp/demo/ws","model":"mock"}}}
```

#### `checkpoint`

Follows `run_started` when the run records file changes for rollback (that is, unless `--no-checkpoint`). The label names the checkpoint id, which equals the run id:

```json
{"kind":{"type":"checkpoint","data":{"label":"rollback point 9fbcce3e-…: `harness rollback 9fbcce3e-…` undoes this run's file changes"}}}
```

Sub-agents record into their parent's checkpoint and do not emit their own.

#### `run_cancelled`

Reserved and never emitted: a cancelled run ends with `run_finished` and `"reason":"cancelled"`. Logs written by early versions may contain it, and `verify` accepts it as a run's terminal event.

### Reading the stream

Treat unknown event types and unknown fields as things to skip, not errors; the set will grow. A minimal consumer:

```sh
harness run "read it" --provider mock --stream-json | python3 -c '
import json, sys
for line in sys.stdin:
    event = json.loads(line)
    if event.get("type") == "result":
        print("finished:", event["finish_reason"], "-", event["response"])
    elif event["kind"]["type"] == "tool_call_started":
        print("tool:", event["kind"]["data"]["name"])
    elif event["kind"]["type"] == "tool_call_finished" and event["kind"]["data"]["is_error"]:
        print("  failed:", event["kind"]["data"]["output"][:60])
'
```

```text
tool: read_file
tool: write_file
  failed: Permission denied: edit tool requires approval, and this run
finished: completed - It says hello.
```

## Exit status

| Status | Meaning | Standard output with `--json` |
| --- | --- | --- |
| `0` | The run completed (`finish_reason` `completed`). | the report |
| `3` | The run stopped at a limit (`max_steps` or `max_tokens`). | the report |
| `2` | The command line was invalid (unknown flag, missing prompt, bad `--mode`). | empty |
| `130` | The run was cancelled with `Ctrl-C` / `SIGINT`. | empty |
| `1` | Anything else: no provider configured, an invalid settings file or rule, a blocked prompt, a provider or storage failure, a run stopped for repeating itself. | empty |

A run that stopped at a limit can be resumed:

```sh
report=$(harness --json run "$task" --mode accept-edits --max-steps 50)
case $? in
    0) echo "completed" ;;
    3) echo "stopped at a limit; resume with: harness run 'continue' --resume $(echo "$report" | python3 -c 'import json,sys; print(json.load(sys.stdin)["session_id"])')" ;;
    *) echo "failed; see the error above" >&2 ;;
esac
```

`SIGINT` once cancels gracefully: outstanding tool calls are given results, the terminal event is written, and the session stays valid and resumable. A second `SIGINT` exits immediately.

Other commands: `harness verify` exits `1` for an invalid session; everything else exits `0` on success and `1` on error.

## Recipes

**A read-only question.** Plan mode cannot change anything:

```sh
harness run "Which functions in src/ have no tests?" --mode plan > answer.txt
```

**Edit, with the test command pre-approved.**

```sh
harness --json run "Fix the failing test in src/parser.rs" \
  --mode accept-edits --allow 'bash(cargo test*)' --max-steps 60 > report.json
```

**Continue a run that hit its limit.**

```sh
harness --json run "continue" --resume "$SESSION_ID" --mode accept-edits
```

**Undo what a run did.**

```sh
harness rollback "$(python3 -c 'import json; print(json.load(open("report.json"))["checkpoint_id"])')"
```

Rollback covers the file tools, with [exceptions](sessions.md#what-a-checkpoint-covers); it does not undo what shell commands did.

**Keep a record.** Save the transcript and its hash as build artifacts:

```sh
harness export "$SESSION_ID" -o transcript.md
harness --json verify "$SESSION_ID" > verify.json
```

**Isolate state per job.**

```sh
export HARNESS_DATA_DIR="$(mktemp -d)"
```

## GitHub Actions

A workflow that reviews each pull request in plan mode, using the [`examples/strict-ci`](../../examples/strict-ci/README.md) scripts copied into the repository at `.ci/harness/`.

This file is documentation: it was **not** run on GitHub. The script it calls was run locally against every outcome (approve, request changes, no verdict, step limit, provider failure).

```yaml
name: harness-review

on:
  pull_request:

permissions:
  contents: read

jobs:
  review:
    # Pull requests from forks do not receive secrets, so the review cannot run for them.
    if: github.event.pull_request.head.repo.full_name == github.repository
    runs-on: ubuntu-latest
    timeout-minutes: 20
    steps:
      - uses: actions/checkout@v4
        with:
          fetch-depth: 0                       # the review diffs against the base branch

      - uses: dtolnay/rust-toolchain@stable    # Harness needs Rust 1.88 or newer

      - name: Install Harness
        run: cargo install --git https://github.com/samfiainc/Harness harness --locked

      - name: Review the change
        env:
          ANTHROPIC_API_KEY: ${{ secrets.ANTHROPIC_API_KEY }}
          HARNESS_MODEL: anthropic/claude-sonnet-5-5
          HARNESS_DATA_DIR: ${{ runner.temp }}/harness
          REVIEW_REPORT: ${{ runner.temp }}/harness-report.json
          REVIEW_MAX_STEPS: "40"
        run: .ci/harness/review.sh "origin/${{ github.base_ref }}"

      - name: Keep the report
        if: always()
        uses: actions/upload-artifact@v4
        with:
          name: harness-review
          path: ${{ runner.temp }}/harness-report.json
          if-no-files-found: ignore
```

Why it is written this way:

- **Plan mode on the command line.** `review.sh` passes `--mode plan`, which outranks the repository's own settings file, so the change under review cannot give the agent more room.
- **A state directory inside `runner.temp`.** Nothing carries over between jobs, and no project is trusted, so the repository's hooks and MCP servers do not run.
- **`contents: read`.** The job has no reason to write to the repository.
- **Exit status.** `review.sh` exits `1` for "request changes" and `3` when there is no usable review, so either fails the job. To make the verdict advisory, end the `run:` line with `|| [ $? -eq 1 ]`.
- **Building from source** takes several minutes. Cache `~/.cargo` and the build, or build once and store the binary, when that matters.
- **Linux.** The project has so far been developed and tested on macOS; expect to be an early user on `ubuntu-latest`. The `--sandbox` flag in particular has not been exercised on Linux.

## A pre-commit hook

A local hook that asks Harness to look over the staged diff. It was run against a scratch repository for all three outcomes: blocked, passed, and Harness unavailable.

Save as `.git/hooks/pre-commit` and make it executable:

```sh
#!/bin/sh
# .git/hooks/pre-commit: have Harness look over the staged changes.
# Blocks the commit only on an explicit "VERDICT: block". If Harness cannot
# run (no network, no key), the commit goes ahead: a local hook should not
# stop work because a service is down. Skip it once with `git commit --no-verify`.

staged=$(git diff --cached --name-only)
[ -n "$staged" ] || exit 0

report=$(mktemp)
trap 'rm -f "$report"' EXIT

{
    echo "Look over this staged diff before it is committed. You are in plan mode: read only."
    echo "Flag only things that should not be committed: leftover debugging code, secrets,"
    echo "merge-conflict markers, or an obvious bug. Be brief."
    echo "End with exactly one line: 'VERDICT: ok' or 'VERDICT: block'."
    echo
    git diff --cached
} | harness --json run - --mode plan --no-mcp --max-steps 10 > "$report" 2> /dev/null
status=$?

if [ "$status" -ne 0 ]; then
    echo "pre-commit: harness did not finish a review (status $status); committing anyway" >&2
    exit 0
fi

python3 - "$report" <<'PY'
import json, sys
report = json.load(open(sys.argv[1]))
response = report.get("response") or ""
print(response)
lines = [line.strip() for line in response.splitlines() if line.strip().startswith("VERDICT:")]
sys.exit(1 if lines and lines[-1] == "VERDICT: block" else 0)
PY
```

With a staged file containing `print("DEBUG")` and a scripted model that objects:

```text
$ git commit -m "add app"
app.py:1 still has a debugging print.

VERDICT: block
```

and the commit is not made. When Harness cannot run:

```text
pre-commit: harness did not finish a review (status 1); committing anyway
[main (root-commit) c8ca8ea] add app
```

Design notes:

- It **fails open**, unlike the CI job. Choose per context: a local convenience should not block work when a service is down; a merge gate should.
- It sends the staged diff to your model provider on every commit. Do not install it in a repository whose contents must not leave your machine.
- Each commit costs a model call and a few seconds. Keep `--max-steps` low.
- It sets no model, so it uses your settings or environment.
