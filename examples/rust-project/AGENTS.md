# Working in this repository

- This is a Rust library. Run `cargo test` before you say a change is done, and
  `cargo clippy --all-targets -- -D warnings` before you say it is ready to merge.
- Do not edit `Cargo.lock` by hand; change `Cargo.toml` and let cargo update it.
- Public items need a doc comment.
- Prefer a new test over a comment that says the code works.
