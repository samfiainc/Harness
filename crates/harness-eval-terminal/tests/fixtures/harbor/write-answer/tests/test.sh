#!/bin/sh
# Host-safe on purpose: no package installs and no absolute container paths.
# A real Harbor test script writes its reward to /logs/verifier/reward.txt.
test "$(cat answer.txt 2>/dev/null)" = "fixed"
