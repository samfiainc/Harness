#!/bin/sh
# A stand-in C compiler for `cargo check`/`cargo clippy` against a target this machine has
# no C cross-compiler for. It creates an empty file wherever a real compiler would write
# its output and reports success. Type-checking Rust never links, so the build scripts of
# C-backed crates (ring, the tree-sitter grammars) only need "a compiler that succeeded".
#
# Never use it for `cargo build` or `cargo test`: the resulting archives contain no code.
#
#   CC_x86_64_unknown_linux_gnu="$PWD/scripts/typecheck-stub-cc.sh" \
#   AR_x86_64_unknown_linux_gnu="$PWD/scripts/typecheck-stub-cc.sh" \
#       cargo clippy --target x86_64-unknown-linux-gnu --workspace --all-targets -- -D warnings
#
# The same works for x86_64-pc-windows-msvc (CC_x86_64_pc_windows_msvc, AR_x86_64_pc_windows_msvc).
set -eu

output=
previous=
for argument in "$@"; do
    case "$previous" in
        -o) output=$argument ;;
    esac
    case "$argument" in
        # MSVC spellings: `-Fo<object>` for the compiler, `-out:<library>` for the archiver.
        -Fo*|/Fo*) output=${argument#?Fo} ;;
        -out:*|/out:*|-OUT:*|/OUT:*) output=${argument#?????} ;;
        *.a|*.lib) [ -n "$output" ] || output=$argument ;;
    esac
    previous=$argument
done

if [ -n "$output" ]; then
    : > "$output"
fi
