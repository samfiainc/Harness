#!/usr/bin/env python3
"""Turn a `harness --json run` report into a CI result.

Usage: parse-report.py REPORT.json      (or `-` to read standard input)

Prints the review and a one-line summary. When GITHUB_STEP_SUMMARY is set
(GitHub Actions), also appends the review to the job summary.

Exit status: 0 approve, 1 request-changes, 3 no usable review.
"""
import json
import os
import re
import sys

VERDICT = re.compile(r"^VERDICT:\s*(approve|request-changes)\s*$", re.MULTILINE)


def main(argv):
    if len(argv) != 2:
        print(__doc__.strip(), file=sys.stderr)
        return 3
    try:
        text = sys.stdin.read() if argv[1] == "-" else open(argv[1], encoding="utf-8").read()
        report = json.loads(text)
    except (OSError, ValueError) as error:
        # An empty or truncated report means the run failed before finishing.
        print(f"parse-report: cannot read the report: {error}", file=sys.stderr)
        return 3

    reason = report.get("finish_reason")
    response = report.get("response") or ""
    usage = report.get("usage") or {}
    summary = (
        f"finish_reason={reason} steps={report.get('steps')} "
        f"tokens={usage.get('input_tokens', 0)} in / {usage.get('output_tokens', 0)} out "
        f"session={report.get('session_id')}"
    )

    print(response)
    print()
    print(f"[harness] {summary}")

    step_summary = os.environ.get("GITHUB_STEP_SUMMARY")
    if step_summary:
        with open(step_summary, "a", encoding="utf-8") as handle:
            handle.write(f"## Harness review\n\n{response}\n\n<sub>{summary}</sub>\n")

    if reason != "completed":
        # max_steps, max_tokens, ...: the reply may be cut off, so do not trust a verdict in it.
        print(f"parse-report: the run did not complete ({reason}); no verdict", file=sys.stderr)
        return 3

    verdicts = VERDICT.findall(response)
    if not verdicts:
        print("parse-report: the review contains no VERDICT line", file=sys.stderr)
        return 3
    # The prompt asks for the verdict last; if the model wrote several, the last one stands.
    return 0 if verdicts[-1] == "approve" else 1


if __name__ == "__main__":
    sys.exit(main(sys.argv))
