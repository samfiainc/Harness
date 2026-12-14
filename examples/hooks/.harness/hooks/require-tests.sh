#!/bin/sh
# Stop hook: do not let the agent finish while the test command fails.
#
# Usage in hooks.json:
#   "command": "\"$HARNESS_PROJECT_DIR\"/.harness/hooks/require-tests.sh cargo test --quiet"
#
# Exits 2 with the tail of the test output on standard error, which sends the
# agent back to work with that output as the reason. Harness lets Stop hooks
# extend one run at most three times, so this cannot loop for ever.

if [ "$#" -eq 0 ]; then
    echo "require-tests: no test command given; pass it as arguments in hooks.json" >&2
    exit 1 # a warning for the user, not a block
fi

# The payload is not needed, but read it so the writer never sees a closed pipe.
cat > /dev/null

# Sub-agents finish through the same event. Skip the suite when the working
# tree is clean: nothing changed, so nothing needs testing.
if git rev-parse --is-inside-work-tree > /dev/null 2>&1 \
    && [ -z "$(git status --porcelain 2> /dev/null)" ]; then
    exit 0
fi

output=$("$@" 2>&1)
status=$?
if [ "$status" -eq 0 ]; then
    exit 0
fi

{
    echo "The tests fail (\`$*\` exited with status $status). Fix them before finishing."
    echo "Last lines of the output:"
    printf '%s\n' "$output" | tail -n 40
} >&2
exit 2
