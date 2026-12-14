set -eu
test "$(python3 greet.py)" = "Hello, world!"
test "$(python3 greet.py --name Ada)" = "Hello, Ada!"
test "$(python3 greet.py --shout)" = "HELLO, WORLD!"
test "$(python3 greet.py --name Ada --shout)" = "HELLO, ADA!"
python3 greet.py --help | grep -q -- '--shout'
# The flag takes no value: a stray argument must be rejected.
if python3 greet.py --shout loud >/dev/null 2>&1; then
    echo "--shout accepted a value" >&2
    exit 1
fi
