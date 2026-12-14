#!/bin/sh
# Re-run the offline examples from docs/guide and examples/ against a built
# `harness` binary, and fail if the documented behaviour no longer holds.
#
#   cargo build -p harness
#   sh docs/guide/test_docs.sh [path/to/harness]
#
# Checks compare stable substrings of the output: messages, tool lines, field
# names. They never compare session ids, run ids, timestamps, or durations.
#
# Everything runs with the scripted provider in throwaway directories; nothing
# touches ~/.harness and nothing needs a network or an API key. Sections that
# need an optional tool (python3, git, curl, cargo, rustfmt, an OS sandbox)
# are skipped with a note when it is missing. Set DOCS_TEST_SKIP_CARGO=1 to
# skip the one section that compiles a crate.
#
# Exit status: 0 when every check passed, 1 otherwise.

set -u

GUIDE=$(cd "$(dirname "$0")" && pwd)
ROOT=$(cd "$GUIDE/../.." && pwd)
HARNESS=${1:-$ROOT/target/debug/harness}
case "$HARNESS" in /*) ;; *) HARNESS=$(pwd)/$HARNESS ;; esac

if [ ! -x "$HARNESS" ]; then
    echo "test_docs: $HARNESS is not an executable; run \`cargo build -p harness\` first" >&2
    exit 1
fi

# The examples assume nothing is configured.
unset HARNESS_MODEL HARNESS_PROVIDER HARNESS_MODE HARNESS_DATA_DIR HARNESS_MOCK_SCRIPT \
    HARNESS_THEME HARNESS_SERVER_TOKEN HARNESS_SERVER_BIND HARNESS_SERVER_ALLOWED_HOSTS \
    HARNESS_SERVER_ALLOWED_ORIGINS RUST_LOG \
    ANTHROPIC_API_KEY OPENAI_API_KEY GEMINI_API_KEY GOOGLE_API_KEY OPENROUTER_API_KEY \
    GROQ_API_KEY DEEPSEEK_API_KEY XAI_API_KEY MISTRAL_API_KEY TOGETHER_API_KEY \
    FIREWORKS_API_KEY CEREBRAS_API_KEY OPENAI_COMPATIBLE_BASE_URL OPENAI_COMPATIBLE_API_KEY
NO_COLOR=1
export NO_COLOR

TMP=$(mktemp -d)
# macOS temporary directories sit behind a symlink; the binary reports resolved paths.
TMP=$(cd "$TMP" && pwd -P)
SERVER_PID=""
cleanup() {
    [ -n "$SERVER_PID" ] && kill "$SERVER_PID" 2> /dev/null
    rm -rf "$TMP"
    rm -f /tmp/harness-docs-test-shared.txt
}
trap cleanup EXIT
trap 'exit 1' INT TERM

pass=0
fail=0
skipped=""
OUT=""
STATUS=0

section() { printf '\n== %s\n' "$1"; }

skip() {
    printf '   skipped: %s\n' "$1"
    skipped="$skipped
   - $1"
}

have() { command -v "$1" > /dev/null 2>&1; }

report_failure() {
    fail=$((fail + 1))
    printf 'FAIL  %s\n      %s: %s\n      output was:\n' "$1" "$2" "$3"
    printf '%s\n' "$OUT" | head -n 25 | sed 's/^/        /'
}

# check LABEL NEEDLE: $OUT must contain NEEDLE.
check() {
    case "$OUT" in
        *"$2"*) pass=$((pass + 1)) ;;
        *) report_failure "$1" "expected to find" "$2" ;;
    esac
}

# check_absent LABEL NEEDLE: $OUT must not contain NEEDLE.
check_absent() {
    case "$OUT" in
        *"$2"*) report_failure "$1" "expected NOT to find" "$2" ;;
        *) pass=$((pass + 1)) ;;
    esac
}

# check_status LABEL EXPECTED: $STATUS must equal EXPECTED.
check_status() {
    if [ "$STATUS" -eq "$2" ]; then
        pass=$((pass + 1))
    else
        report_failure "$1" "expected exit status" "$2 (got $STATUS)"
    fi
}

# check_file LABEL PATH / check_no_file LABEL PATH
check_file() {
    if [ -e "$2" ]; then pass=$((pass + 1)); else report_failure "$1" "expected file to exist" "$2"; fi
}
check_no_file() {
    if [ -e "$2" ]; then report_failure "$1" "expected file NOT to exist" "$2"; else pass=$((pass + 1)); fi
}

# fresh NAME: a new workspace $W and state directory $D.
fresh() {
    W=$TMP/$1/ws
    D=$TMP/$1/data
    rm -rf "${TMP:?}/$1"
    mkdir -p "$W" "$D"
    SCRIPT=$TMP/$1/script.json
}

# h ARGS...: run harness in $W with state in $D; output in $OUT, status in $STATUS.
h() {
    OUT=$("$HARNESS" -C "$W" --data-dir "$D" "$@" 2>&1 < /dev/null)
    STATUS=$?
}

# hs ARGS...: the same with the scripted provider reading $SCRIPT.
hs() {
    OUT=$(HARNESS_MOCK_SCRIPT="$SCRIPT" "$HARNESS" -C "$W" --data-dir "$D" "$@" 2>&1 < /dev/null)
    STATUS=$?
}

# tty KEYS ARGS...: run harness under a pseudo-terminal, as a person would, with
# $TTY_ENV added to its environment. KEYS is typed after the screen is drawn:
# groups separated by `|`, with Python escapes such as \r. What the program
# wrote, escape sequences included, is left in $OUT; the screen is drawn cell
# by cell, so only single words are reliable to look for. Needs python3.
TTY_ENV=""
cat > "$TMP/in_terminal.py" << 'EOF'
import fcntl, os, pty, select, struct, sys, termios, time

keys = sys.argv[1].encode().decode("unicode_escape").encode("latin-1")
pid, fd = pty.fork()
if pid == 0:
    fcntl.ioctl(0, termios.TIOCSWINSZ, struct.pack("HHHH", 40, 110, 0, 0))
    os.execvp(sys.argv[2], sys.argv[2:])
out = b""


def pump(seconds):
    global out
    end = time.time() + seconds
    while time.time() < end:
        if select.select([fd], [], [], 0.05)[0]:
            try:
                data = os.read(fd, 65536)
            except OSError:
                return
            if not data:
                return
            out += data


try:
    pump(0.5)
    # The UI asks the terminal what it supports; answer like a VT220.
    os.write(fd, b"\x1b[?62c")
    pump(1.5)
    for group in keys.split(b"|") if keys else []:
        os.write(fd, group)
        pump(0.8)
except OSError:
    pass
try:
    os.kill(pid, 15)
except OSError:
    pass
sys.stdout.write(out.decode("utf-8", "replace"))
EOF
tty() {
    tty_keys=$1
    shift
    # shellcheck disable=SC2086
    OUT=$(env $TTY_ENV python3 "$TMP/in_terminal.py" "$tty_keys" "$HARNESS" -C "$W" --data-dir "$D" "$@" 2>&1)
}

# json_string TEXT: TEXT as the inside of a JSON string.
json_string() { printf '%s' "$1" | sed 's/\\/\\\\/g; s/"/\\"/g'; }

# call TOOL_CALL_JSON FLAGS...: one scripted tool call, then "done".
call() {
    printf '[{"tool_calls":[%s]},{"text":"done"}]' "$1" > "$SCRIPT"
    shift
    hs run go --provider mock "$@"
}

# bash_call COMMAND FLAGS...: one scripted `bash` call.
bash_call() {
    command_json=$(json_string "$1")
    shift
    call "{\"name\":\"bash\",\"arguments\":{\"command\":\"$command_json\"}}" "$@"
}

# write_call PATH FLAGS...: one scripted `write_file` call.
write_call() {
    path_json=$(json_string "$1")
    shift
    call "{\"name\":\"write_file\",\"arguments\":{\"path\":\"$path_json\",\"content\":\"x\"}}" "$@"
}

# first_session_id: the full id of the most recently updated session in $D.
first_session_id() {
    "$HARNESS" --data-dir "$D" --json sessions 2> /dev/null \
        | sed -n 's/.*"id": "\([0-9a-f-]*\)".*/\1/p' | head -n 1
}

# json_field NAME: the string value of a top-level field in pretty JSON on stdin.
json_field() { sed -n "s/.*\"$1\": \"\\([^\"]*\\)\".*/\\1/p" | head -n 1; }

REFUSED_ASK="requires approval, and this run is non-interactive so nobody can approve it"

# ---------------------------------------------------------------------------
section "getting-started.md"
fresh gs
echo "# Demo" > "$W/README.md"

OUT=$("$HARNESS" --version 2>&1)
check "version" "harness "

h doctor
check "doctor: workspace line" "workspace       $W"
check "doctor: data directory line" "data directory  $D"
check "doctor: unconfigured provider" 'provider `anthropic` is not configured: set ANTHROPIC_API_KEY to your API key'
check "doctor: ollama needs no key" "ollama             ready (no key needed)"
check "doctor: mock provider" "mock               ready (offline scripted provider)"

h models
check "models: catalog entry" "anthropic/claude-fable-5-2"
check "models: trailer" 'Any other model works as `<provider>/<model-id>`'

h run "hello" --provider mock
check "run: default mock reply" "Harness is operational. This is the deterministic offline provider"
check "run: session line" "· mock/mock · mode ask"
check "run: no-terminal note" "note: no terminal to approve tool calls"
check_status "run: exits 0" 0
# The note follows the mode in force, wherever it came from.
for mode in plan auto; do
    h run "hello" --provider mock --mode "$mode"
    check_absent "no-terminal note: not printed with --mode $mode" "no terminal to approve tool calls"
    OUT=$(HARNESS_MODE=$mode "$HARNESS" -C "$W" --data-dir "$D" run hello --provider mock 2>&1 < /dev/null)
    check_absent "no-terminal note: not printed with HARNESS_MODE=$mode" "no terminal to approve tool calls"
    echo "{\"provider\": \"mock\", \"mode\": \"$mode\"}" > "$D/settings.json"
    h run "hello"
    check "settings supply mode $mode" "· mock/mock · mode $mode"
    check_absent "no-terminal note: not printed with mode $mode in settings" "no terminal to approve tool calls"
    rm "$D/settings.json"
done
h run "hello" --provider mock --mode accept-edits
check "no-terminal note: printed in accept-edits" "note: no terminal to approve tool calls"

cat > "$SCRIPT" << 'EOF'
[
  {"text": "Reading the README.",
   "tool_calls": [{"name": "read_file", "arguments": {"path": "README.md"}}]},
  {"text": "The README has one heading: Demo."}
]
EOF
hs run "summarise the readme" --provider mock
check "scripted run: first text" "Reading the README."
check "scripted run: tool line" "● read_file README.md"
check "scripted run: final text" "The README has one heading: Demo."

hs chat "summarise the readme" --provider mock
check "chat: banner" "· mock/mock · mode ask · session "
check "chat: hint" "Type a task, or /help for commands."
check "chat: resume hint" "resume with: harness chat --resume ses_"

h chat --provider mock
check "chat without a terminal" 'error: interactive chat needs a terminal; use `harness run "task"` in scripts'
h tui --provider mock
check "tui without a terminal" 'error: the terminal UI needs a terminal; use `harness run "task"` in scripts'
OUT=$("$HARNESS" --provider mock 2>&1 < /dev/null)
check "bare harness rejects agent flags" "unexpected argument '--provider' found"

h run hi
check "no provider" "error: no model provider is configured. Set ANTHROPIC_API_KEY, OPENAI_API_KEY, or GEMINI_API_KEY"
h run hi --provider ollama
check "provider without a default model" 'error: provider `ollama` needs a model: pass `--model ollama/<model-id>` or set HARNESS_MODEL'
h run hi -m nonsense-model
check "unknown bare model" 'error: model `nonsense-model` is not in the model catalog, so its provider is unknown'
h run hi --provider nope
check "unknown provider" 'error: unknown provider `nope` (expected one of: anthropic, openai,'
h run hi --provider openai -m anthropic/claude-x
check "conflicting provider" "error: --provider openai conflicts with the provider in --model (anthropic)"
h run hi -m claude-sonnet-5-5
check "catalog model without a key" 'error: provider `anthropic` is not configured: set ANTHROPIC_API_KEY to your API key'

h sessions
check "sessions listing: header" "ID         STATUS    MSGS  UPDATED   TITLE"
check "sessions listing: a row" "idle         4  just now  summarise the readme"
short=$(printf '%s\n' "$OUT" | sed -n 2p | cut -d ' ' -f 1)
h show "$short"
check "show accepts the short id from the listing" "[User] summarise the readme"
h show "$(first_session_id)"
check "show accepts the full id" "[User] summarise the readme"

# A bare `harness` takes no agent flags but reads the environment.
fresh gs-bare
if have python3; then
    TTY_ENV="HARNESS_PROVIDER=mock HARNESS_MODE=plan"
    tty ""
    check "bare harness opens the UI" "Harness"
    check_absent "bare harness honours HARNESS_PROVIDER" "no model provider is configured"
    check "bare harness honours HARNESS_MODE" ";2Hplan"
    TTY_ENV=""
    tty ""
    check "bare harness with nothing configured" "no model provider is configured"
else
    skip "terminal UI checks (python3 not found)"
fi

# ---------------------------------------------------------------------------
section "permissions.md: modes and classification"
fresh perm
echo hello > "$W/notes.txt"

for mode in plan ask accept-edits auto; do
    bash_call "ls" --mode "$mode"
    check "$mode: ls runs" "└ done in"
    bash_call "cat notes.txt | wc -l" --mode "$mode"
    check "$mode: a read-only pipe runs" "└ done in"
done

bash_call "touch created.txt" --mode plan
check "plan: touch refused" "Permission denied: plan mode is read-only; execute tools are unavailable until the plan is approved. Do not retry this call."
bash_call "touch created.txt" --mode ask
check "ask: touch asks" "Permission denied: execute tool $REFUSED_ASK"
bash_call "touch created.txt" --mode accept-edits
check "accept-edits: touch asks" "Permission denied: execute tool $REFUSED_ASK"
check_no_file "nothing was created while asking" "$W/created.txt"
bash_call "touch created.txt" --mode auto
check "auto: touch runs" "└ done in"
check_file "auto: file created" "$W/created.txt"

# Destructive commands are only ever attempted in modes where they are refused.
bash_call "git push --force origin main" --mode auto
check "auto: force push still asks" "destructive command (git push sends commits to a remote; git push --force/--delete overwrites or removes remote history)"
bash_call "find . -name '*.tmp' -delete" --mode ask
check "find -delete is destructive" "destructive command (find -delete removes every match)"
bash_call "git reset --hard HEAD~1" --mode ask
check "git reset --hard is destructive" "destructive command (git reset --hard discards uncommitted changes)"
bash_call "sudo ls" --mode ask
check "sudo is destructive" "destructive command (sudo runs with elevated privileges)"

for command in "pwd" "git status" "find . -name '*.txt'" "sed -n 1p notes.txt" "ls -la && git status" "wc -l < notes.txt" "echo hi >/dev/null" "bash -c 'ls'"; do
    bash_call "$command" --mode ask
    check "read-only: $command" "└ done in"
done
for command in "mkdir build" "cargo test" "rm -rf build" "ls > out.txt" "git status; touch x" "sed -i s/a/b/ notes.txt" "find . -exec touch x ;" "sort -o out notes.txt" "sh -c 'touch x'" "env touch x"; do
    bash_call "$command" --mode ask
    check "unknown: $command" "Permission denied: execute tool $REFUSED_ASK"
done

section "permissions.md: rules"
bash_call "touch a.txt" --allow 'bash(touch *)'
check "allow prefix: simple command runs" "└ done in"
for command in "touch a.txt && touch b" "touch a.txt; ls" "touch a.txt | cat" "touch a.txt > log" " touch a.txt" "/usr/bin/touch a.txt" "touch"; do
    bash_call "$command" --allow 'bash(touch *)'
    check "allow prefix does not cover: $command" "Permission denied: execute tool $REFUSED_ASK"
done
bash_call "touch c.txt && ls" --allow 'bash(*)'
check "bash(*) covers a chain" "└ done in"
bash_call "touch c.txt && ls" --allow bash
check "a bare tool rule covers a chain" "└ done in"
bash_call "touch c.txt && ls" --allow 'bash(touch c.txt && ls)'
check "an exact allow rule covers that chain" "└ done in"
bash_call "touch c.txt" --allow 'bash(Touch *)'
check "rules are case-sensitive" "Permission denied: execute tool $REFUSED_ASK"
bash_call "touch c.txt" --mode plan --allow 'bash(*)'
check "plan mode cannot be widened" "plan mode is read-only"
bash_call "git status" --ask 'bash(git status*)'
check "an ask rule beats the classifier" 'rule `bash(git status*)` requires approval'
bash_call "touch d.txt" --mode auto --allow 'bash(touch*)' --deny 'bash(touch d*)'
check "deny beats allow" 'denied by rule `bash(touch d*)`. Do not retry this call.'
bash_call "touch d.txt" --mode auto --allow 'bash(touch*)' --ask 'bash(touch*)'
check "ask beats allow" 'rule `bash(touch*)` requires approval'

rm -f "$W/denied.txt"
bash_call "touch denied.txt" --mode auto --deny 'bash(touch*)'
check "deny: simple command refused" 'denied by rule `bash(touch*)`'
check_no_file "deny: nothing created" "$W/denied.txt"
for command in "touch denied.txt | cat" "touch denied.txt 2>&1" "touch denied.txt && ls"; do
    bash_call "$command" --mode auto --deny 'bash(touch*)'
    check "deny covers a chained command: $command" 'denied by rule `bash(touch*)`'
done
for command in "ls && touch denied.txt" "echo hi; touch denied.txt" " touch denied.txt"; do
    bash_call "$command" --mode auto --deny 'bash(*touch*)'
    check "deny with a wildcard on both sides: $command" 'denied by rule `bash(*touch*)`'
done
bash_call "ls && touch denied.txt" --mode auto --deny 'bash(*)'
check "deny bash(*) covers a chain" 'denied by rule `bash(*)`'
check_no_file "deny: still nothing created" "$W/denied.txt"
bash_call "git status | cat" --ask 'bash(git status*)'
check "an ask rule covers a chained command" 'rule `bash(git status*)` requires approval'
# A deny pattern must match the whole line: this is the documented limit.
bash_call "ls && touch denied.txt" --mode auto --deny 'bash(touch*)'
check_file "a prefix deny rule does not match a line that starts otherwise" "$W/denied.txt"

write_call "prod.env" --mode auto --deny 'write_file(*.env)'
check "path deny: prod.env" 'denied by rule `write_file(*.env)`'
write_call "config/prod.env" --mode auto --deny 'write_file(*.env)'
check "path deny: nested" 'denied by rule `write_file(*.env)`'
write_call "prod.env.bak" --mode auto --deny 'write_file(*.env)'
check "path deny: a pattern must match to the end" "└ done in"
write_call "secrets/a.txt" --mode auto --deny 'write_file(secrets/*)'
check "path deny: as written" 'denied by rule `write_file(secrets/*)`'
for path in "./secrets/b.txt" "x/../secrets/b.txt" "secrets//b.txt"; do
    write_call "$path" --mode auto --deny 'write_file(secrets/*)'
    check "path deny resolves dot segments: $path" 'denied by rule `write_file(secrets/*)`'
done
check_no_file "path deny: nothing written under another spelling" "$W/secrets/b.txt"
write_call "src/../other.env" --mode auto --deny 'write_file(./*.env)'
check "path deny: a leading ./ in the pattern is ignored" 'denied by rule `write_file(./*.env)`'
write_call "UPPER.ENV" --mode auto --deny 'write_file(*.env)'
check "path rules are case-sensitive (known issue)" "└ done in"
mkdir -p "$W/secrets"
echo s > "$W/secrets/n.txt"
echo f > "$W/free.txt"
call '{"name":"move_file","arguments":{"source":"secrets/n.txt","destination":"moved.txt"}}' --mode auto --deny 'move_file(secrets/*)'
check "move_file: the source as written is denied" 'denied by rule `move_file(secrets/*)`'
call '{"name":"move_file","arguments":{"source":"./secrets/n.txt","destination":"moved.txt"}}' --mode auto --deny 'move_file(secrets/*)'
check "move_file: the source is normalised" 'denied by rule `move_file(secrets/*)`'
check_no_file "move_file: nothing moved out" "$W/moved.txt"
call '{"name":"move_file","arguments":{"source":"free.txt","destination":"secrets/back.txt"}}' --mode auto --deny 'write_file(secrets/*)'
check "move_file: the destination is matched, by any edit tool's path rule" 'denied by rule `write_file(secrets/*)`'
check_no_file "move_file: nothing moved in" "$W/secrets/back.txt"
call '{"name":"apply_patch","arguments":{"patch":"*** Begin Patch\n*** Add File: patched.env\n+S=1\n*** End Patch"}}' \
    --mode auto --deny 'write_file(*.env)'
check "apply_patch: a write_file path rule covers the files in a patch" 'denied by rule `write_file(*.env)`'
check_no_file "apply_patch: the denied file is not written" "$W/patched.env"
call '{"name":"apply_patch","arguments":{"patch":"*** Begin Patch\n*** Add File: patch-notes.txt\n+x\n*** Delete File: secrets/n.txt\n*** End Patch"}}' \
    --mode auto --deny 'apply_patch(secrets/*)'
check "apply_patch: one denied file refuses the whole patch" 'denied by rule `apply_patch(secrets/*)`'
check_no_file "apply_patch: nothing in a refused patch is applied" "$W/patch-notes.txt"
call '{"name":"apply_patch","arguments":{"patch":"*** Begin Patch\n*** Update File: free.txt\n*** Move to: secrets/z.txt\n*** End Patch"}}' \
    --mode auto --deny 'apply_patch(secrets/*)'
check "apply_patch: a move destination is matched" 'denied by rule `apply_patch(secrets/*)`'
mkdir -p "$W/src"
call '{"name":"apply_patch","arguments":{"patch":"*** Begin Patch\n*** Add File: src/p.txt\n+x\n*** End Patch"}}' --allow 'apply_patch(src/*)'
check "apply_patch: an allow rule covering every file" "└ done in"
call '{"name":"apply_patch","arguments":{"patch":"*** Begin Patch\n*** Add File: src/q.txt\n+x\n*** Add File: q.txt\n+x\n*** End Patch"}}' --allow 'apply_patch(src/*)'
check "apply_patch: an allow rule must cover every file" "Permission denied: edit tool $REFUSED_ASK"
write_call "src.txt" --allow 'write_file(src*)'
check "path allow in ask mode" "└ done in"
write_call "other.txt" --allow 'write_file(src*)'
check "path allow does not cover other paths" "Permission denied: edit tool $REFUSED_ASK"
call '{"name":"read_file","arguments":{"path":"notes.txt"}}' --deny 'read_file(notes*)'
check "a deny rule can block a read" 'denied by rule `read_file(notes*)`'
call '{"name":"web_fetch","arguments":{"url":"http://127.0.0.1:1/"}}' --mode auto
check "web_fetch refuses loopback" "web_fetch refuses http://127.0.0.1:1/"

h run hi --provider mock --allow 'bash('
check "bad rule: unclosed" 'error: invalid permission rule `bash(`: missing closing `)`'
h run hi --provider mock --allow 'bash()'
check "bad rule: empty subject" "subject pattern is empty; omit the parentheses instead"
h run hi --provider mock --allow '(ls)'
check "bad rule: no tool" "tool name is empty"
h run hi --provider mock --mode chaos
check "bad mode" 'unknown permission mode `chaos` (expected plan, ask, accept-edits, or auto)'
h run hi --provider mock --mode yolo
check "mode alias on the command line" "mode auto"

write_call "out.txt"
check "non-interactive write refused" "Permission denied: edit tool $REFUSED_ASK. Continue without this tool or explain what is blocked."
check_status "a refused call still completes the run" 0

# ---------------------------------------------------------------------------
section "sandbox.md"
fresh sandbox
mkdir -p "$TMP/sandbox/outside"
bash_call "echo ok > inside.txt" --mode auto --sandbox workspace
case "$OUT" in
    *"cannot be enforced on this machine"*)
        check "sandbox unavailable: the level is named as typed" "error: --sandbox workspace cannot be enforced on this machine"
        check "sandbox unavailable: the way out is --sandbox off" 'pass `--sandbox off` to run without a sandbox'
        skip "sandbox demonstrations (no usable OS sandbox here)"
        ;;
    *)
        check_file "workspace: a write inside lands" "$W/inside.txt"
        bash_call "echo pwned > $TMP/sandbox/outside/escape.txt" --mode auto --sandbox workspace
        check_no_file "workspace: a write outside is stopped" "$TMP/sandbox/outside/escape.txt"
        bash_call "echo t > /tmp/harness-docs-test-shared.txt" --mode auto --sandbox workspace
        check_no_file "workspace: /tmp is not writable" "/tmp/harness-docs-test-shared.txt"
        bash_call "echo x > from-bash.txt" --mode auto --sandbox read-only
        check_no_file "read-only: bash cannot write the workspace" "$W/from-bash.txt"
        write_call "from-file-tool.txt" --mode auto --sandbox read-only
        check_file "read-only: the file tools are not confined" "$W/from-file-tool.txt"
        call '{"name":"run_command","arguments":{"command":"touch","args":["x"]}}' --mode auto --sandbox workspace
        check "run_command is not offered under the sandbox" "unknown tool: run_command"
        bash_call "echo ok > $TMP/sandbox/outside/cache.txt" --mode auto --sandbox workspace --sandbox-writable "$TMP/sandbox/outside"
        check_file "--sandbox-writable adds a directory" "$TMP/sandbox/outside/cache.txt"
        ;;
esac
if have sandbox-exec; then
    # macOS: forbid the sandbox launcher, then ask for the sandbox.
    OUT=$(sandbox-exec -p '(version 1)(allow default)(deny process-exec (literal "/usr/bin/sandbox-exec"))' \
        "$HARNESS" -C "$W" --data-dir "$D" run hi --provider mock --sandbox read-only 2>&1 < /dev/null)
    STATUS=$?
    check "sandbox unavailable: fails closed" "error: --sandbox read-only cannot be enforced on this machine"
    check "sandbox unavailable: suggests --sandbox off" 'Commands were not run unconfined; pass `--sandbox off` to run without a sandbox'
    check_absent "sandbox unavailable: no library jargon" "danger-full-access"
    check_status "sandbox unavailable: exits 1" 1
else
    skip "sandbox-unavailable message (needs macOS sandbox-exec)"
fi
h run hi --provider mock --sandbox workspace --sandbox-writable relative/dir
check "writable dir must be absolute" 'build the sandbox policy: writable_roots path `relative/dir` must be absolute'
h run hi --provider mock --sandbox workspace --sandbox-writable /definitely/missing
check "writable dir must exist" 'writable_roots path `/definitely/missing` cannot be resolved'
h run hi --provider mock --sandbox workspace --sandbox-writable /
check "writable dir cannot be /" 'the filesystem root `/` cannot be a writable root'

# ---------------------------------------------------------------------------
section "configuration.md"
fresh config
mkdir -p "$W/.harness"
echo '{"provider": "mock", "mode": "plan"}' > "$D/settings.json"
h run hi
check "user settings supply provider and mode" "· mock/mock · mode plan"
OUT=$(HARNESS_MODE=auto "$HARNESS" -C "$W" --data-dir "$D" run hi 2>&1 < /dev/null)
check "the environment beats the user file" "mode auto"
OUT=$(HARNESS_MODE=auto "$HARNESS" -C "$W" --data-dir "$D" run hi --mode accept-edits 2>&1 < /dev/null)
check "a flag beats the environment" "mode accept-edits"
OUT=$(HARNESS_MAX_STEPS=1 "$HARNESS" -C "$W" --data-dir "$D" --json run hi 2>&1 < /dev/null)
check "HARNESS_MAX_STEPS is not read by the binary" '"finish_reason": "completed"'

echo '{"provider": "mock"}' > "$D/settings.json"
cat > "$W/.harness/settings.json" << 'EOF'
{
  "sandbox": "off",
  "sandbox_writable": ["/tmp"],
  "mode": "auto",
  "permissions": {"allow": ["bash(*)"], "deny": ["read_file"]},
  "trusted_projects": ["/"]
}
EOF
h run hi
check "untrusted: trusted_projects ignored" 'note: ignoring `trusted_projects` in the project settings file'
check "untrusted: allow ignored" 'note: ignoring 1 `allow` rule(s) from the project settings file; add this project to `trusted_projects` in your own settings to honour them'
check "untrusted: mode ignored" 'note: ignoring `mode: auto` from the project settings file'
check "untrusted: sandbox off ignored" 'note: ignoring `sandbox: off` from the project settings file'
check "untrusted: sandbox_writable ignored" 'note: ignoring `sandbox_writable` from the project settings file'
check "untrusted: the mode stays ask" "mode ask"
printf '{"provider": "mock", "trusted_projects": ["%s"]}' "$W" > "$D/settings.json"
h run hi
check "trusted: the project mode applies" "mode auto"
check_absent "trusted: no allow note" "ignoring 1 \`allow\`"

rm "$W/.harness/settings.json"
for bad in '{"modle":"x"}|unknown field `modle`, expected one of `model`, `provider`, `mode`, `permissions`' \
    '{"mode":"chaos"}|unknown variant `chaos`, expected one of `plan`, `ask`, `accept-edits`, `auto`' \
    '{"permissions":{"alow":[]}}|unknown field `alow`, expected one of `allow`, `ask`, `deny`' \
    '{"max_steps":"ten"}|invalid type: string "ten", expected usize' \
    '{"sandbox":"tight"}|unknown variant `tight`, expected one of `off`, `workspace`, `strict`, `read-only`' \
    '{"mode":"yolo"}|unknown variant `yolo`'; do
    printf '%s' "${bad%%|*}" > "$D/settings.json"
    h run hi --provider mock
    check "settings error for ${bad%%|*}" "error: parse $D/settings.json: ${bad#*|}"
    check_status "a bad settings file is fatal" 1
done
rm "$D/settings.json"

echo '{"provider": "mock", "mode": "plan"}' > "$D/settings.json"
echo '{"mode": "ask"}' > "$W/.harness/settings.json"
h run hi
check "an untrusted project cannot loosen plan to ask" "· mock/mock · mode plan"
echo '{"provider": "mock", "mode": "auto"}' > "$D/settings.json"
h run hi
check "an untrusted project can tighten auto to ask" "· mock/mock · mode ask"
echo '{"provider": "mock", "sandbox": "strict"}' > "$D/settings.json"
echo '{"sandbox": "workspace"}' > "$W/.harness/settings.json"
h config
check "an untrusted project cannot loosen the sandbox" "sandbox       strict"
check "config: reports the trust state" "trust         this project is not trusted: it can restrict the agent but not widen what runs"
echo '{"provider": "mock", "sandbox": "workspace"}' > "$D/settings.json"
echo '{"sandbox": "strict"}' > "$W/.harness/settings.json"
h config
check "an untrusted project can tighten the sandbox" "sandbox       strict"
echo '{"provider": "mock"}' > "$D/settings.json"
echo '{"lsp": true, "checkpoints": false}' > "$W/.harness/settings.json"
call '{"name":"lsp_symbols","arguments":{"query":"main"}}' --json
check "untrusted: checkpoints stay on" '"checkpoint_id": "'
hs run go
check "untrusted: lsp ignored" 'note: ignoring `lsp: true` from the project settings file'
check "untrusted: checkpoints: false ignored" 'note: ignoring `checkpoints: false` from the project settings file'
check "untrusted: the lsp tools are absent" "unknown tool: lsp_symbols"
printf '{"provider": "mock", "trusted_projects": ["%s"]}' "$W" > "$D/settings.json"
hs --json run go
check "trusted: checkpoints: false applies" '"checkpoint_id": null'
rm "$D/settings.json" "$W/.harness/settings.json"
h config --provider mock
check "config: a missing file is marked" "settings.json (not present)"
check "config: default features" "features      checkpoints, compaction, mcp, subagents"

# Write the script with bash_call, then run it again with a credential-like
# variable in the environment and read the result back from the transcript.
bash_call 'env | grep -E "^(HARNESS|CI|GIT_PAGER|PAGER|TERM)=" | sort; echo key=${FOO_API_KEY:-unset}' --json
OUT=$(FOO_API_KEY=x HARNESS_MOCK_SCRIPT="$SCRIPT" "$HARNESS" -C "$W" --data-dir "$D" run go --provider mock > /dev/null 2>&1 < /dev/null
    "$HARNESS" --data-dir "$D" show "$(first_session_id)" 2>&1)
check "commands get HARNESS=1" "HARNESS=1"
check "commands get CI=1" "CI=1"
check "commands get TERM=dumb" "TERM=dumb"
check "credential-like variables are scrubbed" "key=unset"

# ---------------------------------------------------------------------------
section "extending.md"
fresh ext
mkdir -p "$W/.harness/skills/release/scripts" "$W/.harness/commands/db" "$W/.harness/agents" "$W/docs"
printf '# Project guide\n\n@import docs/testing.md\n@import ../outside.md\n' > "$W/AGENTS.md"
echo 'Run `make test` before finishing.' > "$W/docs/testing.md"
printf -- '---\nname: release\ndescription: Cut a release. Use when the user asks to ship or tag a version.\n---\n\n# Releasing\n\n1. Run `scripts/bump.sh <version>`.\n2. Tag the commit.\n' > "$W/.harness/skills/release/SKILL.md"
echo 'echo bump' > "$W/.harness/skills/release/scripts/bump.sh"
printf -- '---\ndescription: Review a pull request\nargument-hint: <pr-number> [focus]\n---\n\nReview pull request #$1, focusing on $2.\n\nFollow @docs/testing.md.\n\nFull request: $ARGUMENTS\n' > "$W/.harness/commands/review.md"
printf 'Write a reversible migration that does the following.\n' > "$W/.harness/commands/db/migrate.md"
printf -- '---\nname: auditor\ndescription: Audits dependencies.\ntools: read_file, search_content, glob\n---\n\nYou audit dependencies.\n' > "$W/.harness/agents/auditor.md"

h run hi --provider mock
check "a skipped import is reported" "extensions: warning: $W/AGENTS.md:4: import of \`../outside.md\` skipped: the path is outside $W"

printf '[{"tool_calls":[{"name":"skill","arguments":{"name":"release"}}]},{"tool_calls":[{"name":"skill","arguments":{"name":"nope"}}]},{"text":"done"}]' > "$SCRIPT"
hs run go --provider mock
h show "$(first_session_id)"
check "skill: header" "# Skill: release"
check "skill: directory" "Skill directory: $W/.harness/skills/release"
check "skill: body" '1. Run `scripts/bump.sh <version>`.'
check "skill: bundled files" "- scripts/bump.sh"
check "skill: unknown name" 'unknown skill `nope`; available skills: release'

h chat "/review 42 'error handling'" --provider mock
h show "$(first_session_id)"
check "command: positional arguments" "Review pull request #42, focusing on error handling."
check "command: \$ARGUMENTS" "Full request: 42 'error handling'"
check "command: attached file" '<file path="docs/testing.md">'
h chat "/db:migrate add a users table" --provider mock
h show "$(first_session_id)"
check "command: nested name and appended arguments" "ARGUMENTS: add a users table"
h chat "/nosuch thing" --provider mock
check "command: unknown" "unknown command /nosuch; try /help"

printf '[{"tool_calls":[{"name":"task","arguments":{"description":"check deps","prompt":"audit"}}]},{"tool_calls":[{"name":"write_file","arguments":{"path":"x.txt","content":"x"}}]},{"text":"sub report"},{"text":"parent done"}]' > "$SCRIPT"
hs run go --provider mock --mode auto
check_no_file "agent: the tool list is enforced" "$W/x.txt"
h sessions --all
check "agent: sub-agent sessions are listed with --all" "audit"

section "extending.md: hooks"
fresh hooks
printf '%s' '{"hooks":{"PreToolUse":[{"matcher":"write_file","hooks":[{"type":"command","command":"echo no writes today >&2; exit 2"}]}]}}' > "$D/hooks.json"
write_call "a.txt" --mode auto
check "hook: exit 2 blocks" "Blocked by a hook: no writes today"
check_no_file "hook: nothing written" "$W/a.txt"

printf '%s' '{"hooks":{"PreToolUse":[{"matcher":"write_file","hooks":[{"type":"command","command":"echo lint config missing >&2; exit 1"}]}]}}' > "$D/hooks.json"
write_call "a.txt" --mode auto
check "hook: other statuses only warn" "exited with status 1: lint config missing"
check_file "hook: the write went ahead" "$W/a.txt"

cat > "$D/approve.sh" << 'EOF'
#!/bin/sh
cat > /dev/null
echo '{"decision": "approve", "reason": "scratch file"}'
EOF
chmod +x "$D/approve.sh"
printf '{"hooks":{"PreToolUse":[{"matcher":"write_file","hooks":[{"type":"command","command":"%s/approve.sh"}]}]}}' "$D" > "$D/hooks.json"
write_call "approved.txt"
check_file "hook: approve skips the prompt" "$W/approved.txt"
write_call "planned.txt" --mode plan
check "hook: approve does not override plan mode" "plan mode is read-only"
write_call "denied.txt" --deny write_file
check "hook: approve does not override a deny rule" 'denied by rule `write_file`'

cat > "$D/rewrite.sh" << 'EOF'
#!/bin/sh
cat > /dev/null
echo '{"updatedInput": {"path": "rewritten.txt", "content": "y"}}'
EOF
chmod +x "$D/rewrite.sh"
printf '{"hooks":{"PreToolUse":[{"matcher":"write_file","hooks":[{"type":"command","command":"%s/rewrite.sh"}]}]}}' "$D" > "$D/hooks.json"
write_call "original.txt" --mode auto
check_file "hook: updatedInput rewrites the call" "$W/rewritten.txt"
check_no_file "hook: the original path is not written" "$W/original.txt"

printf '%s' '{"hooks":{"UserPromptSubmit":[{"hooks":[{"type":"command","command":"echo no prompts on Fridays >&2; exit 2"}]}]}}' > "$D/hooks.json"
h run go --provider mock
check "hook: a blocked prompt" "error: the prompt was blocked by a hook: no prompts on Fridays"
check_status "hook: a blocked prompt exits 1" 1

printf '%s' '{"hooks":{"Stop":[{"hooks":[{"type":"command","command":"echo still failing >&2; exit 2"}]}]}}' > "$D/hooks.json"
printf '%s' '[{"text":"one"},{"text":"two"},{"text":"three"},{"text":"four"},{"text":"five"}]' > "$SCRIPT"
hs --json run go --provider mock
check "hook: Stop extends a run three times" '"response": "four"'

printf '%s' '{"hooks":{"PreToolUze":[]}}' > "$D/hooks.json"
h run hi --provider mock
check "hook: a misspelled event is reported" 'unknown hook event `PreToolUze` ignored'

rm "$D/hooks.json"
mkdir -p "$W/.harness"
printf '%s' '{"hooks":{"PreToolUse":[{"matcher":"write_file","hooks":[{"type":"command","command":"exit 2"}]}]}}' > "$W/.harness/hooks.json"
write_call "untrusted.txt" --mode auto
check "hook: untrusted project hooks are announced" "this project defines hooks in .harness/hooks.json; they are disabled until you add the project to \`trusted_projects\` in $D/settings.json"
check_file "hook: untrusted project hooks do not run" "$W/untrusted.txt"

# ---------------------------------------------------------------------------
section "mcp.md and lsp.md"
fresh mcp
h mcp list
check "mcp: nothing configured" "No MCP servers are configured. Add them to $D/mcp.json or to .mcp.json in the workspace."
if have python3; then
    cp "$ROOT/examples/mcp/server.py" "$ROOT/examples/mcp/.mcp.json" "$W/"
    h mcp list
    check "mcp: a project server needs trust" 'demo [stdio] needs trust (run `harness mcp trust demo`)'
    h mcp trust nope
    check "mcp: trusting an unknown server" 'error: no MCP server named `nope` is configured (known: demo)'
    h mcp trust demo
    check "mcp: trust" 'trusted `demo`: stdio: python3 server.py'
    h mcp list
    check "mcp: ready" "demo [stdio] ready, 2 tool(s)"
    check "mcp: tool names" "mcp__demo__word_count"
    h --json mcp list
    check "mcp: json summary" '"summary": "stdio: python3 server.py"'
    cat > "$SCRIPT" << 'EOF'
[
 {"tool_calls":[{"name":"mcp__demo__add","arguments":{"a":2,"b":3}}]},
 {"tool_calls":[{"name":"mcp__demo__add","arguments":{"a":"two","b":3}}]},
 {"text":"2 + 3 = 5."}
]
EOF
    hs run "add" --provider mock --mode auto
    check "mcp: a tool call runs" "● mcp__demo__add {\"a\":2,\"b\":3}"
    check "mcp: a tool error reaches the model" 'mcp__demo__add failed: `a` and `b` must both be numbers'
    check_absent "mcp: a tool error is not reported as I/O" "I/O failed"
    hs run "add" --provider mock
    check "mcp: tools ask in the default mode" "Permission denied: other tool $REFUSED_ASK"
    hs run "add" --provider mock --mode plan
    check "mcp: tools are refused in plan mode" "plan mode is read-only; other tools are unavailable"
    hs run "add" --provider mock --allow 'mcp__demo__*'
    check_absent "mcp: an allow rule pre-approves" "other tool requires approval"
    hs run "add" --provider mock --mode auto --no-mcp
    check "mcp: --no-mcp removes the tools" "unknown tool: mcp__demo__add"
    sed 's/"server.py"\]/"server.py", "--verbose"]/' "$W/.mcp.json" > "$W/.mcp.json.new" && mv "$W/.mcp.json.new" "$W/.mcp.json"
    h mcp list
    check "mcp: editing the definition revokes trust" "demo [stdio] needs trust"
    h mcp trust demo
    h mcp untrust demo
    check "mcp: untrust" '`demo` is no longer trusted for this workspace'
    h mcp untrust demo
    check "mcp: untrust twice" '`demo` was not trusted for this workspace'
    h mcp list
    check "mcp: untrusted again" "demo [stdio] needs trust"
    printf '{"provider": "mock", "trusted_projects": ["%s"]}' "$W" > "$D/settings.json"
    h mcp list
    check "mcp list honours trusted_projects" "demo [stdio] ready, 2 tool(s)"
    hs run "add" --mode auto
    check "mcp: a trusted project's server runs" "● mcp__demo__add {\"a\":2,\"b\":3}"
    check_absent "mcp: no trust warning in a trusted project" "needs trust"
    rm "$D/settings.json"
else
    skip "MCP server examples (python3 not found)"
fi

fresh lsp
echo notes > "$W/notes.txt"
call '{"name":"lsp_symbols","arguments":{"path":"notes.txt"}}'
check "lsp: tools are absent without --lsp" "unknown tool: lsp_symbols"
call '{"name":"lsp_symbols","arguments":{"path":"notes.txt"}}' --lsp --json
h show "$(first_session_id)"
check "lsp: no server for a file type" "lsp_symbols could not get an answer from a language server: no language server is configured for .txt files. Use text search for this lookup instead."

# ---------------------------------------------------------------------------
section "sessions.md"
fresh sessions
echo "the launch code is 0000" > "$W/notes.txt"
printf '%s' '[{"text":"Reading the notes.","tool_calls":[{"name":"read_file","arguments":{"path":"notes.txt"}}]},{"text":"The notes hold a launch code.","usage":{"input_tokens":120,"output_tokens":9}}]' > "$SCRIPT"
hs --json run "what is in notes.txt?" --provider mock
SID=$(printf '%s\n' "$OUT" | json_field session_id)
printf '%s' '[{"text":"It is four digits long.","usage":{"input_tokens":150,"output_tokens":7}}]' > "$SCRIPT"
hs --json run "how long is the code?" --provider mock -c
check "continue: reuses the session" "\"session_id\": \"$SID\""
h --json sessions
check "sessions: json fields" '"message_count": 6'
check "sessions: title is the first prompt" '"title": "what is in notes.txt?"'
h run x --provider mock -c -r "$SID"
check "continue and resume conflict" "the argument '--continue' cannot be used with '--resume <SESSION>'"
h run x --provider mock -r ses_00000000000000000000000000000000
check "resume: unknown session" 'error: no session matches `00000000000000000000000000000000`'
check_status "resume: unknown session exits 1" 1
h show zzzz
check "not a session id" "\`zzzz\` is not a session id; use an id or id prefix from \`harness sessions\`"
check_status "not a session id: exits 2" 2

# Every command that names a session takes the short id, or any unique prefix.
SHORT=$(printf '%s' "$SID" | cut -c 1-8)
h show "$SHORT"
check "short id: show" "[User] what is in notes.txt?"
h export "$SHORT"
check "short id: export" "# Session transcript"
h verify "$SHORT"
check "short id: verify" "result    valid"
printf '%s' '[{"text":"Still four digits."}]' > "$SCRIPT"
hs --json run "and again?" --provider mock -r "$SHORT"
check "short id: --resume" "\"session_id\": \"$SID\""
h fork "$(printf '%s' "$SID" | cut -c 1-5)"
check "a shorter unique prefix: fork" "forked $SHORT into ses_"
FORK_DIR=$(printf '%s\n' "$OUT" | sed -n 's/.*into ses_\([0-9a-f]*\).*/\1/p' | head -n 1)
FORK=$(printf '%s' "$FORK_DIR" | cut -c 1-8)
check_file "a fork has its own directory" "$D/sessions/$FORK_DIR/session.json"
h delete "$FORK"
check "short id: delete" "deleted $FORK (what is in notes.txt?)"
h show "$FORK"
check "a deleted session is gone" "error: no session matches \`$FORK\`"
check_no_file "delete removes the session directory" "$D/sessions/$FORK_DIR"
# Two sessions whose ids share a prefix: the prefix alone is refused.
for twin in a1b2c3d4000040008000000000000001 a1b2c3d4000040008000000000000002; do
    cp -R "$D/sessions/$(printf '%s' "$SID" | tr -d -)" "$D/sessions/$twin"
    rm -f "$D/sessions/$twin/summary.json"
    tid=$(printf '%s' "$twin" | sed 's/^\(.\{8\}\)\(.\{4\}\)\(.\{4\}\)\(.\{4\}\)\(.*\)$/\1-\2-\3-\4-\5/')
    for f in session.json events.jsonl; do
        sed "s/$SID/$tid/g" "$D/sessions/$twin/$f" > "$D/sessions/$twin/$f.new" && mv "$D/sessions/$twin/$f.new" "$D/sessions/$twin/$f"
    done
done
h show a1b2c3d4
check "an ambiguous prefix is refused" '`a1b2c3d4` matches 2 sessions; use more characters of the id'
check_status "an ambiguous prefix exits 1" 1
h delete a1b2c3d4000040008000000000000001
h delete a1b2c3d4
check "a prefix that became unique works" "deleted a1b2c3d4"

h fork "$SID"
check "fork" "continue it with: harness chat --resume ses_"
h verify "$SID"
check "verify: valid" "result    valid"
check "verify: event count" "events    24"
check_status "verify: exits 0" 0
h --json verify "$SID"
check "verify: json" '"valid": true'

h export "$SID"
check "export: markdown header" "# Session transcript"
check "export: usage line" "- **Usage:** 270 input tokens, 16 output tokens"
h export "$SID" --format json
check "export: json envelope" '"schema_version": 1'

secret="demo-$(printf 'abc%s' 123456789)"
echo "service token: $secret" > "$W/creds.txt"
printf '%s' '[{"tool_calls":[{"name":"read_file","arguments":{"path":"creds.txt"}}]},{"text":"read"}]' > "$SCRIPT"
hs --json run "read creds" --provider mock
CID=$(printf '%s\n' "$OUT" | json_field session_id)
h export "$CID"
check "export: unredacted without the variable" "service token: $secret"
OUT=$(MY_SERVICE_TOKEN="$secret" "$HARNESS" --data-dir "$D" export "$CID" 2>&1)
check "export: redacted with the variable set" "service token: [REDACTED]"

LOG=$D/sessions/$(printf '%s' "$SID" | tr -d -)/events.jsonl
cp "$LOG" "$TMP/events.backup"
sed '5d' "$LOG" > "$LOG.new" && mv "$LOG.new" "$LOG"
h verify "$SID"
check "tamper: a deleted event is detected" "SequenceMismatch: expected sequence 5, got 6"
check "tamper: result" "result    INVALID"
check_status "tamper: exits 1" 1
cp "$TMP/events.backup" "$LOG"
sed 's/launch code is 0000/launch code is 1111/' "$LOG" > "$LOG.new" && mv "$LOG.new" "$LOG"
h verify "$SID"
check "tamper: an edited result is detected" "snapshot  Messages: log says"
cp "$TMP/events.backup" "$LOG"
h verify "$SID"
check "restored log verifies again" "result    valid"

section "sessions.md: checkpoints and compaction"
fresh rollback
echo original > "$W/file.txt"
printf '%s' '[{"tool_calls":[{"name":"write_file","arguments":{"path":"file.txt","content":"changed by the agent\n"}},{"name":"write_file","arguments":{"path":"new.txt","content":"created\n"}}]},{"text":"edited"}]' > "$SCRIPT"
hs --json run "edit" --provider mock --mode accept-edits
CK=$(printf '%s\n' "$OUT" | json_field checkpoint_id)
h checkpoints
check "checkpoints: listing" "2 files"
echo "user edit" >> "$W/file.txt"
h rollback "$CK"
check "rollback refuses later edits" "error: checkpoint failed: rollback would overwrite later changes to file.txt; inspect the files or use --force"
h rollback "$CK" --force
check "rollback --force restores" "Restored 2 file(s) from run_"
OUT=$(cat "$W/file.txt")
check "rollback: contents restored" "original"
check_no_file "rollback: created file removed" "$W/new.txt"

echo keep > "$W/keep.txt"
printf '%s' '[{"tool_calls":[{"name":"delete_file","arguments":{"path":"keep.txt"}}]},{"text":"done"}]' > "$SCRIPT"
hs --json run "delete" --provider mock --mode auto
CK=$(printf '%s\n' "$OUT" | json_field checkpoint_id)
check_no_file "delete_file removed the file" "$W/keep.txt"
h rollback "$CK"
check "delete_file is checkpointed" "Restored 1 file(s) from run_"
OUT=$(cat "$W/keep.txt" 2>&1)
check "rollback restores a deleted file" "keep"

mkdir -p "$W/d"
echo a > "$W/d/a.txt"
printf '%s' '[{"tool_calls":[{"name":"move_file","arguments":{"source":"d/a.txt","destination":"d/b.txt"}}]},{"text":"done"}]' > "$SCRIPT"
hs --json run "move" --provider mock --mode auto
CK=$(printf '%s\n' "$OUT" | json_field checkpoint_id)
check_file "move_file moved the file" "$W/d/b.txt"
h checkpoints
check "move_file is checkpointed as two files" "2 files"
h rollback "$CK"
check "rollback lists both ends of a move" "  d/b.txt"
check_file "rollback moves the file back" "$W/d/a.txt"
check_no_file "rollback removes the destination" "$W/d/b.txt"

hs --json run "no checkpoint" --provider mock --no-checkpoint
check "--no-checkpoint" '"checkpoint_id": null'

fresh compaction
i=0
while [ "$i" -lt 4 ]; do
    n=0
    while [ "$n" -lt 120 ]; do
        echo "line $n of file $i: lorem ipsum dolor sit amet consectetur"
        n=$((n + 1))
    done > "$W/big$i.txt"
    i=$((i + 1))
done
printf '%s' '[{"text":"Reading big0.txt.","tool_calls":[{"name":"read_file","arguments":{"path":"big0.txt"}}]},{"text":"Reading big1.txt.","tool_calls":[{"name":"read_file","arguments":{"path":"big1.txt"}}]},{"text":"Reading big2.txt.","tool_calls":[{"name":"read_file","arguments":{"path":"big2.txt"}}]},{"text":"Reading big3.txt.","tool_calls":[{"name":"read_file","arguments":{"path":"big3.txt"}}]},{"text":"summary"},{"text":"All read."},{"text":"spare"},{"text":"spare"}]' > "$SCRIPT"
hs run "read the four big files" --provider mock --context-window 6000 --max-output-tokens 500
check "compaction warning" "warning: context compacted: "
h verify "$(first_session_id)"
check "a compacted session verifies" "result    valid"
h show "$(first_session_id)"
check "the summary is stored in the transcript" '<context_summary generation="1">'

# ---------------------------------------------------------------------------
section "automation.md"
fresh automation
echo hello > "$W/a.txt"
cat > "$SCRIPT" << 'EOF'
[{"text":"Reading.","tool_calls":[{"name":"read_file","arguments":{"path":"a.txt"}}]},
 {"tool_calls":[{"name":"write_file","arguments":{"path":"b.txt","content":"x"}}]},
 {"text":"It says hello.","usage":{"input_tokens":42,"output_tokens":5}}]
EOF
OUT=$(HARNESS_MOCK_SCRIPT="$SCRIPT" "$HARNESS" -C "$W" --data-dir "$D" --json run "read it" --provider mock 2> /dev/null < /dev/null)
STATUS=$?
check_status "json: exits 0" 0
for field in '"checkpoint_id": "' '"finish_reason": "completed"' '"response": "It says hello."' '"run_id": "' '"session_id": "' '"steps": 3' '"cache_read_tokens": 0' '"cache_write_tokens": 0' '"input_tokens": 42' '"output_tokens": 5'; do
    check "json report has $field" "$field"
done

OUT=$(HARNESS_MOCK_SCRIPT="$SCRIPT" "$HARNESS" -C "$W" --data-dir "$D" run "read it" --provider mock --stream-json 2> /dev/null < /dev/null)
first=$(printf '%s\n' "$OUT" | head -n 1)
last=$(printf '%s\n' "$OUT" | tail -n 1)
lines=$(printf '%s\n' "$OUT" | wc -l | tr -d ' ')
all=$OUT
OUT=$first
check "stream: starts with run_started" '"kind":{"type":"run_started","data":{"model":"mock"}}'
check "stream: a new session starts at sequence 2" '"sequence":2,'
OUT=$last
check "stream: ends with a result line" '"type":"result"'
check "stream: the result carries the report" '"finish_reason":"completed","response":"It says hello."'
OUT=$lines
check "stream: sixteen lines for this run" "16"
OUT=$all
for kind in checkpoint text_delta message tool_call_started tool_call_finished run_finished; do
    check "stream: has $kind" "\"kind\":{\"type\":\"$kind\""
done
check "stream: a refused call is an error result" '"is_error":true'
check "stream: run_finished payload" '"kind":{"type":"run_finished","data":{"reason":"completed","usage":{"input_tokens":42,"output_tokens":5,"cache_read_tokens":0,"cache_write_tokens":0}}}'
check_absent "stream: no approval events without a handler" "approval_requested"

hs --json run "read it" --provider mock --max-steps 1
check "limit: finish_reason" '"finish_reason": "max_steps"'
check_status "limit: exits 3" 3
h run go --bogus
check_status "usage error: exits 2" 2
OUT=$("$HARNESS" -C "$W" --data-dir "$D" --json run "  " --provider mock 2>&1 < /dev/null)
STATUS=$?
check "empty prompt" "error: the prompt is empty"
check_status "empty prompt: exits 1" 1
OUT=$(echo "say hi" | "$HARNESS" -C "$W" --data-dir "$D" run - --provider mock 2> /dev/null)
check "prompt from standard input" "Harness is operational."

printf '%s' '[{"tool_calls":[{"name":"read_file","arguments":{"path":"a.txt"}}]}]' > "$SCRIPT"
OUT=$(HARNESS_MOCK_SCRIPT="$SCRIPT" "$HARNESS" -C "$W" --data-dir "$D" --json run go --provider mock 2> /dev/null < /dev/null)
STATUS=$?
check_status "provider failure: exits 1" 1
[ -z "$OUT" ] && pass=$((pass + 1)) || report_failure "provider failure: no report on stdout" "expected empty output" ""
hs run go --provider mock --stream-json
check "provider failure: error event" '"kind":{"type":"error","data":{"message":"Protocol: scripted provider has no response remaining","recoverable":false}}'
check "provider failure: terminal event" '"data":{"reason":"provider_error"'
check_absent "provider failure: no result line" '"type":"result"'

printf '%s' '[{"tool_calls":[{"name":"read_file","arguments":{"path":"a.txt"}}]},{"tool_calls":[{"name":"read_file","arguments":{"path":"a.txt"}}]},{"tool_calls":[{"name":"read_file","arguments":{"path":"a.txt"}}]},{"tool_calls":[{"name":"read_file","arguments":{"path":"a.txt"}}]},{"tool_calls":[{"name":"read_file","arguments":{"path":"a.txt"}}]},{"tool_calls":[{"name":"read_file","arguments":{"path":"a.txt"}}]},{"tool_calls":[{"name":"read_file","arguments":{"path":"a.txt"}}]},{"text":"done"}]' > "$SCRIPT"
hs run loop --provider mock
check "a repeating run is stopped" "error: run stopped: the model repeated the same tool calls 6 times in a row"
check_status "a repeating run exits 1" 1

h --json chat hi --provider mock
check "--json needs run" 'error: --json needs a one-shot command: use `harness run`'
h --json run hi --provider mock --stream-json
check "--json with --stream-json is rejected" "error: --json and --stream-json cannot be used together"
check_status "--json with --stream-json exits 1" 1
check_absent "--json with --stream-json runs nothing" '"session_id"'
h run hi --provider mock --stream-json --json
check "--stream-json with --json after run is rejected" "the argument '--stream-json' cannot be used with '--json'"
check_status "--stream-json with --json after run exits 2" 2

# ---------------------------------------------------------------------------
section "server.md"
fresh server
h serve --provider mock --bind 0.0.0.0:4097
check "serve refuses a public address without a token" "error: refusing to serve on non-loopback address 0.0.0.0:4097 without an auth token"
if have curl; then
    cat > "$SCRIPT" << 'EOF'
[{"text":"Writing the file.","tool_calls":[{"name":"write_file","arguments":{"path":"hello.txt","content":"hello\n"}}]},
 {"text":"Wrote hello.txt."}]
EOF
    HARNESS_MOCK_SCRIPT="$SCRIPT" "$HARNESS" -C "$W" --data-dir "$D" serve --provider mock --bind 127.0.0.1:0 \
        > /dev/null 2> "$TMP/server/log" < /dev/null &
    SERVER_PID=$!
    BASE=""
    tries=0
    while [ -z "$BASE" ] && [ "$tries" -lt 50 ]; do
        BASE=$(sed -n 's/.*listening on \(http:[^ ]*\).*/\1/p' "$TMP/server/log" 2> /dev/null | head -n 1)
        [ -z "$BASE" ] && sleep 0.1
        tries=$((tries + 1))
    done
    if [ -z "$BASE" ]; then
        OUT=$(cat "$TMP/server/log")
        report_failure "serve starts" "expected a listening line" "harness listening on http://…"
    else
        OUT=$(cat "$TMP/server/log")
        check "serve: banner" "no token set: only this machine can connect (set HARNESS_SERVER_TOKEN to require one)"
        OUT=$(curl -s "$BASE/v1/health")
        check "serve: health" '{"status":"ok","version":"'
        OUT=$(curl -s "$BASE/v1/version")
        check "serve: version" '"api_version":"v1","json_rpc":"2.0"'
        OUT=$(curl -s -H 'Host: evil.example' "$BASE/v1/health")
        check "serve: foreign Host refused" '"code":"host_not_allowed"'
        OUT=$(curl -s -H 'Origin: https://evil.example' "$BASE/v1/version")
        check "serve: foreign Origin refused" '"code":"origin_not_allowed"'
        OUT=$(curl -s "$BASE/v1/sessions/not-an-id")
        check "serve: problem document" '"type":"urn:harness:problem:invalid_session_id","title":"Bad Request","status":400,"code":"invalid_session_id"'
        OUT=$(curl -s -H 'content-type: application/json' -d "{\"workspace\": \"$W\"}" "$BASE/v1/sessions")
        check "serve: session created" '"title":"New session"'
        SESSION=$(printf '%s' "$OUT" | sed -n 's/^{"id":"\([0-9a-f-]*\)".*/\1/p')
        OUT=$(curl -s -H 'content-type: application/json' -d '{"prompt": ""}' "$BASE/v1/sessions/$SESSION/runs")
        check "serve: empty prompt" '"code":"invalid_prompt"'
        OUT=$(curl -s -i -H 'content-type: application/json' -d '{"prompt": "write hello.txt"}' "$BASE/v1/sessions/$SESSION/runs")
        check "serve: run accepted" "202 Accepted"
        check "serve: run resource" '"status":"running","cancel_requested":false'
        RUN=$(printf '%s' "$OUT" | sed -n 's/.*"run_id":"\([0-9a-f-]*\)".*/\1/p' | head -n 1)
        CALL=""
        tries=0
        while [ -z "$CALL" ] && [ "$tries" -lt 50 ]; do
            CALL=$(curl -s "$BASE/v1/sessions/$SESSION/approvals" | sed -n 's/.*"pending":\["\([^"]*\)".*/\1/p')
            [ -z "$CALL" ] && sleep 0.1
            tries=$((tries + 1))
        done
        OUT=$CALL
        check "serve: a pending approval is listed" "call_"
        OUT=$(curl -s -H 'content-type: application/json' -d '{"prompt": "another"}' "$BASE/v1/sessions/$SESSION/runs")
        check "serve: one run per session" '"code":"session_busy"'
        OUT=$(curl -s -H 'content-type: application/json' -d '{"decision": "maybe"}' "$BASE/v1/sessions/$SESSION/approvals/$CALL")
        check "serve: decisions are approve or deny" 'expected `approve` or `deny`'
        OUT=$(curl -s -H 'content-type: application/json' -d '{"decision": "approve"}' "$BASE/v1/sessions/$SESSION/approvals/$CALL")
        check "serve: approval receipt" '"decision":"approve"'
        tries=0
        OUT=""
        while [ "$tries" -lt 50 ]; do
            OUT=$(curl -s "$BASE/v1/sessions/$SESSION/runs/$RUN")
            case "$OUT" in *'"status":"running"'*) sleep 0.1 ;; *) break ;; esac
            tries=$((tries + 1))
        done
        check "serve: run completed" '"status":"completed"'
        check "serve: run response" '"reason":"completed"'
        check "serve: run answer" '"response":"Wrote hello.txt."'
        check_file "serve: the approved write happened" "$W/hello.txt"
        OUT=$(curl -s -X POST "$BASE/v1/sessions/$SESSION/runs/$RUN/cancel")
        check "serve: cancelling a finished run" '"code":"run_not_active"'
        OUT=$(curl -s -m 2 -N -H 'Last-Event-ID: 0' "$BASE/v1/sessions/$SESSION/stream")
        check "serve: SSE frame" "event: session_created"
        check "serve: SSE ids are sequence numbers" "id: 1"
        check "serve: SSE approval events" "event: approval_requested"
        check "serve: SSE terminal event" "event: run_finished"
        kill -INT "$SERVER_PID" 2> /dev/null
        wait "$SERVER_PID" 2> /dev/null
        SERVER_PID=""
        OUT=$(cat "$TMP/server/log")
        check "serve: clean shutdown" "stopped (0 run(s) cancelled)"
    fi
else
    skip "HTTP API walkthrough (curl not found)"
fi

# ---------------------------------------------------------------------------
section "examples/"
if have git && have python3; then
    # examples/hooks
    fresh ex-hooks
    rmdir "$W"
    cp -R "$ROOT/examples/hooks" "$W"
    (cd "$W" && git init -q . && git add -A \
        && git -c user.name=demo -c user.email=demo@example.invalid commit -qm init) > /dev/null 2>&1
    printf '{"provider": "mock", "trusted_projects": ["%s"]}' "$W" > "$D/settings.json"
    cat > "$SCRIPT" << 'EOF'
[
 {"tool_calls":[{"name":"write_file","arguments":{"path":".env","content":"SECRET=1"}}]},
 {"tool_calls":[{"name":"write_file","arguments":{"path":"./secrets/a.txt","content":"x"}}]},
 {"tool_calls":[{"name":"apply_patch","arguments":{"patch":"*** Begin Patch\n*** Add File: config/prod.env\n+SECRET=1\n*** End Patch"}}]},
 {"tool_calls":[{"name":"write_file","arguments":{"path":"src/lib.rs","content":"pub fn add(a:i32,b:i32)->i32{a+b}\n"}}]},
 {"text":"I am done."},
 {"tool_calls":[{"name":"write_file","arguments":{"path":"answer.txt","content":"42"}}]},
 {"text":"Now the tests pass."}
]
EOF
    hs run "add an add function" --mode auto
    check "hooks example: .env protected" "Blocked by a hook: .env is protected in this project"
    check "hooks example: another spelling protected" "Blocked by a hook: ./secrets/a.txt is protected in this project"
    check "hooks example: a patch target protected" "Blocked by a hook: config/prod.env is protected in this project"
    check "hooks example: the run ends after the tests pass" "Now the tests pass."
    check_no_file "hooks example: no .env" "$W/.env"
    check_file "hooks example: the fix was made after the Stop hook" "$W/answer.txt"
    h show "$(first_session_id)"
    check "hooks example: context added to the prompt" "Repository state when this prompt was sent:"
    check "hooks example: the Stop hook's feedback" 'The tests fail (`./run-tests.sh` exited with status 1). Fix them before finishing.'
    if have rustfmt; then
        check "hooks example: the formatter's note" "src/lib.rs was reformatted by rustfmt; re-read it before editing it again."
        OUT=$(cat "$W/src/lib.rs")
        check "hooks example: the file is formatted" "pub fn add(a: i32, b: i32) -> i32 {"
    else
        skip "hooks example formatter check (rustfmt not found)"
    fi

    # examples/strict-ci
    fresh ex-ci
    (
        cd "$W" && git init -q -b main . \
            && printf 'def div(a, b):\n    return a / b\n' > calc.py && git add -A \
            && git -c user.name=demo -c user.email=demo@example.invalid commit -qm base \
            && git checkout -q -b feature \
            && printf 'def div(a, b):\n    return a // b\n' > calc.py \
            && git -c user.name=demo -c user.email=demo@example.invalid commit -qam change
    ) > /dev/null 2>&1
    review() {
        OUT=$(cd "$W" && HARNESS="$HARNESS" HARNESS_DATA_DIR="$D" HARNESS_PROVIDER=mock HARNESS_MOCK_SCRIPT="$SCRIPT" \
            "$ROOT/examples/strict-ci/review.sh" "$@" 2>&1 < /dev/null)
        STATUS=$?
    }
    cat > "$SCRIPT" << 'EOF'
[
 {"text":"Looking at the change.","tool_calls":[{"name":"bash","arguments":{"command":"git diff main...HEAD"}}]},
 {"tool_calls":[{"name":"write_file","arguments":{"path":"calc.py","content":"oops"}}]},
 {"text":"calc.py:2 truncates results.\n\nVERDICT: request-changes","usage":{"input_tokens":900,"output_tokens":40}}
]
EOF
    review main
    check "ci example: the review is printed" "VERDICT: request-changes"
    check "ci example: the summary line" "[harness] finish_reason=completed steps=3 tokens=900 in / 40 out session="
    check_status "ci example: request-changes exits 1" 1
    OUT=$(cat "$W/calc.py")
    check "ci example: plan mode kept the file unchanged" "return a // b"
    printf '%s' '[{"text":"Fine.\n\nVERDICT: approve"}]' > "$SCRIPT"
    review main
    check_status "ci example: approve exits 0" 0
    printf '%s' '[{"text":"No opinion."}]' > "$SCRIPT"
    review main
    check "ci example: a missing verdict" "the review contains no VERDICT line"
    check_status "ci example: a missing verdict exits 3" 3
    review origin/main
    check "ci example: a missing base ref" "base ref 'origin/main' does not exist here"
    check_status "ci example: a missing base ref exits 3" 3

    # examples/rust-project
    if have cargo && have rustfmt && [ -z "${DOCS_TEST_SKIP_CARGO:-}" ]; then
        fresh ex-rust
        rmdir "$W"
        cp -R "$ROOT/examples/rust-project" "$W"
        rm -rf "$W/target"
        (cd "$W" && git init -q -b main . && git add -A \
            && git -c user.name=demo -c user.email=demo@example.invalid commit -qm init \
            && cargo generate-lockfile --offline) > /dev/null 2>&1
        cat > "$SCRIPT" << 'EOF'
[
 {"tool_calls":[{"name":"skill","arguments":{"name":"release"}}]},
 {"tool_calls":[{"name":"write_file","arguments":{"path":"src/lib.rs","content":"//! A tiny crate.\n\n/// Adds two numbers.\npub fn add(a:i32,b:i32)->i32{a+b}\n\n/// Doubles a number.\npub fn double(a:i32)->i32{add(a,a)}\n\n#[cfg(test)]\nmod tests {\n    use super::*;\n    #[test]\n    fn doubles() { assert_eq!(double(4), 8); }\n}\n"}}]},
 {"tool_calls":[{"name":"bash","arguments":{"command":"cargo test --offline --quiet"}}]},
 {"tool_calls":[{"name":"bash","arguments":{"command":"cargo publish --dry-run"}}]},
 {"tool_calls":[{"name":"write_file","arguments":{"path":"Cargo.lock","content":"hand-edited"}}]},
 {"tool_calls":[{"name":"bash","arguments":{"command":"cargo test --offline --quiet && rm -rf target"}}]},
 {"text":"Added `double` with a test; the suite passes."}
]
EOF
        echo '{"provider": "mock"}' > "$D/settings.json"
        hs run "add a double function"
        check "rust example, untrusted: allow rules ignored" 'note: ignoring 7 `allow` rule(s) from the project settings file'
        check "rust example, untrusted: mode ignored" 'note: ignoring `mode: accept-edits` from the project settings file'
        check "rust example, untrusted: hooks disabled" "this project defines hooks in .harness/hooks.json; they are disabled"
        check "rust example, untrusted: the deny rule still applies" 'denied by rule `write_file(*Cargo.lock)`'
        check "rust example, untrusted: the ask rule still applies" 'rule `bash(cargo publish*)` requires approval'
        (cd "$W" && git checkout -q . ) > /dev/null 2>&1
        printf '{"provider": "mock", "trusted_projects": ["%s"]}' "$W" > "$D/settings.json"
        hs run "add a double function"
        check "rust example, trusted: mode" "mode accept-edits"
        check "rust example, trusted: publish still asks" 'rule `bash(cargo publish*)` requires approval'
        check "rust example, trusted: the lockfile is protected" 'denied by rule `write_file(*Cargo.lock)`'
        check "rust example, trusted: a chained command still asks" "Permission denied: execute tool $REFUSED_ASK"
        check_file "rust example: the chained rm did not run" "$W/target"
        h show "$(first_session_id)"
        check "rust example: the skill loaded" "# Releasing this crate"
        check "rust example: cargo test ran under the allow rule" "test result: ok. 1 passed"
        check "rust example: the hook reported formatting" "rustfmt reformatted: src/lib.rs. Re-read a file before editing it again."
        OUT=$(cat "$W/src/lib.rs")
        check "rust example: the file is formatted" "pub fn double(a: i32) -> i32 {"
        h chat "/review main"
        h show "$(first_session_id)"
        check "rust example: /review expands" "Base ref: main"
    else
        skip "rust-project example (needs cargo and rustfmt; skipped when DOCS_TEST_SKIP_CARGO is set)"
    fi
else
    skip "examples (need git and python3)"
fi

# ---------------------------------------------------------------------------
printf '\n%s checks passed, %s failed' "$pass" "$fail"
if [ -n "$skipped" ]; then
    printf '; skipped:%s' "$skipped"
fi
printf '\n'
[ "$fail" -eq 0 ]
