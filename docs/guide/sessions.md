# Sessions

A session is one conversation: your prompts, the model's replies, every tool call and its result. Harness stores each session on disk as it happens, so you can resume it, branch it, export it, check it, delete it, and undo what a run did to your files.

The examples use the scratch setup and scripted provider from [getting started](getting-started.md#a-scratch-setup-for-the-examples). Paths are shortened to `/tmp/demo`.

## What is stored

```text
<data dir>/sessions/<32 hex digits>/session.json    the current state: messages, usage, status
<data dir>/sessions/<32 hex digits>/events.jsonl    every event, appended in order
<data dir>/sessions/<32 hex digits>/summary.json    what `harness sessions` shows; rebuilt if missing
<data dir>/sessions/<32 hex digits>/session.lock    present while a process is using the session
<data dir>/checkpoints/<run id>/                    files as they were before a run changed them
```

`session.json` is rewritten atomically after each change; `events.jsonl` only grows. Both are plain JSON and are **not** redacted: if the agent read a secret, it is in these files. Only [`export`](#export) redacts.

## Session ids

A session id is a UUID. Every command that takes a session (`show`, `export`, `fork`, `verify`, `delete`, and `--resume`) accepts any of these:

```text
8cf0cf9d                                    the short id printed by `harness sessions` and by every run
8cf0                                        any prefix that only one session has
ses_8cf0cf9d61a84fc6bb9a7d13cb9372e6        as printed by `chat`, `fork`, and `verify`
8cf0cf9d61a84fc6bb9a7d13cb9372e6            the bare hex digits
8cf0cf9d-61a8-4fc6-bb9a-7d13cb9372e6        as printed in JSON output
```

A prefix is looked up among the stored sessions, sub-agent sessions included:

| You pass | Result |
| --- | --- |
| a prefix one session has | that session |
| a prefix several sessions share | ``error: `1` matches 2 sessions; use more characters of the id`` (exit status 1) |
| hex digits no session starts with | ``error: no session matches `00000000` `` (exit status 1) |
| something that is not hex digits | ``error: invalid value 'zzzz' for '<SESSION>': `zzzz` is not a session id; use an id or id prefix from `harness sessions` `` (exit status 2) |

Scripts should keep using full ids, which `harness --json sessions` and the JSON report of a run print: a prefix that is unique today may not be tomorrow.

```sh
harness --json sessions
```

```json
[
  {
    "id": "8cf0cf9d-61a8-4fc6-bb9a-7d13cb9372e6",
    "message_count": 6,
    "parent_id": null,
    "status": "idle",
    "title": "what is in notes.txt?",
    "updated_at": "2026-12-14T05:27:54.212799Z"
  }
]
```

## Listing and reading

`harness sessions` lists sessions from every workspace, most recently updated first:

```text
ID         STATUS    MSGS  UPDATED   TITLE
8cf0cf9d   idle         6  just now  what is in notes.txt?
```

The columns are the short id, the status, the message count, how long ago the session last changed, and the title, which is the first prompt. With no sessions it prints ``No sessions yet. Start one with `harness` or `harness run "your task"`.`` Sessions that belong to sub-agents are hidden; `harness sessions --all` includes them, and in JSON their `parent_id` names the session that delegated.

`harness show SESSION` prints the conversation:

```text
ses_8cf0cf9d61a84fc6bb9a7d13cb9372e6	what is in notes.txt?	/tmp/demo/ws

[User] what is in notes.txt?

[Assistant] Reading the notes.
  tool read_file {"path":"notes.txt"}

[Tool]      1	the launch code is 0000

[Assistant] The notes hold a launch code.

[User] how long is the code?

[Assistant] It is four digits long.
```

`harness --json show SESSION` prints the whole stored snapshot.

## Resume and continue

| Flag | Opens |
| --- | --- |
| `-c`, `--continue` | The most recently updated session **for this workspace**. |
| `-r`, `--resume SESSION` | That session, whichever workspace it belongs to. |

Both work with `run`, `chat`, and `tui`. They cannot be combined. `harness serve` accepts the flags but ignores them: API clients name the session in each request.

```sh
harness run "what is in notes.txt?" --provider mock
harness run "how long is the code?" --provider mock -c
```

```text
session 8cf0cf9d · mock/mock · mode ask
It is four digits long.
  150 in · 7 out
```

The second run has the same session id as the first and sees the whole earlier conversation.

Details:

- `--continue` matches the workspace exactly, looks through the 200 most recently updated sessions, and skips sub-agent sessions. If nothing matches: `error: no earlier session for /tmp/demo/ws to continue`.
- A session that does not exist: ``error: no session matches `0000…` ``.
- A session another process is using right now: `error: session ses_… is in use by process 67241 on <host> since 2026-12-14T06:08:36Z`. One process at a time holds a session, for the whole of a run. Wait for it, or [fork](#fork) the session.
- A resumed session keeps its history but not its process state. [Session approvals](permissions.md#session-approvals) are gone, the permission mode is whatever this invocation sets, and the model is whatever this invocation selects. Nothing stops you from continuing a conversation with a different model.
- `harness chat` prints `resume with: harness chat --resume ses_…` when you leave.

### After a crash

If Harness was killed in the middle of a run (the machine lost power, the process got `SIGKILL`), the session is left with status `Running` and a tool call that has no result. Resuming repairs it:

```sh
harness sessions
harness run "continue" --provider mock -c
```

```text
ID         STATUS    MSGS  UPDATED   TITLE
cb12f80f   running      2  just now  long task
note: the previous run of this session was interrupted; continuing from its last saved state
session cb12f80f · mock/mock · mode ask
Picking up where I left off.
```

The interrupted call is given a result that tells the model the truth:

```text
[Tool] This tool call was interrupted before it produced a result (the previous run ended unexpectedly). Its effects are unknown: verify the current state before relying on it or repeating it.
```

With `-v`, or `RUST_LOG` set, a `WARN taking over a session lock whose holder is gone` line is logged as well: the dead process left its `session.lock` behind, and the new one checked that its holder no longer exists before replacing it.

An ordinary `Ctrl-C` is different: the run is cancelled cleanly, every outstanding tool call gets a result, and the process exits with status `130`. Nothing needs repairing afterwards.

## Fork

`harness fork SESSION` copies a session under a new id. The copy and the original then continue separately, which lets you try a different direction without losing the first.

```sh
harness fork 8cf0cf9d
```

```text
forked 8cf0cf9d into ses_64318345f73549279255286c56ae111f
continue it with: harness chat --resume ses_64318345f73549279255286c56ae111f
```

With `--json`:

```json
{
  "session_id": "6548c072-1c24-4b03-a379-7d9168df7990",
  "source_session_id": "8cf0cf9d-61a8-4fc6-bb9a-7d13cb9372e6"
}
```

A fork copies the conversation, not the files. Both sessions work in the same workspace, and the fork has no checkpoints of its own until it runs. A fork [verifies](#verify) as valid on its own. It keeps the original's title; a fork made with `/fork` in the terminal UI gets ` (fork)` appended.

## Delete

`harness delete SESSION` removes a session's directory from disk. There is no confirmation and no undo, and a unique prefix is enough to name the victim, so type the id carefully.

```sh
harness delete 8cf0cf9d
```

```text
deleted 8cf0cf9d (what is in notes.txt?)
```

- A session that is in use is not deleted: `error: session ses_… is in use by process …`.
- Checkpoints of the session's runs are kept under `<data dir>/checkpoints/`; `harness rollback` still works for them.
- The message is plain text even with `--json`.

## Export

`harness export SESSION` writes a transcript to standard output, or to a file with `-o`.

| Flag | Meaning |
| --- | --- |
| `--format markdown` (default) | A readable document: a header, then each message with its tool calls, results, and metadata. |
| `--format json` | `{"schema_version": 1, "session": {…}, "artifacts": […]}`. |
| `--events` | Also include the full event log (an `## Events` section, or an `events` array). |
| `-o FILE` | Write to `FILE` and print `wrote FILE (N bytes)` on standard error. |

The start of a Markdown export:

```markdown
# Session transcript

- **Title:** what is in notes.txt?
- **Session ID:** `ses_8cf0cf9d61a84fc6bb9a7d13cb9372e6`
- **Status:** Idle
- **Model:** mock
- **Workspace:** /tmp/demo/ws
- **Created:** 2026-12-14T05:27:54.055495+00:00
- **Updated:** 2026-12-14T05:27:54.413780+00:00
- **Usage:** 420 input tokens, 23 output tokens

## Messages

### 1. User

`msg_50ce6538072b4dbdad2af7f765194038` · 2026-12-14T05:27:54.082971+00:00
```

### Redaction

Exports are passed through a redactor that replaces secrets with `[REDACTED]`. It removes two kinds of thing:

- **Values of your own secret-looking environment variables.** Any variable whose name contains `KEY`, `TOKEN`, `SECRET`, `PASSWORD`, or `CREDENTIAL`, and whose value is at least eight characters, has that value removed wherever it appears.
- **Text that looks like a credential**: well-known key prefixes (`sk-…`, `ghp_…`, `github_pat_…`, `xoxb-…`, `AKIA…`, `AIza…`, `npm_…`, `hf_…`, and JSON Web Tokens), `Bearer <token>`, assignments such as `api_key=…` or `client_secret: …`, and `Cookie:` header lines.

A session in which the agent read a file containing a token. Exported without the variable in the environment, and then with it:

```text
     1	service token: demo-abc123456789
```

```text
     1	service token: [REDACTED]
```

What this means in practice:

- The first kind only works when the variables are set **in the shell where you run `export`**. Export from the same environment the agent ran in.
- Redaction is pattern matching. A secret with no recognisable shape and no matching variable is not removed. Read an export before you share it.
- `harness show`, `harness --json show`, and the files on disk are never redacted.

## Verify

`harness verify SESSION` re-reads a session's event log and checks that it hangs together.

```sh
harness verify 8cf0cf9d
```

```text
session   ses_8cf0cf9d61a84fc6bb9a7d13cb9372e6
events    24
hash      3e2ae378a8b5d376b25efe9baec3ecc4303bae6836a5d38ad69f965e85d4bb89
result    valid
```

It exits `0` when the session is valid and `1` when it is not. It checks that:

- event sequence numbers run from 1 with no gaps and no reordering;
- every run has exactly one terminal event, and nothing follows it within the run;
- every tool call was declared by an assistant message and has exactly one result;
- replaying the log produces the same messages, usage, and counters as `session.json`.

`hash` is a SHA-256 over the whole log, chained event by event. It is computed when you run `verify`; it is not stored anywhere.

`--json` gives the same result as data:

```json
{
  "events": 21,
  "issues": [],
  "session_id": "8cf0cf9d-61a8-4fc6-bb9a-7d13cb9372e6",
  "snapshot_divergences": [],
  "transcript_hash": "3e2ae378a8b5d376b25efe9baec3ecc4303bae6836a5d38ad69f965e85d4bb89",
  "valid": true
}
```

### Tamper detection, demonstrated

Each of these edits was made by hand to a copy of the session above, then `verify` was run.

**Deleting one line of `events.jsonl`** (event 5, the assistant message that declared the tool call):

```text
hash      d53db593618827cb15fcf367fd12f11abac2e379d9245c9b4a16f026b9686149
issue     #6 SequenceMismatch: expected sequence 5, got 6
issue     #7 SequenceMismatch: expected sequence 6, got 7
…
issue     #6 UndeclaredToolCall: tool call call_10d73ff84589438996ff20d3f3692375 was not declared by an assistant message
snapshot  Messages: log says […], snapshot says […]
snapshot  NextSequence: log says 21, snapshot says 22
result    INVALID
```

**Changing a tool result in the log** (`0000` to `1111`), leaving the snapshot alone:

```text
hash      c8621517744b0ba767ed9a55c13855c700b7bb726b3b7b6f2b1f33d7412c39ed
snapshot  Messages: log says […], snapshot says […]
result    INVALID
```

**Swapping two lines**:

```text
issue     #8 SequenceMismatch: expected sequence 7, got 8
issue     #7 SequenceMismatch: expected sequence 8, got 7
issue     #8 ToolMessageWithoutResult: tool message call_10d73ff84589438996ff20d3f3692375 has no preceding result
result    INVALID
```

**Appending a copy of the last event** with the next sequence number:

```text
issue     #22 EventAfterTerminal: event follows terminal event at sequence 21
issue     MultipleTerminals: run has 2 terminal events; expected exactly one
snapshot  Usage: log says {…"input_tokens":570,"output_tokens":30}, snapshot says {…"input_tokens":420,"output_tokens":23}
snapshot  NextSequence: log says 23, snapshot says 22
result    INVALID
```

**Cutting the file off mid-line**, as a full disk might:

```text
error: storage serialization failed: EOF while parsing a string at line 1 column 315: …
```

**Making the same change in both `events.jsonl` and `session.json`**:

```text
hash      c8621517744b0ba767ed9a55c13855c700b7bb726b3b7b6f2b1f33d7412c39ed
result    valid
```

That last case is the limit of what `verify` can tell you on its own. It proves a session is internally consistent. It cannot prove the session is the one that was originally recorded, because nothing outside the session holds the original hash: someone who rewrites both files consistently produces a valid session with a different `hash`.

If you need evidence that a transcript has not changed, record the hash when the work is done, somewhere the session's editor cannot reach (a CI log, a signed commit, a ticket), and compare later:

```sh
harness --json verify "$SESSION" | python3 -c 'import json,sys; print(json.load(sys.stdin)["transcript_hash"])'
```

One more case to know: a session whose process was killed mid-run reports `MissingTerminal` and `MissingToolResult` for that run. After it has been resumed and repaired it is still `INVALID`, now with `MissingToolResult` and `ToolResultWithoutCall`: the repair gives the interrupted call a result in the snapshot, and the log honestly records that the call itself never finished. The session is usable.

## Checkpoints and rollback

Before a run changes a file for the first time, Harness saves the file's original contents. That per-run record is a **checkpoint**, and its id is the run's id.

```sh
harness --json run "edit things" --provider mock --mode accept-edits
```

```json
{
  "checkpoint_id": "775c7834-d029-4de2-8b1f-6d87d6be676f",
  "finish_reason": "completed",
  "response": "Edited file.txt, created new.txt, deleted keep.txt.",
  "run_id": "775c7834-d029-4de2-8b1f-6d87d6be676f",
  …
}
```

`harness checkpoints` lists the checkpoints **for the current workspace**, newest first:

```text
run_775c7834d0294de28b1f6d87d6be676f	2 files	2026-12-14 05:27:23
```

`harness rollback CHECKPOINT` puts the files back: changed files get their old contents, deleted files return, moved files go back where they were, and files the run created are removed.

```sh
harness rollback 775c7834-d029-4de2-8b1f-6d87d6be676f
```

```text
Restored 2 file(s) from run_775c7834d0294de28b1f6d87d6be676f:
  file.txt
  new.txt
```

### Later edits are protected

Rollback first checks that every file is still as the run left it. If you, or a later run, changed one since, nothing is restored:

```text
error: checkpoint failed: rollback would overwrite later changes to file.txt; inspect the files or use --force
```

`--force` restores anyway and discards the later changes. The check is all-or-nothing: one modified file blocks the whole rollback.

The same check is why rolling back twice fails. After a rollback the files no longer match what the run left, so a second `harness rollback` of the same checkpoint reports "would overwrite later changes" for every file. That is expected; the first one worked.

### Undo inside a session

| Interface | Command | Effect |
| --- | --- | --- |
| `harness chat` | `/undo` (or `/rollback`) | Restores the files changed by the last run. Prints `restored N file(s):` and the paths, `the last run changed no files`, or `nothing to undo in this session yet`. |
| terminal UI | `/undo` (or `/rewind`) | Rolls back the latest run; repeat to go further back. |

Neither uses `--force`: they refuse rather than overwrite your later edits.

### What a checkpoint covers

| Change made by | Recorded | Undone by rollback |
| --- | --- | --- |
| `write_file`, `edit_file`, `multi_edit` | yes | yes |
| `apply_patch`, including files it adds, deletes, and moves | yes | yes |
| `delete_file` | yes | yes: the file is restored |
| `move_file` | yes, as two files (the source and the destination) | yes: the file is moved back |
| sub-agents using those tools | yes, in the parent run's checkpoint | yes |
| shell commands (`bash`, `run_command`, background processes) | no | no |
| MCP tools | no | no |

Every file tool that changes the workspace is covered. A run that deleted `keep.txt` and moved `d/a.txt` to `d/b.txt`, rolled back:

```text
Restored 3 file(s) from run_1cdd54b97f9e4fc89e869d9b33f5919e:
  d/a.txt
  d/b.txt
  keep.txt
```

Shell commands are outside the file tools by design: a checkpoint cannot know what a process wrote. For anything a command changed, rely on git.

Other facts:

- Rollback restores file contents. It does not rewind the conversation: the session still contains the run, and the model still believes it made the changes. Tell it you undid them, or fork from an earlier point.
- A checkpoint is created for every run, including runs that change nothing (`0 files`).
- `--no-checkpoint`, or `"checkpoints": false` in your settings or a trusted project's, turns recording off. The JSON report then has `"checkpoint_id": null`.
- Checkpoints are never deleted automatically. They live under `<data dir>/checkpoints/` and can be removed by hand.
- Rollback and git are independent. Rollback does not touch the index or create commits.

## Long sessions: pruning and compaction

A model has a fixed context window, and a long session outgrows it. Harness keeps the stored transcript complete and sends the model a **view** of it that fits:

1. **Pruning.** Old, large, or superseded tool output in the view is replaced by one-line stubs. This costs nothing and you are not told.
2. **Compaction.** If that is not enough, the oldest part of the conversation is replaced by a structured summary, and the most recent turns are kept word for word. The summary is written by the same model, so it costs tokens, which are added to the run's usage.
3. **Recovery.** If the provider still rejects a request as too large, Harness compacts and retries once.

What you see is a warning line each time a compaction happens. This run read four large files with the context window set artificially small (`--context-window 6000`):

```text
Reading big0.txt.
● read_file big0.txt
  └ done in 1 ms
warning: context compacted: 1 earlier messages summarised (about 2038 → 688 tokens)
Reading big2.txt.
● read_file big2.txt
  └ done in 0 ms
warning: context compacted: 3 earlier messages summarised (about 2717 → 688 tokens)
```

What that means for you:

- **Nothing is lost on disk.** `harness show` and `export` still have every message and every tool result in full. The summary is stored too, as a message that begins `<context_summary generation="1">`, so a resumed session continues from its last compaction instead of redoing it.
- **The model has forgotten details.** After a compaction it works from the summary plus the recent turns. The summary tells it that earlier tool output is gone and that it should re-read a file rather than rely on memory. If it seems to have lost track of something specific, say it again or point it at the file.
- **A compacted session still verifies.**
- The terminal UI shows a context estimate (`ctx ~N%`) in the status bar.

Controls:

| Flag | Effect |
| --- | --- |
| `--context-window TOKENS` | The window to manage. Needed only for models the built-in catalog does not know; otherwise the catalog's figure is used. For an unknown model without this flag, 128,000 is assumed. |
| `--no-compaction` | Never prune or summarise. Requests grow until the provider refuses them, and the run then fails. Useful when you need the model to see exactly the stored transcript. |

There is no command to compact on demand in `run` or `chat`. The design is described in [`crates/harness-context`](../../crates/harness-context/README.md).
