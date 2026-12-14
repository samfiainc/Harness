#!/bin/sh
# PostToolUse hook: run rustfmt on the Rust files that have uncommitted changes.
#
# It does not parse the hook payload. After an edit, the files worth formatting
# are exactly the modified and new `.rs` files git knows about, so it asks git.
# When rustfmt changes a file, the hook says so in `additionalContext`, which is
# appended to the tool result: the model must know the text on disk moved.
#
# Never blocks. If git or rustfmt is missing, or a file does not parse, it does
# nothing and the run carries on.

cat > /dev/null # the payload is not needed

command -v rustfmt > /dev/null 2>&1 || exit 0
git rev-parse --is-inside-work-tree > /dev/null 2>&1 || exit 0

edition=$(sed -n 's/^edition[[:space:]]*=[[:space:]]*"\([0-9]*\)".*/\1/p' Cargo.toml 2> /dev/null | head -n 1)
edition=${edition:-2021}

changed=""
# One path per line; paths with newlines are not supported and are skipped by rustfmt.
git ls-files --modified --others --exclude-standard -- '*.rs' | while IFS= read -r file; do
    [ -f "$file" ] || continue
    before=$(cksum < "$file")
    rustfmt --edition "$edition" "$file" > /dev/null 2>&1 || continue
    if [ "$before" != "$(cksum < "$file")" ]; then
        printf '%s\n' "$file"
    fi
done > "${TMPDIR:-/tmp}/harness-rustfmt.$$"

changed=$(tr '\n' ' ' < "${TMPDIR:-/tmp}/harness-rustfmt.$$" | sed 's/ $//')
rm -f "${TMPDIR:-/tmp}/harness-rustfmt.$$"

[ -n "$changed" ] || exit 0

# Minimal JSON string escaping for the file names: backslash and double quote.
escaped=$(printf '%s' "$changed" | sed 's/\\/\\\\/g; s/"/\\"/g')
printf '{"additionalContext": "rustfmt reformatted: %s. Re-read a file before editing it again."}\n' "$escaped"
