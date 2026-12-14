# harness-eval-swe

An adapter between [SWE-bench](https://www.swebench.com) and the
[`harness-eval`](../harness-eval/README.md) runner: it reads SWE-bench
records, turns them into runner tasks, and writes the runner's diffs out as a
predictions file for the official evaluation harness.

> **No benchmark has been run with this code, and no SWE-bench score is
> claimed.** The tests use small local fixtures only. This crate has never
> been exercised against the real dataset files or the official Docker
> evaluation harness; see [What is not verified](#what-is-not-verified).

## The formats, and where they are defined

| Thing | Format | Source |
| --- | --- | --- |
| Dataset record | `instance_id`, `repo`, `base_commit`, `problem_statement`, `hints_text`, `created_at`, `version`, `environment_setup_commit`, `patch`, `test_patch`, `FAIL_TO_PASS`, `PASS_TO_PASS`; SWE-bench Verified adds `difficulty` | [Dataset card for `SWE-bench_Verified`](https://huggingface.co/datasets/princeton-nlp/SWE-bench_Verified), [datasets guide](https://github.com/SWE-bench/SWE-bench/blob/main/docs/guides/datasets.md) |
| `FAIL_TO_PASS`, `PASS_TO_PASS` | a **string containing a JSON list** of test names | the dataset card's feature types (`dtype: string`) and field descriptions |
| Local dataset file | `.json` (array of records) or `.jsonl` (one record per line) | `load_swebench_dataset` in [`swebench/harness/utils.py`](https://github.com/SWE-bench/SWE-bench/blob/main/swebench/harness/utils.py) |
| Predictions | `.jsonl`, one object per line with `instance_id`, `model_name_or_path`, `model_patch` (a `.json` array is also accepted upstream) | [evaluation guide](https://github.com/SWE-bench/SWE-bench/blob/main/docs/guides/evaluation.md) |

These were read in December 2026. Check them again before relying on this
adapter for a submission.

### What was wrong before

* `FAIL_TO_PASS` and `PASS_TO_PASS` were typed as lists, so every published
  record failed to parse. Both encodings are now accepted.
* Unknown fields were rejected, so SWE-bench Verified's `difficulty` (and any
  future field) made records fail. Unknown fields are now ignored and
  `difficulty` is kept.
* Only the crate's own wrapper (`DatasetManifest`, with `schema_version`,
  `name`, `revision`, `instances`) could be loaded. `SweBenchInstance::load_records`
  and `DatasetManifest::from_records` now read the native `.jsonl` and
  `.json` files.
* Nothing produced a predictions file or a runner task.

## Getting a dataset

Nothing in this crate downloads anything. Export the dataset to a local file
yourself, for example with the `datasets` Python package:

```python
from datasets import load_dataset
load_dataset("SWE-bench/SWE-bench_Verified", split="test").to_json("verified.jsonl")
```

`to_json` writes JSON Lines. Record the dataset revision you exported; it
goes into the manifest's `revision`.

You also need a local clone of every repository the selected instances use,
containing their `base_commit`, laid out as `<repositories>/<owner>__<name>`:

```sh
git clone https://github.com/astropy/astropy repos/astropy__astropy
```

The runner clones from these directories and never from a network; a missing
clone is reported as an `infrastructure_error`.

## Producing predictions

```rust
use std::sync::Arc;
use harness_eval::{RunConfig, run_suite};
use harness_eval_swe::{DatasetManifest, PredictionSet};

let dataset = DatasetManifest::from_records("SWE-bench_Verified", "<revision>", "verified.jsonl")?;
let suite = dataset.to_suite("repos")?;

let run_dir = "runs/verified-my-model";
let output = run_suite(&suite, Arc::new(agent), RunConfig::new(run_dir, "my-model")).await?;

let predictions = PredictionSet::from_run(run_dir, &output.results, 1, "harness/my-model")?;
for warning in &predictions.warnings {
    eprintln!("warning: {warning}");
}
predictions.write_jsonl("predictions.jsonl")?;
```

`agent` is any `harness_eval::AgentFactory`; see the runner's README.

What the agent sees is the repository at `base_commit` and a prompt
containing only `problem_statement`. `hints_text`, the gold `patch`, the
`test_patch` and the grading test names are never given to it.

The patch is the runner's `final.diff`: a `git diff` of the whole working
tree against `base_commit`, including new files and anything the agent
committed. An attempt that changed nothing, was skipped, failed before a
diff existed, or whose diff was truncated by the runner's size limit yields
an **empty patch and a warning**, never a partial one.

## Scoring

The runner cannot tell whether an instance is resolved; that requires
running the repository's tests in the benchmark's Docker images. In the
runner's report for a SWE-bench suite, `passed` means only *"left a non-empty
diff"*, and every such report starts with a note saying so.

Scores come from the official harness:

```sh
python -m swebench.harness.run_evaluation \
    --dataset_name SWE-bench/SWE-bench_Verified \
    --predictions_path predictions.jsonl \
    --max_workers 8 \
    --run_id my-run
```

## Other pieces in this crate

`AttemptStore`, `ArtifactManifest`, `ContainerDescriptor` and `extract_patch`
predate the runner integration: an attempt ledger with hashed evidence files,
a validated description of a container invocation, and extraction of a
unified diff from free-form model output. They are independent of
`harness-eval`'s run directory and are not needed for the flow above.

## What is not verified

* Loading the real published dataset files. The record shape is taken from
  the dataset card; the tests use hand-written records in that shape.
* That the official harness accepts the predictions file. The format follows
  the evaluation guide and the test applies an exported patch with
  `git apply` to a pristine checkout, but `run_evaluation` itself has not
  been run.
* Any end-to-end run with a real model, and therefore any score.
