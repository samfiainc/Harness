# Example: a read-only review bot for CI

A small wrapper that asks Harness to review the changes on a branch, in **plan mode**, and turns the answer into an exit status.

| File | What it is |
| --- | --- |
| [`review.sh`](review.sh) | Builds the prompt, runs `harness --json run -` in plan mode, and hands the report to the parser. POSIX `sh`. |
| [`review-prompt.md`](review-prompt.md) | The instructions given to the model, ending in a required `VERDICT:` line. |
| [`parse-report.py`](parse-report.py) | Reads the JSON report, prints the review, and maps it to an exit status. |

The report format and exit codes of `harness run` are documented in the [automation guide](../../docs/guide/automation.md).

Requirements: `sh`, `git`, `python3`, and the `harness` binary.

## What "strict" means here

- **`--mode plan`** is given on the command line, so the agent can read files and run commands that are provably read-only (`git diff`, `git log`, `rg`), and nothing else. A flag outranks anything the repository's own `.harness/settings.json` says.
- **A fresh state directory** per run, so no `trusted_projects` entry, stored approval, or user-level hook applies to the code under review. The repository's hooks and MCP servers therefore never start.
- **`--no-mcp`**, belt and braces.
- **A guard for language servers.** A project settings file can switch `lsp` on without being trusted, and there is no flag to switch it off again, so `review.sh` refuses to run when `.harness/settings.json` sets `"lsp": true`.
- **Fail closed.** Anything other than a completed run with a clear verdict exits `3`, never `0`.

Plan mode is a permission boundary, not a sandbox. Add `--sandbox read-only` to the `harness` command in `review.sh` where the platform supports it (see the [sandbox guide](../../docs/guide/sandbox.md#platforms)).

## Exit status

| Status | Meaning |
| --- | --- |
| `0` | The review ended with `VERDICT: approve`, or there was nothing to review. |
| `1` | The review ended with `VERDICT: request-changes`. |
| `3` | No usable review: Harness failed, the run stopped at a limit, the reply had no verdict line, the base ref is missing, or the `lsp` guard tripped. |

## Try it offline

This builds a two-commit repository and replays a scripted review against it. It needs no API key. Run it from the repository root after `cargo build -p harness`.

```sh
export HARNESS=$PWD/target/debug/harness
EXAMPLE=$PWD/examples/strict-ci
DEMO=$(mktemp -d) && cd "$DEMO"

git init -q -b main repo && cd repo
printf 'def div(a, b):\n    return a / b\n' > calc.py
git add -A && git -c user.name=demo -c user.email=demo@example.invalid commit -qm base
git checkout -q -b feature
printf 'def div(a, b):\n    return a // b\n' > calc.py
git -c user.name=demo -c user.email=demo@example.invalid commit -qam "use floor division"

# A scripted model: it inspects the change, tries to edit a file, then reports.
cat > "$DEMO/script.json" <<'EOF'
[
 {"text":"Looking at the change.","tool_calls":[
   {"name":"bash","arguments":{"command":"git diff main...HEAD"}},
   {"name":"bash","arguments":{"command":"git log main..HEAD --oneline"}}]},
 {"tool_calls":[{"name":"write_file","arguments":{"path":"calc.py","content":"oops"}}]},
 {"text":"calc.py:2 switches `/` to `//`, which silently truncates results for non-integer inputs.\n\nVERDICT: request-changes",
  "usage":{"input_tokens":900,"output_tokens":40}}
]
EOF

HARNESS_PROVIDER=mock HARNESS_MOCK_SCRIPT="$DEMO/script.json" "$EXAMPLE/review.sh" main < /dev/null
echo "exit status: $?"
cat calc.py
```

```text
calc.py:2 switches `/` to `//`, which silently truncates results for non-integer inputs.

VERDICT: request-changes

[harness] finish_reason=completed steps=3 tokens=900 in / 40 out session=f4446463-ac4d-474d-acae-429969c29a05
exit status: 1
def div(a, b):
    return a // b
```

The two `git` commands ran, because they are read-only. The scripted `write_file` was refused by plan mode, so `calc.py` is exactly as committed. The verdict became exit status `1`.

## Use it in CI

Copy the three files into your repository (for example under `.ci/harness/`) and call `review.sh` with the base ref. In GitHub Actions:

```yaml
- uses: actions/checkout@v4
  with:
    fetch-depth: 0            # the review needs the base commit
- name: Review
  env:
    ANTHROPIC_API_KEY: ${{ secrets.ANTHROPIC_API_KEY }}
    HARNESS_MODEL: anthropic/claude-sonnet-5-5
  run: .ci/harness/review.sh "origin/${{ github.base_ref }}"
```

A complete workflow, including installing Harness, is in the [automation guide](../../docs/guide/automation.md#github-actions). The offline walkthrough above was run as written; the workflow snippet was not run on GitHub.

Things to decide for your project:

- **Whether a `request-changes` verdict should fail the job.** To make the review advisory, run `review.sh … || [ $? -eq 1 ]`, which still fails on `3`.
- **The limits.** `REVIEW_MAX_STEPS` (default 40) bounds the work, and so the cost, of one review.
- **Secrets.** The job needs a provider API key, and pull requests from forks should not get one. Run the review on `pull_request` from branches of your own repository, not on `pull_request_target` with fork code checked out.
- **The prompt.** `review-prompt.md` is yours to edit; keep the two `VERDICT:` lines, which `parse-report.py` looks for.
