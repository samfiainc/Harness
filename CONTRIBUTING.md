# Contributing

Keep changes small, explicit, and verified. Do not bypass tests, silently weaken path or permission checks, or introduce provider-specific types into `harness-core`.

Before committing:

```sh
cargo fmt --all
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --all-targets --locked
cargo deny --locked check advisories bans licenses sources
```

CI checks formatting and lints on stable Rust, runs tests on Ubuntu, macOS, and Windows, and builds the release CLI. All Cargo builds use the committed lockfile. Dependency advisories, duplicate versions, licenses, and sources are checked with the policy in `deny.toml`; advisory exceptions must be specific, justified, and time-bounded.

New tools need JSON Schema, bounded output, cancellation behavior, workspace confinement where applicable, and adversarial tests. New providers need fragmented-stream and error-mapping tests using local fixtures. Runtime changes need durable-event assertions, including cancellation and failure paths.

Commit messages use conventional prefixes (`feat`, `fix`, `test`, `docs`, `refactor`, `perf`, `chore`). Commit verified increments rather than empty or artificial history.
