# harness-eval

Infrastructure for measuring the agent: a task-suite runner, verifiers,
reports, and paired comparisons. It is independent of `harness-runtime`, so
it can evaluate any agent that implements one small trait, including a built
`harness` binary.

**Status.** This crate is infrastructure plus tests of that infrastructure.
The only suite in the repository is the 15-task smoke suite in
[`evals/smoke`](../../evals/README.md), which is a regression test of the
harness, not a measure of model quality. No benchmark has been run with this
code and no scores are claimed.

## What it does

```text
Suite ──► run_suite ──► per attempt: workspace ─► agent ─► diff ─► verifier ─► result.json
              │
              └──► results.json + REPORT.md ──► compare_runs ──► comparison.json + COMPARISON.md
```

* **Tasks and suites** (`TaskSpec`, `Suite`): a prompt, a workspace source, a
  verifier, toolchain requirements and an optional scripted reference
  solution. Loaded from `<suite>/tasks/<id>/task.json` or built by an adapter.
* **Runner** (`run_suite`, `RunConfig`): N attempts per task, bounded
  parallelism, a per-task deadline with cooperative cancellation and a grace
  period, and whole-run cancellation.
* **Isolation** (`PreparedWorkspace`): each attempt gets a fresh temporary
  directory built from a fixture directory, tarball, patch, or local Git
  commit. The starting state is committed to a snapshot repository *outside*
  the workspace, so the agent cannot alter the baseline and the task's own
  `.git`, if it has one, is untouched.
* **Durable artifacts**: `result.json` (outcome, timings, token usage, cost,
  verifier output), `final.diff`, and `response.txt` per attempt.
  `result.json` is written last and atomically; its presence marks the
  attempt complete.
* **Resume**: re-running into the same directory reuses finished attempts
  whose task fingerprint (definition plus fixture contents) still matches.
  Skipped and infrastructure-error attempts are retried; attempts interrupted
  by cancellation were never recorded and run again.
* **Verifiers** (`Verifier`): `command`, `file`, `path`, `response`, `diff`,
  `all`, `any`, `not`. They run after the agent, outside it.
* **Reports** (`SuiteResults`, `render_report`): strict pass rate with a 95%
  Wilson interval, per-task table, latency and cost percentiles, and failure
  categories.
* **Comparison** (`compare_results`, `compare_runs`): paired per-task deltas
  and an exact McNemar test that returns "insufficient data" instead of a
  winner when too few tasks differ.

The older scripted-command layer (`EvaluationManifest`, `EvaluationRunner`,
`IndependentVerdictReport`, `PairedComparisonRecord`) is unchanged.

Manifest format, verifier reference, and how to read a report:
[`evals/README.md`](../../evals/README.md).

## Connecting an agent

```rust
#[async_trait]
pub trait EvalAgent: Send + Sync {
    async fn run(&self, request: AgentRequest<'_>) -> Result<AgentOutcome, AgentError>;
}

#[async_trait]
pub trait AgentFactory: Send + Sync {
    async fn create(&self, task: &TaskSpec, workspace: &Path)
        -> Result<Box<dyn EvalAgent>, AgentError>;
}
```

The factory is called once per attempt, after the workspace exists. The agent
receives the prompt, the workspace, the attempt's artifact directory, the
deadline and a cancellation token, and returns its final response, status,
token usage, and optionally cost, step count and a transcript reference.
Returning `Err` means the agent could not run; a wrong answer is not an
error, it is for the verifier to find.

### With a binary: `ProcessAgent`

`ProcessAgent` runs a program per attempt in the workspace and reads the JSON
report `harness --json run` prints. It needs no code in `crates/harness`.

```rust
use std::sync::Arc;
use harness_eval::{ProcessAgent, RunConfig, Suite, run_suite};

let suite = Suite::load("evals/smoke")?;

// Deterministic, offline: replay each task's reference script through the
// real agent loop and tools.
let agent = ProcessAgent::harness_reference("target/debug/harness");

// Or a real model (spends tokens with the configured provider):
// let agent = ProcessAgent::harness("target/release/harness", &["-m", "provider/model"]);

let mut config = RunConfig::new("runs/2026-01-01-reference", "reference");
config.attempts = 1;
config.parallelism = 4;
let output = run_suite(&suite, Arc::new(agent), config).await?;
println!("{}", output.report_path.display());
```

`ProcessAgent::harness` runs
`harness --workspace {workspace} --data-dir {attempt_dir}/harness-data --json
run --mode auto --no-subagents <extra args> -- {prompt}`. Session data
therefore lands in the attempt directory, and the transcript reference in
`result.json` is the session id. Exit status 2 (stopped at a limit) is
recorded as an incomplete run that is still verified.

Note `--mode auto`: every tool call is pre-approved. The workspace is a
throwaway copy, but commands run with the invoking user's permissions unless
a sandbox flag is added to the extra arguments.

The binary's JSON report has no cost field today, so cost is reported as n/a
for process runs. `ProcessAgent` reads `cost_usd` if the report gains one.

### In process: `harness_runtime::Agent`

An integrator who wants to avoid a process per attempt implements the two
traits in `crates/harness` (this crate must not depend on the runtime):

1. `AgentFactory::create(task, workspace)`: build the provider, a
   `ToolRegistry` rooted at `workspace`, a session store under a per-run data
   directory, and a `harness_runtime::Agent` with `PermissionMode::Auto`
   permissions, the same way `App::build` does for `harness run`. Return a
   struct holding that agent and the model's pricing.
2. `EvalAgent::run(request)`: `agent.create_session(request.workspace)`, then
   `agent.run_with(&mut session, request.prompt.to_owned(), RunOptions {
   cancellation: request.cancellation.clone(), ..Default::default() })`.
3. Map the `RunReport`: `response` to `AgentOutcome::response`; `usage` field
   by field to `TokenUsage`; `steps`; the session id to `transcript`;
   `FinishReason::Completed` to `AgentStatus::Completed`, `MaxSteps` and
   `MaxTokens` to `AgentStatus::Incomplete`, and `ProviderError`,
   `ToolError` and `RuntimeError` to `Err(AgentError)`. Compute `cost_usd`
   from the catalog's `ModelPricing` when it has one; leave it `None`
   otherwise. Never estimate.

## Wiring `harness eval`

The subcommand belongs to `crates/harness`. Everything it needs is exported
here; the suggested surface is:

| Command | Calls |
| --- | --- |
| `harness eval run <suite-dir> --out <run-dir> [--subject NAME] [--attempts N] [--parallel N] [--task ID]... [--timeout SECS] [--keep-workspaces never\|on-failure\|always] [--reference] [agent flags]` | `Suite::load`, then `run_suite(&suite, factory, config)` |
| `harness eval report <run-dir>` | `rewrite_report(run_dir)` |
| `harness eval compare <baseline-run-dir> <candidate-run-dir> --out <dir> [--alpha 0.05]` | `compare_runs(baseline, candidate, out, alpha)` |

For `eval run`:

* build `RunConfig::new(run_dir, subject)` and set `attempts`, `parallelism`,
  `tasks`, `timeout`, `keep_workspaces` from the flags;
* connect Ctrl-C to `config.cancellation` (a cancelled run still writes a
  report, marked incomplete, and can be resumed by repeating the command);
* set `config.progress` to print one line per finished attempt;
* choose the factory: with `--reference`,
  `ProcessAgent::harness_reference(std::env::current_exe()?)`; otherwise
  either `ProcessAgent::harness(current_exe, &agent_flags)` or the in-process
  factory described above;
* exit 0 when `output.results.summary.tasks_passed_all ==
  output.results.summary.tasks_evaluated` and the run is complete, non-zero
  otherwise, and print `output.report_path`.

The integrator's end-to-end test should be the one already in this crate,
pointed at the binary Cargo builds for the `harness` package:

```sh
cargo build -p harness
HARNESS_EVAL_BIN="$PWD/target/debug/harness" \
    cargo test -p harness-eval --test smoke_suite -- --nocapture
```

It asserts that every smoke task passes and that each run replayed its
script turn for turn. Inside `crates/harness/tests`, the equivalent is to
call `run_suite` with `ProcessAgent::harness_reference(env!("CARGO_BIN_EXE_harness"))`
and make the same two assertions.

## What the tests cover

All tests are offline and deterministic.

* Statistics against hand-computed values (Wilson, nearest-rank percentiles,
  exact McNemar).
* Workspaces: every source type, isolation from the fixture, ignored files,
  diff truncation, agent-made commits, refusal to clone from a network.
* Every verifier, including failure, timeout, missing-program and
  path-escape cases.
* The runner with in-process fake agents: outcomes, artifacts, deadlines,
  cancellation, panics, parallelism bounds, resume, fingerprint invalidation,
  skips, kept workspaces.
* `ProcessAgent` against small shell programs.
* The smoke suite, as described in [`evals/README.md`](../../evals/README.md).

Not covered: Windows (process-group cleanup and the smoke suite's `sh`
verifiers are Unix-only; most tests are `#[cfg(unix)]`), and any run against
a live model.
