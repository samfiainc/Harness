#!/bin/sh
# Review the changes on this branch with Harness in plan mode, and turn the
# result into an exit status a CI job can act on.
#
# Usage: review.sh [BASE_REF]          (default: origin/main)
#
# Exit status:
#   0  the review approved the change, or there was nothing to review
#   1  the review asked for changes
#   3  no usable review (the run failed, hit a limit, or gave no verdict)
#
# Environment:
#   HARNESS            path to the binary                    (default: harness)
#   HARNESS_DATA_DIR   state directory; use a fresh one in CI (default: a new temp dir)
#   HARNESS_MODEL / HARNESS_PROVIDER and the provider's API key select the model.
#   REVIEW_MAX_STEPS   model turns allowed                    (default: 40)
#   REVIEW_REPORT      where to keep the JSON report          (default: a temp file)

set -eu

base=${1:-origin/main}
harness=${HARNESS:-harness}
here=$(cd "$(dirname "$0")" && pwd)

# Pull-request code is untrusted. A fresh state directory guarantees that no
# `trusted_projects` entry, stored approval, or user hook applies to it.
if [ -z "${HARNESS_DATA_DIR:-}" ]; then
    HARNESS_DATA_DIR=$(mktemp -d)
    export HARNESS_DATA_DIR
fi
report=${REVIEW_REPORT:-$(mktemp)}

# A project settings file may switch language servers on without trust, and
# language servers run project code (see docs/guide/KNOWN_ISSUES.md). There is
# no flag to switch them back off, so refuse to review such a change.
if [ -f .harness/settings.json ] && grep -Eq '"lsp"[[:space:]]*:[[:space:]]*true' .harness/settings.json; then
    echo "review.sh: .harness/settings.json enables \"lsp\"; refusing to run on untrusted code" >&2
    exit 3
fi

if ! git rev-parse --verify --quiet "$base^{commit}" > /dev/null; then
    echo "review.sh: base ref '$base' does not exist here; fetch it first (git fetch origin main)" >&2
    exit 3
fi
changed=$(git diff --name-only "$base"...HEAD)
if [ -z "$changed" ]; then
    echo "review.sh: no changes against $base; nothing to review"
    exit 0
fi

# The prompt goes in on standard input (`run -`), so it can be any length and
# needs no shell quoting. Flags given here override anything the repository's
# own settings file says: plan mode is the hard read-only boundary.
status=0
{
    cat "$here/review-prompt.md"
    echo
    echo "Base: $base"
    echo "Changed files:"
    echo "$changed" | sed 's/^/- /'
} | "$harness" --json run - \
    --mode plan \
    --no-mcp \
    --max-steps "${REVIEW_MAX_STEPS:-40}" \
    > "$report" || status=$?

# 0 = completed, 2 = stopped at a limit; both leave a report to parse.
# Anything else means Harness itself failed and printed why on standard error.
if [ "$status" -ne 0 ] && [ "$status" -ne 2 ]; then
    echo "review.sh: harness exited with status $status" >&2
    exit 3
fi

python3 "$here/parse-report.py" "$report"
