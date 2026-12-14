#!/bin/sh
printf 'before timeout\n'
printf 'before timeout stderr\n' >&2
sleep 30 &
child=$!
printf '%s\n' "$child" > sleep.pid
wait "$child"
printf 'unreachable\n'
