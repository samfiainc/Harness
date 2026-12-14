#!/bin/sh
printf 'fixture stdout\n'
printf 'fixture stderr\n' >&2

if [ "${HOME+x}" = x ]; then
    printf 'HOME leaked into the verifier\n' >&2
    exit 90
fi
if [ "$EXPECTED" != "fixture" ]; then
    printf 'explicit environment missing\n' >&2
    exit 91
fi
if [ ! -f answer.txt ]; then
    printf 'answer.txt is missing\n' >&2
    exit 1
fi
if [ "$(cat answer.txt)" != "fixed" ]; then
    printf 'answer.txt is incorrect\n' >&2
    exit 1
fi
printf 'verifier passed\n'
