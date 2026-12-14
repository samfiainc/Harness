# Evaluations

This directory holds task suites for the runner in
[`crates/harness-eval`](../crates/harness-eval/README.md).

| Suite | What it is |
| --- | --- |
| [`smoke/`](smoke) | 15 small, offline coding tasks with scripted reference solutions. A regression test of the harness's agent loop and tools. |

**What this is not.** The smoke suite does not measure model quality: its
tasks are deliberately easy and there are only 15 of them. No public
benchmark has been run with this code and no benchmark scores are claimed
anywhere in this repository. The adapters for
[SWE-bench](../crates/harness-eval-swe/README.md) and
[Terminal-Bench](../crates/harness-eval-terminal/README.md) convert formats;
they do not ship results.

## Running the smoke suite

There are two ways to use it.

**As a regression test of the harness (no model, no network).** Each task has
a `reference.json`: a scripted "model" in the format of the binary's offline
`mock` provider. Replaying it drives the real agent loop and the real tools,
and every task must pass:

```sh
cargo build -p harness
HARNESS_EVAL_BIN="$PWD/target/debug/harness" \
    cargo test -p harness-eval --test smoke_suite -- --nocapture
```

Without `HARNESS_EVAL_BIN` the same test file still checks the manifests and
scripts, that an agent which does nothing passes no task, and that the
scripts solve every task when their tool calls are applied by a small
stand-in. Set `HARNESS_EVAL_RUN_DIR=<dir>` to keep the run directories.

**Against a real model.** Until the `harness eval` subcommand exists (see the
[crate README](../crates/harness-eval/README.md#wiring-harness-eval)), call
the library: load the suite, build a `ProcessAgent::harness(binary, &["-m",
"provider/model"])`, and pass both to `run_suite`. That spends tokens with
whichever provider the environment configures.

Tasks declare the programs they need (`requires`). A task whose requirement
is not on `PATH` is skipped with a reason and excluded from every rate. The
smoke suite needs `git` and `sh` throughout, and `python3`, `cargo` or `node`
for the tasks that say so; nine of the fifteen need no language toolchain.

## Layout

```text
<suite>/suite.json                 name, description, default agent timeout
<suite>/tasks/<id>/task.json       the task
<suite>/tasks/<id>/fixture/        the files an attempt starts from
<suite>/tasks/<id>/reference.json  scripted reference solution (optional)
<suite>/tasks/<id>/verify.sh       check script, when a command verifier uses one
```

`task.json`:

```json
{
  "schema_version": 1,
  "id": "fix-python-test",
  "title": "Fix a failing Python unit test",
  "category": "bug-fix",
  "tags": ["python"],
  "prompt": "The unit tests in test_inventory.py fail. Find the bug in inventory.py and fix it. Do not change the tests.",
  "workspace": {"type": "fixture", "path": "fixture"},
  "requires": ["python3"],
  "timeout_ms": 120000,
  "verifier": {
    "type": "all",
    "verifiers": [
      {"type": "command",
       "command": {"program": "python3", "args": ["-m", "unittest", "-q", "test_inventory"]},
       "timeout_ms": 60000},
      {"type": "diff", "allowed": ["inventory.py"], "require_changes": true}
    ]
  },
  "reference_script": "reference.json"
}
```

The `id` must equal the directory name. Unknown fields are errors, so a typo
cannot silently disable a check.

### Workspace sources

| `type` | Starting state |
| --- | --- |
| `empty` | an empty directory |
| `fixture` | a copy of `path`; with `"init_git": true` also a Git repository with one commit |
| `tarball` | `path` extracted with `tar`, committed as a new Git repository |
| `patch` | a new Git repository with the patch `path` applied and committed |
| `git` | a clone of the local repository `repository` at `commit` (never fetched from a network) |

Every attempt gets its own copy in a temporary directory outside this
repository, and the copy is deleted afterwards. The attempt's starting state
is recorded in a snapshot repository the agent cannot see; the final diff is
taken against it.

### Verifiers

Verifiers run after the agent has finished, outside the agent, on the
attempt's workspace.

| `type` | Passes when |
| --- | --- |
| `command` | the program exits 0. No shell is inserted. `{task_dir}` and `{workspace}` are expanded in arguments, and output is kept up to `max_output_bytes` per stream (head and tail). |
| `file` | the file's contents satisfy `matcher` |
| `path` | the path exists, or does not (`"exists": false`) |
| `response` | the agent's final message satisfies `matcher` |
| `diff` | every changed file matches an `allowed` pattern (if any are given) and none matches a `protected` one; with `require_changes`, something changed |
| `all` / `any` / `not` | all children pass / one passes / the child fails |

Matchers: `exact` (optionally `"trim": true`), `contains`, `regex`, and
`json_subset` (the file parses as JSON and contains the given value; extra
keys are allowed). Diff patterns use `*`, `?` and `**`.

Two rules of thumb:

* **Always add a `diff` check.** A test command alone can be satisfied by
  editing the test. With an allow-list, doing so is reported as
  `protected_file_violation` instead of a pass.
* **Keep check scripts in the task directory**, not in the fixture, and call
  them as `sh {task_dir}/verify.sh`. The agent cannot edit what is not in its
  workspace.

Files matched by a `.gitignore` in the fixture are not counted as changes, so
give fixtures the ignore file a real project would have (`__pycache__/`,
`/target`). Otherwise an agent that merely runs the tests "changes" files.

## Adding a task

1. Create `tasks/<id>/` with `task.json` and a `fixture/` that is as small as
   it can be while still requiring the behaviour you want to see.
2. Write the verifier, including a `diff` check. Declare every program the
   verifier runs in `requires`.
3. Write `reference.json`: an array of turns, each with optional `text` and
   `tool_calls` (`name`, `arguments`), ending with a text-only turn. Use the
   tool names and arguments the binary accepts (`read_file`, `edit_file`,
   `multi_edit`, `write_file`, `search_content`, `bash`, ...).
4. Run the tests above. They enforce the things that are easy to get wrong:
   the task must **fail** when the agent does nothing, the script must make it
   **pass**, and through the real binary it must replay turn for turn.

Reference scripts are replayed with context compaction switched off: a
compaction asks the model for a summary, which would consume the script's
next turn.

## Reading a report

A run directory contains:

```text
results.json                         everything, machine-readable
REPORT.md                            the same, for people
tasks/<id>/attempt-<n>/result.json   outcome, timings, token usage, verifier output
tasks/<id>/attempt-<n>/final.diff    everything the attempt changed
tasks/<id>/attempt-<n>/response.txt  the agent's final message
```

**Outcomes.** Each attempt ends in exactly one:

| Outcome | Meaning |
| --- | --- |
| `passed` | the verifier passed |
| `verifier_failed` | the agent finished; the verifier did not pass |
| `protected_file_violation` | the agent changed files it must not change |
| `timeout` | the agent did not finish before the task deadline |
| `agent_error` | the agent could not start or reported an error |
| `infrastructure_error` | the workspace could not be prepared, or the verifier itself could not run. Not the agent's doing; fix the environment and re-run |
| `skipped` | a required program is missing |

**Pass rate.** A task counts as passed only if every one of its attempts
passed. The rate is that count over the evaluated (not skipped) tasks, and
the 95% interval next to it is a Wilson score interval with tasks as the
independent trials. With several attempts per task the report also gives the
mean per-task pass fraction and how many tasks passed at least once.

**Take the interval seriously.** Fifteen out of fifteen has a 95% interval of
roughly 80% to 100%. A suite this size can tell "works" from "broken"; it
cannot rank two good configurations.

**Cost and latency.** Percentiles are nearest-rank, so each is a value that
occurred. Cost is summed only over attempts that reported one. The `harness`
binary's JSON report does not currently include a cost, so runs through
`ProcessAgent` show cost as n/a rather than as zero.

**Resuming.** Running again into the same directory reuses every finished
attempt whose task has not changed, and re-runs skipped and
infrastructure-error attempts. A report marked *incomplete* comes from a
cancelled run; its missing attempts are absent, not failed.

## Comparing two runs

`compare_runs(baseline_dir, candidate_dir, output_dir, alpha)` writes
`comparison.json` and `COMPARISON.md`. The comparison is paired by task and
uses an exact McNemar test on the tasks whose outcome differs between the
runs.

When fewer than six tasks differ, that test cannot reach p < 0.05 whatever
the split, so the verdict is **no conclusion** and the report says so. On the
smoke suite this is the expected verdict for any two runs that are not wildly
different. Cost and latency differences are shown but never tested.
