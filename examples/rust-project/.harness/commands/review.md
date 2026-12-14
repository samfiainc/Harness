---
description: Review the changes on this branch
argument-hint: [base-ref]
---

Review the changes on this branch against the base ref given below. If none is
given, use `main`.

1. Read the change with `git diff <base>...HEAD` and `git log <base>..HEAD --oneline`.
2. Read enough of the surrounding code to judge it.
3. Run `cargo test` and `cargo clippy --all-targets -- -D warnings` and report
   what they say.
4. List problems that would cause wrong behaviour, a panic, unsoundness, or a
   broken build, each as `path:line` with one or two sentences. Leave style to
   rustfmt and clippy.

Do not change any files.

Base ref: $ARGUMENTS
