# harness-sandbox

OS-level sandboxing for the commands the Harness agent runs.

The agent's approval policy decides *whether* a command may run. This crate decides *what the
command can touch once it is running*, enforced by the kernel rather than by inspecting the
command line. It is the same layer as Codex CLI's Seatbelt/Landlock sandbox and Claude Code's
sandbox runtime.

The crate is `#![forbid(unsafe_code)]`. It never calls sandboxing syscalls itself; it rewrites the
command line so that an OS launcher applies the confinement:

| Platform | Backend      | Launcher                                   |
|----------|--------------|--------------------------------------------|
| macOS    | `seatbelt`   | `/usr/bin/sandbox-exec -p <profile> -- …`  |
| Linux    | `bubblewrap` | `bwrap <mounts and namespaces> -- …`       |
| other    | `none`       | no confinement; full-access policies only  |

## Usage

```rust
use harness_sandbox::{Sandbox, SandboxCommand, SandboxPolicy, SpawnOptions};
use tokio_util::sync::CancellationToken;

let policy = SandboxPolicy::workspace_write(&workspace);   // writes below the workspace, no network
let sandbox = Sandbox::for_policy(&policy)?;                // fails closed if no sandbox is usable
let command = SandboxCommand::new("cargo", &workspace).arg("test");
let output = sandbox
    .run(&command, &policy, SpawnOptions::default(), CancellationToken::new())
    .await?;
if let Some(denial) = &output.denial {
    // Offer the user a retry with a wider policy; never widen automatically.
}
```

`Sandbox::for_policy` probes the platform backend by running a short-lived process, so build the
`Sandbox` once and reuse it. To integrate with an existing process runner, call
`SandboxBackend::wrap` and use `WrappedCommand::to_command()` (keep the `WrappedCommand` alive
until the child exits: it owns the sandbox's temporary files).

`cargo run -p harness-sandbox --example sandbox_run -- --write "$PWD" -- sh -c 'touch ok; touch ~/nope'`
runs a command under the platform sandbox; `--print` shows the generated launcher command line.

## Policy

| Field                 | Default         | Meaning |
|-----------------------|-----------------|---------|
| `mode`                | `read-only`     | `read-only`, `workspace-write` or `danger-full-access` (no sandbox). |
| `writable_roots`      | empty           | Directories writable in `workspace-write`. Must exist. `/` is refused. |
| `readable_roots`      | `null` (all)    | When set, reads are denied by default and only these roots, the writable roots, the temporary directory and the platform's system directories are readable. |
| `read_only_paths`     | empty           | Stay read-only even inside a writable root. |
| `denied_paths`        | empty           | Neither readable nor writable, whatever else is allowed. Use for `~/.ssh`, `.env`, credentials. |
| `network`             | `denied`        | `denied`, `allowed`, or `{"allow-hosts": [...]}` (see limits below). |
| `allow_git_dir_write` | `false`         | When `false`, the top-level `.git` of each writable root is read-only. |
| `env`                 | core variables, secrets scrubbed | Which environment variables reach the command. |
| `tmp`                 | `private`       | `private` (fresh writable directory exported as `TMPDIR`, removed afterwards), `shared` (host `/tmp`, `/var/tmp`, `$TMPDIR` writable) or `none`. |

Policies are validated before use: paths must be absolute UTF-8 without `..` or control
characters, and are then canonicalized, because kernels match on resolved paths (`/tmp` is
`/private/tmp` on macOS). A policy deserialized from configuration goes through the same checks
when a backend wraps a command.

`SandboxPolicy::fingerprint()` is a SHA-256 over a versioned, order-independent encoding of the
policy. Use it to key remembered approvals ("always allow this command under this sandbox"): a
stored approval stops matching as soon as the policy permits anything different.

### Environment

The command receives exactly the computed environment; nothing else is inherited.

1. Start from the parent environment: `all`, `core` (`HOME`, `PATH`, `SHELL`, `TERM`, `TMPDIR`,
   `USER`, `LOGNAME`, `LANG`, `LC_*`, `TZ`) or `none`.
2. With `scrub_secrets` (default), drop names matching `*KEY*`, `*SECRET*`, `*TOKEN*`,
   `*PASSWORD*`, `*PASSWD*`, `*CREDENTIAL*`.
3. Add parent variables matching `include` (overrides scrubbing: an explicit opt-in).
4. Drop variables matching `exclude`.
5. Apply `set`, then the command's own variables.

## Threat model

The adversary is **the command**, not the user: a build script, test, package install hook or
shell one-liner that the model was talked into running (prompt injection in a README, a
compromised dependency) or simply got wrong (`rm -rf` with a bad variable). The sandbox limits
the damage such a command can do without the user having approved it.

### Protected

- **Writes outside the writable roots.** Creating, modifying, renaming, deleting, or changing the
  mode of anything outside the roots and the temporary directory fails. Symlinks do not help: the
  kernel checks the resolved path. On macOS, hard-linking an outside file into a root is refused.
- **Repository metadata.** With the default `allow_git_dir_write = false`, a command cannot plant
  hooks, rewrite history or edit `.git/config` in a writable root, and (on macOS) cannot create a
  `.git` where none exists.
- **Secrets listed in `denied_paths`**, and with `readable_roots`, everything outside the listed
  roots.
- **Network exfiltration and downloads** with `network = denied`: no outbound connections, no
  listening sockets, no DNS.
- **Other processes.** On macOS a sandboxed process can only signal processes in the same sandbox;
  on Linux it runs in its own PID and IPC namespaces and cannot see host processes.
- **Runaway process trees.** Timeouts, cancellation and dropping the handle kill the command's
  whole process group; background processes left behind by a finished command are killed too.
- **Terminal injection** on Linux (`--new-session` blocks `TIOCSTI`).
- **Credentials in the environment**, by default (see above).

### Not protected

- **Reads, by default.** With `readable_roots = null` a command can read anything the user can,
  including `~/.ssh` and browser profiles. With the network denied it cannot send them anywhere,
  but they can end up in the command's output and therefore in the model's context. Set
  `denied_paths` or `readable_roots`.
- **File metadata under restricted reads on macOS.** Names, sizes and timestamps stay visible
  everywhere (path resolution needs `stat`); contents and directory listings do not.
- **Anything inside the writable roots.** The command can delete the workspace, edit CI
  configuration, or write code that does something harmful when *you* later run it outside the
  sandbox. Review diffs; use checkpoints.
- **Nested `.git` directories** (submodules, vendored repositories) and the real git directory of
  a linked worktree: only `<root>/.git` is protected. A worktree's git directory lives outside the
  root, so it is read-only unless added as a writable root.
- **Creating `.git` on Linux when none exists.** bubblewrap can only re-mount an existing path
  read-only.
- **Host-name network filtering.** See below.
- **Resource exhaustion.** No CPU, memory, disk or process-count limits (output and wall-clock
  time are bounded). Combine with `ulimit`/cgroups if needed.
- **Kernel and launcher vulnerabilities**, and anything running with `danger-full-access`.
- **A process that leaves the process group** (`setsid`) on macOS survives a timeout kill. It
  remains sandboxed, and its output pipes are abandoned after `SpawnOptions::drain_grace`. On
  Linux the PID namespace takes every descendant down.

### Network host lists

`NetworkPolicy::AllowHosts` is best effort because kernels filter addresses, not names:

- **Seatbelt** can single out loopback only. Entries such as `localhost:8080` or `127.0.0.1` are
  enforced exactly (outbound only); any other host makes `wrap` fail with
  `SandboxError::Unsupported`.
- **bubblewrap** shares or unshares the whole network namespace. Any non-empty host list fails
  with `SandboxError::Unsupported`.
- An empty list means `denied` on both.

Neither backend silently widens (allow everything) or narrows (deny everything) a host list. For
real host filtering, run a filtering proxy on loopback and confine the command to it:
`SandboxPolicy::builder(mode).loopback_proxy(port)` allows only `127.0.0.1:<port>` and exports
`HTTP_PROXY`/`HTTPS_PROXY`/`ALL_PROXY`. That works on macOS today. On Linux it needs the proxy's
socket bridged into the network namespace, which is future work.

## Platform notes

### macOS (Seatbelt)

- Only `/usr/bin/sandbox-exec` is trusted; `PATH` is never searched for the launcher.
- The profile is `(deny default)` plus: process creation, signals within the sandbox, `sysctl`
  reads, a short list of Mach services needed by common toolchains (verified with `cargo`,
  `rustc`, `git`, `node`, `python3`), `/dev/null` and terminal devices, then the policy's reads,
  writes and network rules, and finally the `denied_paths`.
- Paths are embedded as SBPL string literals with `\` and `"` escaped; paths with control
  characters are refused instead of escaped.
- `sandbox-exec` replaces itself with the command, so exit codes and fatal signals are reported
  exactly.
- Apple's toolchain shims (`/usr/bin/git`, `cc`, `python3`) cache tool locations in
  `$TMPDIR/xcrun_db`. With `tmp = private` the host's cache is copied into the private directory
  so each run does not pay for an `xcodebuild` lookup.
- Sandboxes do not nest: if Harness itself runs inside a Seatbelt sandbox, the backend reports
  itself unavailable.
- `sandbox-exec` is marked deprecated by Apple but ships with every macOS release and is what
  Codex, Claude Code, Chromium and Bazel rely on.

### Linux (bubblewrap)

- `bwrap` is looked up in `/usr/bin`, `/bin`, `/usr/local/bin`, then `PATH`.
- Availability requires working unprivileged user namespaces. They are disabled in many
  containers and restricted by AppArmor on Ubuntu 24.04+; `Availability::Unavailable` carries the
  `sysctl` to change.
- Mount order: `--ro-bind / /` (or only system directories with `readable_roots`), `--dev`,
  `--proc`, temporary directories, readable roots, `--bind` for writable roots, `--ro-bind` for
  `.git` and `read_only_paths`, then `denied_paths` (an empty read-only tmpfs over directories,
  `/dev/null` over files).
- Always `--die-with-parent --new-session --unshare-pid --unshare-ipc`; `--unshare-net` unless the
  network is allowed.
- bubblewrap stays between Harness and the command: a command killed by signal *N* is reported
  as exit code `128 + N`.
- **Landlock** would avoid the dependency on `bwrap` and on user namespaces, but applying a
  ruleset needs `landlock_*` syscalls in the process that will `exec` the command, which means
  `unsafe` code or a dedicated helper binary. That helper is future work; it would slot in as
  another `SandboxBackend`.

### Other platforms

`detect()` returns `NoSandbox`. Every policy except `danger-full-access` is refused with
`SandboxError::Unavailable`.

## Failing closed

- `select`/`Sandbox::for_policy` return `NoSandbox` only for `danger-full-access`. If the platform
  backend is missing or broken, they return `SandboxError::Unavailable { reason, remedy }`.
- `NoSandbox::wrap` itself refuses any confining policy, so wiring mistakes cannot downgrade a
  policy.
- Backends refuse policies they cannot enforce (`SandboxError::Unsupported`) instead of
  approximating them.

## Denial detection

`SandboxOutput::denial` (and `detect_denial`) classify a failed run as probably blocked by the
sandbox when its error output contains messages such as `Operation not permitted`, `Read-only
file system`, `Permission denied`, or, with the network restricted, resolver and connection
failures. It is a heuristic over text: it can miss denials a program swallows and can flag
ordinary permission errors. Use it to *ask* the user whether to retry with a wider policy.

## Testing

- Unit tests (all platforms): policy validation, canonicalization, fingerprints, SBPL generation
  and escaping, bubblewrap argument generation against a fake filesystem, output bounding, denial
  classification.
- `tests/spawn.rs` (Unix): timeouts, cancellation, process-group kills, stdin, bounded output.
- `tests/seatbelt.rs` (macOS): real `sandbox-exec` runs proving the properties above.
- `tests/bubblewrap.rs` (Linux): the same against real `bwrap`.

Integration tests skip with a note on stderr when the launcher is unavailable.
