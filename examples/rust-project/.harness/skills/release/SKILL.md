---
name: release
description: Cut a release of this crate. Use when the user asks to release, ship, publish, or bump the version.
---

# Releasing this crate

Work through these in order. Stop and report if any step fails.

1. Make sure the working tree is clean (`git status --short` prints nothing)
   and you are on the main branch.
2. Decide the new version from the changes since the last tag
   (`git log $(git describe --tags --abbrev=0)..HEAD --oneline`):
   a breaking change bumps the major version, a new feature the minor, and
   anything else the patch.
3. Set `version` in `Cargo.toml`, then run `cargo check` so `Cargo.lock` is
   updated by cargo. Never edit `Cargo.lock` yourself.
4. Run `cargo test` and `cargo clippy --all-targets -- -D warnings`. Both must pass.
5. Commit the two files with the message `release: vX.Y.Z`.
6. Tell the user the tag and publish commands to run. Do not run
   `git tag`, `git push`, or `cargo publish` yourself unless they ask you to.
