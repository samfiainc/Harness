# harness-eval-terminal

Readers for the [Terminal-Bench](https://www.tbench.ai) task formats, a
conversion to [`harness-eval`](../harness-eval/README.md) runner tasks for
host-safe tasks, and the older per-attempt verifier ledger.

> **No benchmark has been run with this code, and no Terminal-Bench score is
> claimed.** This crate cannot produce one: Terminal-Bench is scored by its
> own harness running each task inside the task's container. What is here
> reads the task formats; it does not replace that harness.

## The formats, and where they are defined

Terminal-Bench has two task formats.

| | Original (`terminal-bench-core`, the `tb` harness) | Terminal-Bench 2.0 (Harbor) |
| --- | --- | --- |
| Config | `task.yaml`: `instruction`, `author_name`, `author_email`, `difficulty`, `category`, `tags`, `parser_name`, `max_agent_timeout_sec` (default 360), `max_test_timeout_sec` (default 60), `run_tests_in_same_shell` | `task.toml`: `schema_version`, `[task]`, `[metadata]`, `[agent] timeout_sec`, `[verifier] timeout_sec` (default 600), `[environment]` (`docker_image`, `cpus`, `memory_mb`, ...) |
| Instruction | the `instruction` key | `instruction.md` |
| Tests | a test script in the task directory | `tests/test.sh`, which writes a numeric reward to `/logs/verifier/reward.txt` or `/logs/verifier/reward.json` |
| Reference solution | in the task directory | `solution/solve.sh` |
| Environment | Docker, per task | `environment/` (Dockerfile or another spec) |
| Type here | `TerminalBenchTask`, `TaskManifest`, `load_tasks` | `HarborTask`, `HarborConfig`, `load_harbor_tasks`, `Reward` |

Sources, read in December 2026:

* Original format: the `Task` model in
  [`terminal_bench/handlers/trial_handler.py`](https://github.com/laude-institute/terminal-bench/blob/main/terminal_bench/handlers/trial_handler.py)
  and the [repository README](https://github.com/laude-institute/terminal-bench).
* Harbor format: [Harbor task documentation](https://harborframework.com/docs/tasks)
  (directory layout and the reward files), `TaskConfig` in
  [`src/harbor/models/task/config.py`](https://github.com/laude-institute/harbor/blob/main/src/harbor/models/task/config.py)
  (keys and defaults), and the tasks in
  [`laude-institute/terminal-bench-2`](https://github.com/laude-institute/terminal-bench-2)
  (for example `fix-git/task.toml`, which the unit test reproduces with the
  author's details replaced).

### What was wrong before

* The crate knew only `task.yaml`. Terminal-Bench 2.0, the current benchmark,
  is distributed in the Harbor layout and could not be loaded at all.
* `max_agent_timeout_sec` and `max_test_timeout_sec` were required. Upstream
  they are optional, with defaults of 360 and 60 seconds, so tasks that omit
  them failed to load.
* The crate did not forbid unsafe code (it called `libc::kill`). It now does.

Two things are deliberately not modelled: Harbor multi-step tasks (a `steps/`
directory instead of `instruction.md`), which are rejected with a clear
error, and `[agent] timeout_sec` when it is absent. Harbor has no task-level
default for the latter (the job configuration decides), so this crate falls
back to its own `FALLBACK_AGENT_TIMEOUT_SEC` of 600 seconds.

## Getting the tasks

Nothing in this crate downloads anything. Clone the task repository and
point the loader at it:

```sh
git clone https://github.com/laude-institute/terminal-bench-2
```

```rust
let tasks = harness_eval_terminal::load_harbor_tasks("terminal-bench-2")?;
```

## Submissions: there is no predictions file

Unlike SWE-bench, Terminal-Bench has no offline answer format that a harness
could emit and have graded later. A result is a *trial*: the agent ran inside
the task's container under the official harness, and the task's test script
wrote the reward there. Leaderboard results are Harbor job directories
(`harbor run --dataset terminal-bench@2.0 --agent <agent> --model <model>`,
then `harbor upload`).

Evaluating Harness on Terminal-Bench therefore needs a Harbor **agent
adapter**: a Python class deriving from Harbor's `BaseInstalledAgent` that
installs the `harness` binary in the task container and runs
`harness run --mode auto "<instruction>"` there. **That adapter does not
exist in this repository** (it is Python and belongs with a Harbor
installation, not in this Rust workspace). Until it exists, Harness cannot
be scored on Terminal-Bench.

What this crate offers toward that:

* `HarborTask` gives the instruction and timeouts such an adapter needs.
* `Reward::read` parses `reward.txt` / `reward.json` from a verifier log
  directory copied out of a trial, and `Reward::write_text` writes a reward in
  the same form.

## Running a task on the host

`HarborTask::to_task(host)` and `TerminalBenchTask::to_task(host)` produce a
`harness-eval` task with the task's instruction and agent timeout. Because
the tasks assume their container, the caller must say how to run on the host:

```rust
use harness_eval_terminal::{HarborTask, host_suite};

let harbor = HarborTask::load("my-tasks/write-answer")?;
// An empty workspace, verified by `sh tests/test.sh` exiting 0.
let task = harbor.to_task(harbor.host_test_script())?;
let suite = host_suite("my-host-safe-tasks", vec![task])?;
```

This is for tasks you have checked to be host-safe, such as your own tasks
written in the Harbor layout. Official Terminal-Bench test scripts install
packages with `apt-get` and write to `/logs/verifier`; do not run them on a
workstation. Every report for such a suite starts with a note that its
results are not Terminal-Bench scores.

## The attempt ledger

`AttemptStore`, `Attempt`, `CommandPlan` and `VerifierResult` predate the
runner integration. They record one attempt of an original-format task on
disk, run an explicit verifier command with a cleared environment, bounded
output and process-group cleanup, and classify an interrupted attempt for
resumption. `CommandPlan` isolates arguments, directory and environment; it
is not an operating-system sandbox.

## What is not verified

* Loading the real task repositories. One published `task.toml` is
  reproduced in a unit test; the rest are untested.
* Anything involving containers, Harbor, or the `tb` harness.
* Any end-to-end run with a real model, and therefore any score.
