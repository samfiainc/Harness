# Extending Harness

You shape the agent with files: instructions it always follows, skills it loads when relevant, slash commands you type, sub-agents it can delegate to, and hooks that run your own programs around its work. This page shows each, as the `harness` binary actually applies them.

| Kind | Project location | User location | Needs [trust](configuration.md#project-trust) |
| --- | --- | --- | --- |
| [Instructions](#instructions) | `AGENTS.md`, `CLAUDE.md`, `HARNESS.md`, `.harness/rules/*.md` | the same names, and `rules/*.md`, in the data directory | no |
| [Skills](#skills) | `.harness/skills/<name>/SKILL.md` | `skills/<name>/SKILL.md` | no |
| [Slash commands](#slash-commands) | `.harness/commands/**/*.md` | `commands/**/*.md` | no |
| [Agents](#agents) | `.harness/agents/*.md` | `agents/*.md` | no |
| [Hooks](#hooks) | `.harness/hooks.json` | `hooks.json` | **yes**, for the project file |

"User location" means inside the data directory, `~/.harness` by default. "Project" means the workspace directory exactly: the one `-C` names, or the current directory. Harness does not search upward for a repository root, so start it from the directory that holds these files. Started in `services/api`, it reads `services/api/AGENTS.md` and nothing from the directories above.

A file that cannot be used never stops a session. It is skipped and reported on standard error when Harness starts:

```text
extensions: warning: /tmp/demo/ws/AGENTS.md:6: import of `../outside.md` skipped: the path is outside /tmp/demo/ws
```

The file formats are specified in full in [`crates/harness-ext`](../../crates/harness-ext/README.md). Where that document describes something the binary does not do, this page says so.

How this page was checked: the prompt text shown below was captured by pointing Harness at a local stand-in for a model API that records the request it receives; the hook examples were run with the scripted provider.

## Instructions

Instruction files are standing guidance. They are added to the system prompt once, at the start of every run, in this order:

1. from the data directory: `AGENTS.md`, `CLAUDE.md`, `HARNESS.md`, then `rules/*.md` in name order;
2. from the workspace: `AGENTS.md`, `CLAUDE.md`, `HARNESS.md`, then `.harness/rules/*.md` in name order.

Later files are more specific, and the model is told that the later one wins when two conflict.

A line consisting of `@import <path>` is replaced by that file's contents. The path is relative to the file containing it, may nest five levels deep, and must stay inside the workspace (or inside the data directory, for a user file).

Given these files:

```text
~/.harness/AGENTS.md              Prefer small commits.
~/.harness/rules/10-style.md      Explain trade-offs briefly.
AGENTS.md                         # Project guide
                                  
                                  Use four-space indentation.
                                  
                                  @import docs/testing.md
                                  @import ../outside.md
docs/testing.md                   Run `make test` before finishing.
CLAUDE.md                         Claude-specific note.
.harness/rules/01-generated.md    Never edit files under gen/.
```

this is the section the model receives:

```text
# Instructions

The files below are standing instructions from the user and the project. Follow them. They run from general to specific: when two conflict, the later one wins.

## user: AGENTS.md

Prefer small commits.

## user: rules/10-style.md

Explain trade-offs briefly.

## project: AGENTS.md

# Project guide

Use four-space indentation.

<!-- begin import: docs/testing.md -->
Run `make test` before finishing.
<!-- end import: docs/testing.md -->
<!-- import skipped: ../outside.md (the path is outside /tmp/demo/ws) -->

## project: CLAUDE.md

Claude-specific note.

## project: .harness/rules/01-generated.md

Never edit files under gen/.
```

Notes:

- If both `AGENTS.md` and `CLAUDE.md` exist, both are included. If one is a symlink to the other, it is included once.
- Limits: 64 KiB per file, 256 KiB in total, 64 files including imports. Anything cut is marked in the text.
- Instruction files are read when Harness starts. Edit one mid-session and the change applies from the next start.
- Instructions are read from untrusted projects too. They are text for the model, not commands, but they are still written by whoever wrote the repository. They cannot change permissions.

For one-off guidance, `--append-system-prompt "text"` (or `append_system_prompt` in settings) adds a section headed "Additional instructions".

## Skills

A skill is a set of instructions the model loads only when a task calls for it. The system prompt carries one line per skill; the body stays out of the conversation until it is needed. Use a skill for a procedure that matters occasionally (cutting a release, writing a migration) and an instruction file for what always applies.

```text
.harness/skills/release/
├── SKILL.md
└── scripts/bump.sh
```

```markdown
---
name: release
description: Cut a release. Use when the user asks to ship or tag a version.
---

# Releasing

1. Run `scripts/bump.sh <version>`.
2. Tag the commit.
```

| Front-matter key | Required | Meaning |
| --- | --- | --- |
| `description` | yes | When to use the skill. This line is all the model sees until it loads the skill, so say when it applies. At most 1024 bytes. |
| `name` | no | Lowercase letters, digits, `-`, `_`. Defaults to the directory name. |
| `allowed-tools`, `model` | no | Parsed, but **not applied** by the `harness` binary. Loading a skill does not change permissions or the model. |

With that skill and a user-level one called `notes`, the system prompt gains:

```text
# Skills

Skills are instruction bundles for specific kinds of task. When a task matches one, call the `skill` tool with its name to load its full instructions before proceeding.

- notes: Keep meeting notes tidy.
- release: Cut a release. Use when the user asks to ship or tag a version.
```

and a `skill` tool appears. It is a read tool, so it needs no approval in any mode. Calling it with `{"name": "release"}` returns:

```text
# Skill: release

Skill directory: /tmp/demo/ws/.harness/skills/release

# Releasing

1. Run `scripts/bump.sh <version>`.
2. Tag the commit.

Bundled files (paths relative to the skill directory):
- scripts/bump.sh
```

The model reads or runs bundled files with its ordinary tools, under the ordinary permissions. Asking for a skill that does not exist returns the list of those that do:

```text
invalid arguments for skill: unknown skill `nope`; available skills: notes, release
```

Skills are also read from `.claude/skills/` and `.agents/skills/` in the workspace. When two skills share a name, the project's wins over the user's and `.harness/` wins over the other two; the loser is reported as shadowed. With no skills at all, there is no `skill` tool and no section.

## Slash commands

A slash command is a prompt you have saved. The file path is the name:

| File | Command |
| --- | --- |
| `.harness/commands/review.md` | `/review` |
| `.harness/commands/db/migrate.md` | `/db:migrate` |

```markdown
---
description: Review a pull request
argument-hint: <pr-number> [focus]
---

Review pull request #$1, focusing on $2.

Follow @docs/testing.md.

Full request: $ARGUMENTS
```

- `$ARGUMENTS` is everything after the command name.
- `$1` to `$9` are the arguments split the way a shell splits words; quotes group. Missing ones are empty.
- `@path` attaches a workspace file after the prompt.
- If the template uses no placeholder, the arguments are appended as `ARGUMENTS: …`.
- Nothing is executed. `$(…)` and backticks in a template or an argument stay literal text.

Typing `/review 42 'error handling'` sends the model this user message:

```text
Review pull request #42, focusing on error handling.

Follow @docs/testing.md.

Full request: 42 'error handling'

<file path="docs/testing.md">
Run `make test` before finishing.
</file>
```

and `/db:migrate add a users table`, whose template is one line with no placeholder, sends:

```text
Write a reversible migration that does the following.

ARGUMENTS: add a users table
```

Where they work:

- In `harness chat`, type the command at the prompt. `/help` lists custom commands under the built-in ones.
- As the first message: `harness chat "/review 42"`.
- **Not** in the terminal UI, which answers `✗ unknown command /review — type /help to list commands`. See [known issues](KNOWN_ISSUES.md#custom-slash-commands-do-not-work-in-the-terminal-ui).
- **Not** in `harness run`. `harness run "/review 42"` sends the literal text `/review 42` to the model.

A built-in command wins over a custom one with the same name, so a file named `help.md`, `mode.md`, `new.md`, `status.md`, `undo.md`, or `quit.md` is unreachable in `chat`. An unknown command is not sent to the model:

```text
? unknown command /nosuch; try /help
```

The front-matter keys `allowed-tools` and `model` are parsed but not applied by the binary, as for skills. Commands are also read from `.claude/commands/`.

## Agents

The model can hand a self-contained task to a sub-agent through the `task` tool. The sub-agent starts with an empty conversation, works with its own tools, and only its final message comes back. Four are built in:

| Name | Tools | Use |
| --- | --- | --- |
| `explore` | read-only | Find where and how something is implemented. |
| `general` | all | A self-contained multi-step task. |
| `plan` | read-only | Produce an implementation plan before any edits. |
| `review` | read-only | Review a change for defects. |

Add your own with a file in `.harness/agents/`:

```markdown
---
name: auditor
description: Audits dependencies for known problems. Use before adding a dependency.
tools: read_file, search_content, glob
---

You audit dependencies. Report findings as a list.
```

| Front-matter key | Meaning |
| --- | --- |
| `name` | Lowercase letters, digits, `-`, `_`. Defaults to the file name. |
| `description` | Tells the delegating model when to choose this agent. Write it for that reader. |
| `tools` | Comma-separated allow-list of tool names. An entry may end in `*` (`mcp__github__*`). Omitted, or `*`, means every tool. Names that do not exist are dropped. |
| `model` | Parsed, but **not applied**: sub-agents always run on the session's model. |

The body is the sub-agent's system prompt and must not be empty.

The `task` tool's description, as the model sees it, then lists five agents:

```text
Agents:
- auditor: Audits dependencies for known problems. Use before adding a dependency.
- explore: Read-only codebase exploration. Use to find where something is implemented, …
- general: General-purpose agent with every tool. Use for a self-contained, multi-step task …
- plan: Read-only software architect. Use to turn a goal into a concrete, ordered implementation plan …
- review: Read-only code reviewer. Use after changes are made to check the diff for bugs, …
```

What to know:

- **The tool list is enforced.** A scripted `auditor` that tried `write_file` got `unknown tool: write_file`.
- **Agents are listed alphabetically, and a `task` call that names no agent gets the first one.** With `auditor` defined, an unqualified delegation goes to `auditor`, not to `explore`. If that is not what you want, name your agent so that it sorts later.
- A file with the name of a built-in replaces it.
- Sub-agents share the parent's permission mode, rules, session approvals, and undo checkpoint, and cannot delegate further. Their token usage is added to the parent's.
- A custom agent whose tools all only read may take 60 steps; any other custom agent, 100.
- A sub-agent's conversation is stored as its own session. `harness sessions --all` shows them.
- `--no-subagents` or `"subagents": false` removes the `task` tool entirely.

Agents are also read from `.claude/agents/`.

## Hooks

A hook is a shell command that Harness runs at a fixed point in a run. It can observe, add context, change a tool's arguments, or stop something from happening. Instructions ask the model to behave; hooks make sure.

Hooks live in `hooks.json` in the data directory (yours; they always run) and `.harness/hooks.json` in the workspace (the project's; they run only once the project is in your [`trusted_projects`](configuration.md#project-trust)). When an untrusted project has a hooks file, Harness says so and carries on without it:

```text
note: this project defines hooks in .harness/hooks.json; they are disabled until you add the project to `trusted_projects` in /tmp/demo/data/settings.json
```

### Configuration

```json
{
  "hooks": {
    "PreToolUse": [
      {
        "matcher": "write_file|edit_file|multi_edit|apply_patch|delete_file|move_file",
        "hooks": [
          { "type": "command", "command": "\"$HARNESS_PROJECT_DIR\"/.harness/hooks/protect-paths.py", "timeout": 10 }
        ]
      }
    ],
    "Stop": [
      { "hooks": [{ "type": "command", "command": "./scripts/check.sh", "timeout": 300 }] }
    ]
  }
}
```

- `matcher` selects tool names. Omitted, empty, or `*` matches every tool. Names joined with `|`, with `*` and `?` wildcards, are globs (`read_*|git_status`); anything else is a regular expression. The whole name must match.
- `timeout` is in seconds: 60 by default, 600 at most.
- The command runs through `/bin/sh -c`, in the workspace directory.

### Events

The binary fires four events:

| Event | When | Matcher applies to | What a hook can do |
| --- | --- | --- | --- |
| `PreToolUse` | Before each tool call, ahead of the permission check | tool name | block the call, force a prompt, approve it, rewrite its arguments |
| `PostToolUse` | After each tool call | tool name | append text to the result the model sees |
| `UserPromptSubmit` | When a prompt starts a run | (all) | add context beside the prompt, or reject the prompt |
| `Stop` | When the model has finished and the run is about to end | (all) | send the model back to work with a reason |

> `hooks.json` also accepts `SessionStart`, `SubagentStop`, `PreCompact`, and `Notification`, and the crate documentation describes them. The `harness` binary never fires them: a hook under any of those keys is loaded without complaint and never runs. See [known issues](KNOWN_ISSUES.md#four-hook-events-are-accepted-but-never-fire).

Sub-agents go through the same hooks. A sub-agent's task arrives as `UserPromptSubmit` and its finish as `Stop`, each carrying the sub-agent's own `session_id`. A `Stop` hook that runs your test suite therefore also runs every time a sub-agent finishes; the [example](#block-stopping-until-tests-pass) below guards against that.

### What a hook receives

One JSON object on standard input. These were captured from a real run:

```json
{"cwd":"/tmp/demo/ws","hook_event_name":"UserPromptSubmit","project_dir":"/tmp/demo/ws","prompt":"go","session_id":"ses_20903d2958544d86a1582b66d574b3b7"}
```

```json
{"cwd":"/tmp/demo/ws","hook_event_name":"PreToolUse","project_dir":"/tmp/demo/ws","session_id":"ses_20903d2958544d86a1582b66d574b3b7","tool_input":{"path":"notes.txt"},"tool_name":"read_file"}
```

```json
{"cwd":"/tmp/demo/ws","hook_event_name":"PostToolUse","project_dir":"/tmp/demo/ws","session_id":"ses_20903d2958544d86a1582b66d574b3b7","tool_input":{"path":"notes.txt"},"tool_name":"read_file","tool_response":{"is_error":false,"output":"     1\thello"}}
```

```json
{"cwd":"/tmp/demo/ws","hook_event_name":"Stop","project_dir":"/tmp/demo/ws","session_id":"ses_20903d2958544d86a1582b66d574b3b7","stop_hook_active":false}
```

`stop_hook_active` is `true` when the run is already continuing because a `Stop` hook blocked it earlier.

The environment is Harness's own, **including your API keys**, plus `HARNESS_PROJECT_DIR`, `CLAUDE_PROJECT_DIR` (the same value), and `HARNESS_HOOK_EVENT`. This differs from the commands the agent runs, which have credential-like variables removed. A hook is your program or one from a project you trusted; treat it accordingly.

### What a hook returns

| Exit status | Effect |
| --- | --- |
| `0` | Continue. Standard output may carry a JSON decision (below). |
| `2` | **Block.** Standard error becomes the reason. |
| anything else | A warning on Harness's standard error; the action proceeds. |

What "block" means depends on the event:

| Event | Exit 2 |
| --- | --- |
| `PreToolUse` | The tool does not run. The model gets `Blocked by a hook: <stderr>`. |
| `PostToolUse` | The tool has already run. `[hook] <stderr>` is appended to its result. |
| `UserPromptSubmit` | The run does not start. `harness run` exits `1` with `error: the prompt was blocked by a hook: <stderr>`. |
| `Stop` | The run continues, with `<stderr>` delivered to the model as a user message. |

On exit `0`, standard output may be a JSON object:

```json
{
  "decision": "approve",
  "reason": "scratch file",
  "additionalContext": "Generated files live in gen/.",
  "updatedInput": { "path": "src/lib.rs", "content": "…" }
}
```

| Field | Effect |
| --- | --- |
| `decision: "block"` (or `"deny"`) | Same as exit 2, with `reason` as the message. |
| `decision: "ask"` | `PreToolUse` only. Forces an approval prompt, even in `auto` mode. Without a terminal the call is refused: `Permission denied: a hook asked: touches a.txt, and this run is non-interactive …` |
| `decision: "approve"` (or `"allow"`) | `PreToolUse` only. Skips the approval prompt the mode would have shown. It does **not** override a deny rule or plan mode. |
| `additionalContext` | Text for the model: beside the prompt (`UserPromptSubmit`) or appended to the tool result (`PostToolUse`). |
| `updatedInput` | `PreToolUse` only. Replaces the tool's arguments. Permission rules are then checked against the **new** arguments, so a rewrite cannot dodge a deny rule. |

For `UserPromptSubmit`, plain non-JSON output is itself treated as `additionalContext`.

### Hooks fail open

A hook that breaks does not block anything:

| Problem | What happens |
| --- | --- |
| The hook times out | It is killed; ``WARN hook warning warning="hook `sleep 5` timed out and was killed"``; the action proceeds. |
| It exits with a status other than 0 or 2 | ``WARN hook warning warning="hook `…` exited with status 1: lint config missing"``; the action proceeds. |
| It prints invalid JSON on exit 0 | `… printed invalid JSON, which was ignored`; the action proceeds. |
| `hooks.json` is not valid JSON | ``extensions: error: …/hooks.json:1: hooks ignored: invalid JSON: …``; **no hooks run at all**. |
| An event name is misspelled | ``extensions: warning: …/hooks.json: unknown hook event `PreToolUze` ignored; known events: …``; that entry never runs. |

If a hook is a guard, make it fail closed itself: exit `2` on any error it does not understand, and give it a generous timeout. And read the `extensions:` lines Harness prints at startup after you edit `hooks.json`.

### Limits

- Several hooks matching one event run in parallel. The strongest decision wins: block, then ask, then approve.
- Each stream of a hook's output is kept up to 64 KiB.
- A run can be extended by `Stop` hooks at most three times. After the third, the next attempt to stop succeeds whatever the hook says. With a hook that always blocks, a run scripted to answer "one", "two", "three", "four" finished with `"response": "four"` and `"steps": 4`.
- Hooks run in every interface, including `harness run --json` and `harness serve`.

## Hook examples

The four scripts below are in [`examples/hooks`](../../examples/hooks/README.md), ready to copy, with a `hooks.json` that wires them up. Each was run end to end through the binary; the transcripts are from one scripted session in a trusted copy of that directory.

### Block writes to a path

[`protect-paths.py`](../../examples/hooks/.harness/hooks/protect-paths.py) is a `PreToolUse` hook for the edit tools. It collects every path the call would touch, including the files named inside an `apply_patch` payload, normalises each one, and exits 2 if any matches a protected pattern.

This closes the gaps that [deny rules leave](permissions.md#limits-of-deny-rules): a patch that adds `config/prod.env` is caught, and so is any spelling of a protected path, because the hook compares the path the tool will resolve.

```text
● write_file .env
  └ failed in 0 ms
    Blocked by a hook: .env is protected in this project and must not be changed by the agent. Leave it as it is and tell the user what change is needed.
● write_file ./secrets/a.txt
  └ failed in 0 ms
    Blocked by a hook: ./secrets/a.txt is protected in this project and must not be changed by the agent. Leave it as it is and tell the user what change is needed.
● apply_patch {"patch":"*** Begin Patch\n*** Add File: config/prod.env\n+SECRET=1\n*** End Patch"}
  └ failed in 0 ms
    Blocked by a hook: config/prod.env is protected in this project and must not be changed by the agent. Leave it as it is and tell the user what change is needed.
```

It guards the edit tools only. A shell command can still write the file (`echo x > .env`); use the [sandbox](sandbox.md) or a `PreToolUse` hook on `bash` if that matters. The script protects `.harness/hooks.json` and its own directory, so the agent cannot edit its way past it with the file tools.

### Run a formatter after edits

[`format-after-edit.py`](../../examples/hooks/.harness/hooks/format-after-edit.py) is a `PostToolUse` hook. It formats each file the call wrote, using whichever formatter is installed for the file's type, and tells the model when the text on disk changed.

The scripted model wrote `pub fn add(a:i32,b:i32)->i32{a+b}` to `src/lib.rs`. The tool result it got back:

```text
Created src/lib.rs (1 line, 34 B)

src/lib.rs was reformatted by rustfmt; re-read it before editing it again.
```

and the file afterwards:

```rust
pub fn add(a: i32, b: i32) -> i32 {
    a + b
}
```

The note matters. Without it, the model's next `edit_file` would search for text that is no longer there.

### Block stopping until tests pass

[`require-tests.sh`](../../examples/hooks/.harness/hooks/require-tests.sh) is a `Stop` hook. It runs the command given as its arguments and exits 2 with the tail of the output if the command fails.

```json
{ "type": "command", "command": "\"$HARNESS_PROJECT_DIR\"/.harness/hooks/require-tests.sh cargo test --quiet", "timeout": 300 }
```

In the scripted session the model said "I am done." while the test command was failing. The hook's message came back as the next user message, the model made the fix, and its second attempt to stop went through:

```text
[assistant] I am done.
[user] The tests fail (`./run-tests.sh` exited with status 1). Fix them before finishing.
    Last lines of the output:
    FAILED: answer.txt should contain 42
[tool] Created answer.txt (1 line, 2 B)
[assistant] Now the tests pass.
```

Two details in the script are worth keeping if you write your own. It skips the suite when `git status` reports a clean tree, because `Stop` also fires for read-only sub-agents and for runs that changed nothing. And it sets a `timeout` well above the 60-second default, because a test suite that times out is treated as a warning and the run stops anyway.

### Add context on prompt submit

[`add-context.sh`](../../examples/hooks/.harness/hooks/add-context.sh) is a `UserPromptSubmit` hook. Whatever it prints is delivered to the model as a second user message next to the prompt:

```text
[user] add an add function
[user] Repository state when this prompt was sent:
    - branch: main
    - working tree: clean
```

Keep such context short. It is added to every prompt, including each sub-agent's task.

## Checking what the model actually receives

Extensions are easy to get subtly wrong, and the agent does not tell you what it was given. Three ways to look:

- Startup diagnostics on standard error (`extensions: …`) name every file that was skipped or cut.
- `harness show SESSION` prints a session's messages, including hook-added context and skill bodies.
- `/help` in `harness chat` lists the custom commands that were found.

To see the system prompt itself, point Harness at an endpoint you control that logs what it receives: set `OPENAI_COMPATIBLE_BASE_URL` to it and run with `-m openai-compatible/any-name`. That is how the prompt excerpts on this page were captured.
