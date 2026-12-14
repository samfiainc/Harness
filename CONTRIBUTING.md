# Contributing

Keep changes small, explicit, and verified. Do not bypass tests, silently weaken path or permission checks, or introduce provider-specific types into `harness-core`.

Before committing:

```sh
cargo fmt --all
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace --all-targets
```

New tools need JSON Schema, bounded output, cancellation behavior, workspace confinement where applicable, and adversarial tests. New providers need fragmented-stream and error-mapping tests using local fixtures. Runtime changes need durable-event assertions, including cancellation and failure paths.

Commit messages use conventional prefixes (`feat`, `fix`, `test`, `docs`, `refactor`, `perf`, `chore`). Commit verified increments rather than empty or artificial history.
