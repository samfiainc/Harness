#!/bin/sh
# Stand-in test suite for the example: passes once answer.txt contains 42.
# Replace the command in .harness/hooks.json with your project's real one
# (for example `cargo test --quiet` or `npm test --silent`).
if [ "$(cat answer.txt 2> /dev/null)" = "42" ]; then
    echo "1 test passed"
else
    echo "FAILED: answer.txt should contain 42"
    exit 1
fi
