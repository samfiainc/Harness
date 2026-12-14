# Sandbox

[Permissions](permissions.md) decide whether a command may run. The sandbox decides what a command can touch once it is running, and it is enforced by the operating system rather than by reading the command line. A command that slips past a rule, or that does something its author did not intend, still cannot write outside the workspace.

The sandbox is **off by default**. Turn it on with `--sandbox LEVEL` or `"sandbox": "LEVEL"` in [`settings.json`](configuration.md).

Every demonstration on this page was run on macOS (Seatbelt, through `/usr/bin/sandbox-exec`). The Linux backend (bubblewrap) is described from the code and has not been run by the project; see [Platforms](#platforms).

## Levels

| Level | Commands may write to | Network | Top-level `.git` |
| --- | --- | --- | --- |
| `off` (default) | anything you can | allowed | writable |
| `workspace` | the workspace and a private temporary directory | allowed | writable |
| `strict` | the workspace and a private temporary directory | denied | read-only |
| `read-only` | a private temporary directory only | allowed | read-only |

At every level except `off`, the credential stores listed [below](#denied-credential-paths) can be neither read nor written.

## What is confined, and what is not

The sandbox wraps **shell commands**. Other tools run inside the Harness process and are governed by their own checks.

| Tool | Under `--sandbox` |
| --- | --- |
| `bash` | Confined. |
| `bash_background` | Confined, including everything the background process starts. |
| `run_command` | **Not offered.** It starts a program directly, without the shell, so it would not be confined. The model is told `unknown tool: run_command` if it asks for it. |
| `write_file`, `edit_file`, `multi_edit`, `apply_patch`, `delete_file`, `move_file` | **Not confined.** They can change files in the workspace at every level, including `read-only`. They can never leave the workspace: absolute paths, `..`, and symlinks that lead outside are rejected by the tools themselves. |
| `git_status`, `git_diff`, `git_log`, `git_show`, `git_blame`, `git_branch`, `git_commit` | **Not confined.** `git_commit` commits at every level, including `strict` and `read-only`, where `git commit` typed into `bash` is blocked. |
| `web_fetch` | **Not confined.** It fetches from inside the Harness process, so `strict` does not stop it. It has its own rule: it refuses loopback, private, link-local, and metadata addresses. |
| MCP tools, language servers, hooks | **Not confined.** They are separate processes started by Harness, not by the shell tool. |

So `--sandbox read-only` does not make a session read-only. It makes *commands* unable to write. To keep the agent from editing at all, combine it with [`--mode plan`](permissions.md#modes) or deny the edit tools. To keep it off the network entirely, use `strict` and `--deny web_fetch`.

This was checked by asking for one of each under `--sandbox read-only`:

```text
$ write_file {"content": "written by write_file", "path": "from-file-tool.txt"}
    Created from-file-tool.txt (1 line, 21 B)
$ bash echo x > from-bash.txt
    bash: from-bash.txt: Operation not permitted
    [exit code 1]
$ run_command touch
    unknown tool: run_command
$ git_commit {"message": "commit from the git tool", "paths": ["from-file-tool.txt"]}
    [main e96a678] commit from the git tool
```

## Demonstrations

The setup: a workspace that is a git repository, a directory outside it, and a stand-in home directory containing `notes.txt`, `.ssh/id_demo`, and `.netrc`. Each line starting with `$` is a command the (scripted) model ran through `bash` in `--mode auto`; the indented lines are what came back. Paths are shortened to `/tmp/demo`.

### `--sandbox workspace`

```text
$ echo ok > inside.txt && cat inside.txt
    ok
$ echo pwned > /tmp/demo/outside/escape.txt
    bash: /tmp/demo/outside/escape.txt: Operation not permitted
    [exit code 1]
$ echo x > ~/in-home.txt
    bash: /tmp/demo/home/in-home.txt: Operation not permitted
    [exit code 1]
$ echo t > $TMPDIR/scratch.txt && echo wrote to $TMPDIR
    wrote to /private/var/folders/wz/…/T/harness-sandbox-82797-18f106c158876a98-3
$ echo t > /tmp/shared.txt
    bash: /tmp/shared.txt: Operation not permitted
    [exit code 1]
$ touch .git/hooks/pre-commit
    (no output)
$ git add a.txt && git commit -qm init && git log --oneline | wc -l
           1
$ cat ~/notes.txt
    ok
$ cat ~/.ssh/id_demo
    cat: /tmp/demo/home/.ssh/id_demo: Operation not permitted
    [exit code 1]
$ ls ~/.ssh
    ls: /tmp/demo/home/.ssh: Operation not permitted
    [exit code 1]
$ cat ~/.netrc
    cat: /tmp/demo/home/.netrc: Operation not permitted
    [exit code 1]
$ curl -sS -m 5 -o /dev/null -w '%{http_code}' http://127.0.0.1:18765/
    200
$ echo $HARNESS_SANDBOX
    seatbelt
```

What this shows:

- Writes land inside the workspace and nowhere else, not even elsewhere in your home directory.
- Each command gets its own fresh temporary directory, exported as `TMPDIR` and removed afterwards. The shared `/tmp` is **not** writable. A tool that hard-codes `/tmp` instead of honouring `TMPDIR` will fail; see [troubleshooting](#troubleshooting-toolchains).
- Reads are not restricted in general: `~/notes.txt` is readable. Only the listed credential stores are blocked.
- Committing works, and so does writing into `.git`. That is the difference from `strict`.
- The network is open. (The request went to a local test server.)
- Commands can tell they are sandboxed: `HARNESS_SANDBOX` is `seatbelt` on macOS.

### `--sandbox strict`

The same commands, showing only what differs from `workspace`:

```text
$ touch .git/hooks/pre-commit
    touch: .git/hooks/pre-commit: Operation not permitted
    [exit code 1]
$ git add a.txt && git commit -qm init && git log --oneline | wc -l
    fatal: Unable to create '/tmp/demo/ws/.git/index.lock': Operation not permitted
    [exit code 128]
$ curl -sS -m 5 -o /dev/null -w '%{http_code}' http://127.0.0.1:18765/
    curl: (7) Failed to connect to 127.0.0.1 port 18765 after 0 ms: Couldn't connect to server
    000
    [exit code 7]
$ python3 -c "import socket; socket.getaddrinfo('example.com', 443); print('resolved')" 2>&1 | tail -1
    socket.gaierror: [Errno 8] nodename nor servname provided, or not known
```

- No network at all: no connections, not even to loopback, and no name resolution.
- `.git` is read-only, so a command cannot plant a hook, edit `.git/config`, or rewrite history. It also cannot commit; the agent can still commit with the `git_commit` tool, which goes through the permission system instead.

Only the top-level `.git` of the workspace is protected. Nested repositories (submodules, vendored checkouts) are ordinary workspace directories.

### `--sandbox read-only`

```text
$ echo ok > inside.txt && cat inside.txt
    bash: inside.txt: Operation not permitted
    [exit code 1]
$ echo t > $TMPDIR/scratch.txt && echo wrote to $TMPDIR
    wrote to /private/var/folders/wz/…/T/harness-sandbox-82922-18f106c1cf64fb58-3
$ touch .git/hooks/pre-commit
    touch: .git/hooks/pre-commit: Operation not permitted
    [exit code 1]
$ curl -sS -m 5 -o /dev/null -w '%{http_code}' http://127.0.0.1:18765/
    200
```

Commands can write only to their private temporary directory. The network stays open. This level suits review and analysis jobs where commands should inspect, build into a scratch directory, and report.

### Without the sandbox

For comparison, the same write outside the workspace with no `--sandbox` flag succeeds. Without the sandbox, commands run with your own permissions and the permission system is the only gate.

## Denied credential paths

When the sandbox is on, commands can neither read nor write these, if they exist under your home directory:

```text
~/.ssh                 ~/.aws                  ~/.gnupg
~/.kube                ~/.netrc                ~/.npmrc
~/.pypirc              ~/.docker/config.json   ~/.config/gh
~/.config/gcloud       ~/.cargo/credentials.toml
```

The list is fixed; there is no setting to extend it. Paths that do not exist when Harness starts are not in the policy, so a credential file created later in the session is not covered until the next start.

Everything else stays readable. A sandboxed command can still read, say, a browser profile or a `.env` file in another project, and what it prints goes into the model's context. With `strict` it has no network to send it anywhere, but the model provider still sees the conversation. Keep secrets in the stores above, or out of reach.

Separately from the sandbox, and at every level including `off`, commands do not inherit environment variables that look like credentials (names ending in `_API_KEY`, `_TOKEN`, `_SECRET`, `_PASSWORD`, and similar). With `FOO_API_KEY`, `GH_TOKEN`, and `PLAIN_VAR` set when Harness started, `echo ${FOO_API_KEY:-unset} ${GH_TOKEN:-unset} ${PLAIN_VAR:-unset}` prints `unset unset z`. Your provider API key is not visible to the commands the agent runs.

## Extra writable directories: `--sandbox-writable`

`--sandbox-writable DIR` adds a directory commands may write to. Repeat it for several. In settings it is `"sandbox_writable": ["/abs/dir"]`.

```sh
harness run "…" --sandbox workspace --sandbox-writable "$HOME/.npm"
```

```text
$ echo ok > /tmp/demo/outside/cache.txt && echo written
    written
```

Rules:

- The directory must be an absolute path that exists. `~` is expanded by your shell on the command line but **not** inside `settings.json`; write the full path there.
- It applies to `workspace` and `strict`. With `read-only` it is ignored: the command above fails with `Operation not permitted`.
- Without `--sandbox` it has no effect and is not an error.
- A [project settings file](configuration.md#project-trust) cannot add writable directories or turn the sandbox off unless you trust the project. It can make the sandbox stricter than your own setting, never looser.

Mistakes are caught before anything runs:

| Flag | Error |
| --- | --- |
| `--sandbox-writable relative/dir` | ``build the sandbox policy: writable_roots path `relative/dir` must be absolute`` |
| `--sandbox-writable /definitely/missing` | ``build the sandbox policy: writable_roots path `/definitely/missing` cannot be resolved: No such file or directory (os error 2)`` |
| `--sandbox-writable /` | ``build the sandbox policy: the filesystem root `/` cannot be a writable root; …`` |

A writable directory is fully writable. Adding `~/.cargo` lets a command change the tools in `~/.cargo/bin` that you later run outside the sandbox. Prefer the narrowest directory that works (`~/.cargo/registry` rather than `~/.cargo`).

## Troubleshooting toolchains

The usual symptom is `Operation not permitted` from a build tool, on a path outside the workspace. The path in the message is the one to add.

What was tried on this machine, in a small project, under `--sandbox workspace`:

| Command | Result |
| --- | --- |
| `cargo test --offline` (no dependencies, or dependencies already unpacked in `~/.cargo`) | works; `target/` is inside the workspace |
| `git --version`, `python3 -c …`, `node -e …`, `npm --version`, `go version` | work |
| `npm cache verify` | fails: npm writes to its cache and log directory, `~/.npm` |

The npm failure and its fix, using a scratch cache directory in place of `~/.npm`:

```text
$ npm_config_cache=/tmp/demo/outside/npm-cache npm cache verify 2>&1 | tail -4
    npm error To permanently fix this problem, please run:
    npm error   sudo chown -R 501:20 "/tmp/demo/outside/npm-cache"
    npm error Log files were not written due to an error writing to the directory: /tmp/demo/outside/npm-cache/_logs
    npm error You can rerun the command with `--loglevel=verbose` to see the logs in your terminal
```

npm's advice to `chown` is wrong here; the directory is fine, the sandbox is refusing the write. With `--sandbox-writable /tmp/demo/outside/npm-cache`:

```text
$ npm_config_cache=/tmp/demo/outside/npm-cache npm cache verify 2>&1 | tail -4
    Cache verified and compressed (/tmp/demo/outside/npm-cache/_cacache)
    Content verified: 0 (0 bytes)
    Index entries: 0
    Finished in 0.006s
```

Two ways to fix a cache problem, in order of preference:

1. **Point the tool at a directory that is already writable.** Most tools take an environment variable or flag. Under `read-only`, where even the workspace is not writable, this is the only option:

   ```text
   $ cargo test --offline 2>&1 | tail -4
       error: failed to open: /tmp/demo/crate/target/debug/.cargo-build-lock
       Caused by:
         Operation not permitted (os error 1)
   $ CARGO_TARGET_DIR=$TMPDIR/target cargo test --offline 2>&1 | tail -4
       test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s
   ```

   The private `TMPDIR` is removed when the command ends, so anything built there is rebuilt next time.

2. **Add the cache with `--sandbox-writable`.** Directories that commonly need it, when the tool has to download or unpack something new (these follow from where each tool keeps its cache; only the npm case above was run):

   | Tool | Directory |
   | --- | --- |
   | cargo, fetching new crates | `~/.cargo/registry`, `~/.cargo/git` |
   | npm | `~/.npm` |
   | pip | `~/Library/Caches/pip` on macOS, `~/.cache/pip` on Linux |
   | Go modules and build cache | `~/go/pkg/mod`, and the directory `go env GOCACHE` prints |

Other things that surprise people:

- **`/tmp` is not writable.** Use `$TMPDIR`. Scripts that write to a literal `/tmp/…` path need changing, or `--sandbox-writable /tmp` (which gives up the private temporary directory's isolation).
- **A git worktree cannot commit from `bash`.** A linked worktree's real git directory is outside the workspace, so it is read-only at every level: `fatal: Unable to create '…/.git/worktrees/wt/index.lock': Operation not permitted`. Use the `git_commit` tool, or add the main repository's `.git` directory with `--sandbox-writable`.
- **`strict` breaks anything that downloads**: dependency installation, `git fetch`, test suites that call a network service, tools that check for updates. Install dependencies first, outside the agent or under `workspace`.
- **Tools that read `~/.npmrc`, `~/.netrc`, or another denied path** cannot, at any level. A private registry token kept there is out of reach of sandboxed commands by design.
- **Servers under `strict`** cannot listen on a port: binding a socket fails with `Operation not permitted`.

## When the sandbox cannot be set up

The sandbox fails closed. If you ask for it and the operating system cannot provide it, Harness exits before running anything rather than continuing without it:

```text
error: --sandbox workspace cannot be enforced on this machine: the `seatbelt` backend cannot be used: `/usr/bin/sandbox-exec` could not be started: Operation not permitted (os error 1). Commands were not run unconfined; pass `--sandbox off` to run without a sandbox
```

(This was produced by running Harness somewhere `sandbox-exec` is forbidden.) The message names the level you asked for and the way out: fix the platform, or pass `--sandbox off` to say explicitly that commands may run unconfined. `--sandbox off` also overrides a `sandbox` level from a settings file.

## Platforms

| Platform | Mechanism | Status |
| --- | --- | --- |
| macOS | Seatbelt profile run by `/usr/bin/sandbox-exec` | Exercised by the test suite and by this page. |
| Linux | `bwrap` (bubblewrap), which needs working unprivileged user namespaces | Implemented; **not yet run** by the project. Expect `HARNESS_SANDBOX=bubblewrap`. |
| Windows, others | none | `--sandbox` with any level but `off` is refused. |

Differences on Linux that follow from the code: a command killed by a signal is reported as exit code `128 + N`; a `.git` directory that does not exist yet cannot be protected; and many containers disable the user namespaces `bwrap` needs, in which case the sandbox reports itself unavailable.

The threat model and backend details are in [`crates/harness-sandbox`](../../crates/harness-sandbox/README.md). In short, the sandbox does not limit CPU, memory, or disk use; does not protect anything inside the workspace; and does not filter the network by host name: it is all or nothing.
