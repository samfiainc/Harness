# Performance benchmarks

`harness-tools` has a Criterion benchmark target for repository operations on deterministic synthetic workspaces. It exercises the public asynchronous `Tool::execute` entry points; it does not use mock filesystems or duplicate tool implementations.

## Quick smoke checks

Run the small correctness fixture twice per read-only operation and verify exact outputs, counts, sorting, and repeatable atomic edits:

```sh
cargo test -p harness-tools --test performance_smoke
```

Run each benchmark at every repository size once through Criterion's test mode:

```sh
cargo test -p harness-tools --bench performance
```

For a short timed run, enable the smoke profile:

```sh
HARNESS_BENCH_SMOKE=1 cargo bench -p harness-tools --bench performance
```

The smoke profile benchmarks only the 32-file repository, takes 10 samples, uses a 100 ms warm-up and a one-second measurement target, disables plots, and uses flat sampling for atomic edits. It is intended to validate the harness quickly. **Do not save a smoke run as a baseline or compare its timings with a full run.**

## Full benchmarks and baselines

Save a baseline before making a performance-sensitive change:

```sh
cargo bench -p harness-tools --bench performance -- --save-baseline before
```

After the change, compare against that saved baseline:

```sh
cargo bench -p harness-tools --bench performance -- --baseline before
```

Criterion writes measurements and HTML reports below `target/criterion/`; open `target/criterion/report/index.html` for the report index. The `target` directory is ignored, so baseline data remains local to the checkout. Use a new, descriptive baseline name for each independent experiment.

For meaningful comparisons:

- Use the full profile for both runs, with the same toolchain, dependency lockfile, benchmark fixture, and baseline name.
- Run on the same machine and power mode, with comparable CPU, memory, and filesystem conditions. Avoid other intensive workloads while measuring.
- Let the benchmark build finish before interpreting timings. Criterion warm-up is not a substitute for a quiet, thermally stable machine.
- Treat small changes cautiously and inspect Criterion's confidence intervals and outlier reports. Filesystem-heavy results, especially atomic edits, can vary across disks and operating systems.
- Do not compare absolute timings between different machines or commit generated measurements as a universal performance claim.

## Synthetic repositories

The generator creates valid Rust, Python, and TypeScript source files in 16-file modules, plus one Rust atomic-edit target. File names, source text, search matches, and directory layout are deterministic. An empty `.git` directory and a `.gitignore` rule enable the same ignore handling used by the tools; an additional ignored Rust file must not affect results.

| Size | Generated source files | Edit-target padding lines |
| --- | ---: | ---: |
| `small` | 32 | 32 |
| `medium` | 128 | 128 |
| `large` | 512 | 512 |

The benchmark context allows up to 4 MiB of output so formatting is not dominated by output truncation at these fixture sizes. Repository creation, source generation, and temporary-directory cleanup are outside the measured regions.

| Criterion group | Workload | Reported throughput |
| --- | --- | --- |
| `search` | Case-sensitive literal search for a term present in every fifth generated file, with up to 1,000 results. The query scans the repository and respects ignore rules. | Generated source files per second |
| `repository_map` | Syntax-aware extraction across the repository, with file and symbol limits of 5,000. | Generated source files per second |
| `atomic_edit` | One exact replacement in `src/atomic_edit.rs`, including the production temporary-file write, `sync_all`, and atomic rename. | Edit-target bytes per second |
| `listing` | Ignore-aware, sorted file listing with a limit of 5,000. | Generated source files per second |

Each atomic-edit iteration starts from identical content. Restoring that content uses `BatchSize::PerIteration` and is excluded from the timed region; only the actual `EditFile` call is measured. The other operations reuse their generated repository and clone their JSON arguments for each invocation.

The harness measures tool execution, including argument deserialization, workspace path checks, filesystem traversal or parsing, output formatting, and (for edits) durable replacement. It does not measure the tool registry's timeout wrapper, model/provider work, session persistence, CLI rendering, or end-to-end agent latency.

## End-to-end latency of the binary

Measured on 2026-12-14 with a release build (`cargo build --release -p harness`) on Apple Silicon macOS, in an empty git repository, using the offline scripted provider so no network or model time is included:

| Measurement | Result |
| --- | --- |
| `harness --version` | under 10 ms |
| `harness --json run hi --provider mock` (warm file cache) | about 50 ms wall clock |
| Same command, first run after the build (cold cache) | about 0.9 s |
| Binary size (`strip`, thin LTO) | 15.8 MB |

The 50 ms covers everything a real run does before and after the model call: loading settings and extensions, building the tool registry, assembling the system prompt, creating a session, checkpoint setup, durable event writes with fsync, and writing the final report. It is a single-machine observation, not a benchmark; reproduce it with:

```sh
cargo build --release -p harness
cd "$(mktemp -d)" && git init -q .
time /path/to/target/release/harness --data-dir ./.h --json run hi --provider mock
```
