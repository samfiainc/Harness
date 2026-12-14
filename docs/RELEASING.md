# Releasing Harness

Harness releases are built only from explicit version tags. The workflow validates the tag and source installation, builds each platform archive, generates SHA-256 checksums, and publishes a GitHub release.

## Release platforms

| Rust target | Runner | Archive |
| --- | --- | --- |
| `x86_64-unknown-linux-gnu` | Ubuntu | `.tar.gz` |
| `x86_64-apple-darwin` | Intel macOS | `.tar.gz` |
| `aarch64-apple-darwin` | Apple Silicon macOS | `.tar.gz` |
| `x86_64-pc-windows-msvc` | Windows | `.zip` |

Archives contain the binary, README, and both license files. Release assets also include `SHA256SUMS`, which covers every archive.

## Cut a release

1. Start from a clean, reviewed commit on `main` with passing CI.
2. Set `[workspace.package].version` in `Cargo.toml` to the new semantic version and update `Cargo.lock` through Cargo. Commit and merge that change before tagging.
3. Run the development checks:

   ```sh
   cargo fmt --all -- --check
   cargo clippy --workspace --all-targets --locked -- -D warnings
   cargo test --workspace --all-targets --locked
   ./scripts/test-release-scripts.sh
   ```

4. Create and push an annotated tag whose version exactly matches the workspace package version:

   ```sh
   git tag -a v0.1.0 -m "Harness v0.1.0"
   git push origin v0.1.0
   ```

   Replace both occurrences of `v0.1.0` with the actual version. Pre-release and build metadata are accepted when they form valid semantic versions.

5. Watch the **Release** workflow. It refuses mismatched tags, verifies `cargo install --path crates/harness --locked`, checks every binary's reported version, and publishes only after all targets succeed. A rerun of the publish job replaces assets with the same names.

Protect `v*` tags with repository rules so only authorized release maintainers can create or move them. Never tag an unreviewed or uncommitted state, and do not manually trigger publishing from a branch.

## Install a release

On x86-64 Linux and Intel or Apple Silicon macOS, the installer detects the host, verifies the archive against `SHA256SUMS`, checks the archive layout and binary version, and installs to `~/.local/bin`:

```sh
curl -fsSLo install.sh https://raw.githubusercontent.com/samfiainc/Harness/v0.1.0/scripts/install.sh
bash install.sh --version v0.1.0
rm install.sh
```

Use `--install-dir PATH` to select another directory. Ensure the selected directory is on `PATH`; no `sudo` is required for a user-owned directory. The installer accepts only HTTPS release URLs, apart from local `file://` mirrors, and supports `sha256sum`, `shasum`, or OpenSSL for verification.

For Windows, download the `x86_64-pc-windows-msvc` ZIP and `SHA256SUMS` from the same release. Compare the ZIP's hash from `Get-FileHash -Algorithm SHA256` with its checksum entry before extracting `harness.exe`.

The source installation path remains available on every Rust-supported host:

```sh
cargo install --path crates/harness --locked
```

The release workflow validates source installation; it does not publish to crates.io.

## Package locally

Packaging does not require GitHub credentials. Build for one of the supported targets, then pass the matching tag, target, and binary to the packaging script:

```sh
cargo build --release --locked -p harness --target x86_64-apple-darwin
./scripts/package-release.sh \
  v0.1.0 \
  x86_64-apple-darwin \
  target/x86_64-apple-darwin/release/harness \
  dist
```

The tag and target are validated to prevent malformed or ambiguous asset names. Python 3 is required only when creating Windows ZIP archives. The release workflow additionally enforces binary/package version equality. `dist/` is ignored by Git.

Run the release-script smoke test after changing either script:

```sh
./scripts/test-release-scripts.sh
```

The test packages a fixture binary, installs it through the checksum-verifying installer, confirms that a modified archive is rejected without installation, and checks Windows ZIP creation.

## Credentials and permissions

No credentials are stored in the repository. Builds and validation have `contents: read`; only the final GitHub publication job has `contents: write`. Publication uses the workflow's short-lived `GITHUB_TOKEN` through `gh`, requires the triggering ref to be a version tag, and has no manual dispatch trigger. No personal access token, crates.io token, signing key, or other publishing secret is configured or committed.
