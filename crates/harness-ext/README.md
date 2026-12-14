# harness-ext

The extensibility layer for Harness: the files a user or a project writes to
customise the agent, and the code that finds and interprets them.

| Kind | What it is | Where it lives |
| --- | --- | --- |
| [Instructions](#instructions) | Standing guidance added to the system prompt | `AGENTS.md`, `CLAUDE.md`, `HARNESS.md`, `.harness/rules/*.md` |
| [Skills](#skills) | Instruction bundles loaded on demand | `.harness/skills/<name>/SKILL.md` |
| [Commands](#custom-slash-commands) | Prompt templates run as `/name` | `.harness/commands/**/*.md` |
| [Agents](#agents) | Roles for sub-agents | `.harness/agents/*.md` |
| [Hooks](#hooks) | Shell commands run at lifecycle events | `.harness/hooks.json` |

This crate is a library with no global state. Every directory and environment
variable is passed in, so everything is testable against temporary
directories. A file that cannot be used is skipped and reported as a
`Diagnostic` with its path and line; it never stops a session from starting.

## Loading everything

```rust
use harness_ext::{ExtEnv, ExtensionSet};

let env = ExtEnv::from_process();
let set = ExtensionSet::load(workspace, None, &env).await;

for diagnostic in &set.diagnostics {
    eprintln!("{diagnostic}"); // "error: .harness/skills/x/SKILL.md:1: front matter ... never closed"
}

let extra_system_prompt = set.system_prompt_sections(); // instructions + skill index
let skill_tool = set.skill_tool();                      // register with the ToolRegistry
let hooks = set.hook_runner(trusted_fingerprint);       // see "Trust" below
```

`ExtensionSet::load(workspace, user_dir, env)` loads the five kinds
concurrently. Use `ExtensionSet::load_with(LoadOptions { .. }, env)` when the
session's current directory is below the workspace root or you need different
instruction budgets.

### Directories and precedence

Two places are searched:

- the **project**: the workspace root;
- the **user directory**: the `user_dir` argument, else `$HARNESS_HOME`, else
  `$HOME/.harness`.

For skills, commands, and agents, when two definitions share a name the
project wins over the user directory, and within the project `.harness/` wins
over the compatibility directories. The loser is reported as an `info`
diagnostic ("is shadowed by ..."), so nothing disappears silently.

Project files must resolve inside the workspace. A symlink in a cloned
repository that points outside it is refused. Files in the user directory may
link anywhere, since that directory is the user's own.

## Front matter

Skills, commands, and agents are markdown files that may start with metadata
between two `---` lines:

```markdown
---
name: review
description: Use when: reviewing a change before merge   # colons in values are fine
allowed-tools: read_file, git_diff, run_command(cargo test:*)
tags:
  - quality
  - "needs: quoting"
notes: >
  Folded text continues
  over several lines.
---

The body starts here.
```

The parser accepts the YAML subset these files use in practice: plain and
quoted scalars, `# comments`, indented continuation lines, inline lists
(`[a, b]`), block lists (`- a`), and `|` / `>` block scalars. It is
deliberately more forgiving than YAML about unquoted `: ` inside a value.
Nested mappings are preserved as raw text. A list-valued key also accepts a
comma-separated string; commas inside parentheses do not split.

A file with no front matter is all body. Front matter is limited to 16 KiB and
256 lines. Errors name the file and line.

## Instructions

Instruction files are composed into one system-prompt section, from general to
specific:

1. the user directory: `AGENTS.md`, `CLAUDE.md`, `HARNESS.md`, then
   `rules/*.md` in name order;
2. the workspace root, then each directory on the way down to the current
   directory: the same three files, then `.harness/rules/*.md` in name order.

Later files are more specific and take precedence when they conflict. Sibling
directories and directories below the current one do not apply. A file
reachable twice (for example `CLAUDE.md` symlinked to `AGENTS.md`) is included
once.

### Imports

A line consisting of `@import <path>` is replaced by that file's contents:

```markdown
# Project guide

@import docs/style.md
@import docs/testing.md
```

- The path is relative to the file containing the directive.
- Imports may nest five levels deep. Cycles and repeats are detected and
  skipped.
- Imports from a project file must stay inside the workspace; imports from a
  user file must stay inside the user directory. Absolute paths, `..` escapes,
  and symlinks that lead outside are refused.
- Directives inside fenced code blocks are left as text.
- A skipped import leaves an HTML comment in its place saying why, and
  produces a diagnostic with the line number.

### Budgets

Defaults (`InstructionLimits`): 64 KiB per file, 256 KiB in total, 64 files
including imports, 32 rule files per directory. Files that are not valid UTF-8
are reported and skipped. The rendered section marks any truncation.

### Rendered form

```markdown
# Instructions

The files below are standing instructions from the user and the project. ...

## user: AGENTS.md

Prefer small commits.

## project: services/api/AGENTS.md

Run `make api-test` before finishing.
```

## Skills

A skill is a directory with a `SKILL.md` and, optionally, other files:

```
.harness/skills/pdf/
├── SKILL.md
├── REFERENCE.md
└── scripts/extract.py
```

```markdown
---
name: pdf
description: Extract text and tables from PDF files. Use when the user mentions a PDF.
allowed-tools: read_file, run_command(python3:*)
model: claude-sonnet-5-5
---

# Working with PDFs

Run `scripts/extract.py <file>` to get the text ...
```

| Key | Required | Meaning |
| --- | --- | --- |
| `name` | no | Lowercase letters, digits, `-`, `_`; at most 64 bytes. Defaults to the directory name. |
| `description` | yes | When to use the skill. This is all the model sees until it loads the skill. Capped at 1024 bytes. |
| `allowed-tools` | no | Tools the skill asks to be allowed while active. |
| `model` | no | Model the skill asks to run under. |

Searched, highest precedence first: `.harness/skills/`, `.claude/skills/`,
`.agents/skills/` in the workspace, then `skills/` in the user directory.

**Progressive disclosure.** `SkillCatalog::render_index(max_bytes)` produces
the only part that goes in the system prompt: one line per skill with its name
and a one-line description, within a byte budget (8 KiB by default). Skills
that do not fit are counted on a final line rather than dropped silently.

The `skill` tool (`SkillTool`, a `harness_tools::Tool`) takes `{"name": "pdf"}`
and returns the skill's body, its directory, and the relative paths of its
bundled files, which the model can then read with the ordinary file tools.
`SkillCatalog::load(name)` is the same operation as a function.

Limits: 256 skills, 64 KiB per `SKILL.md`, 200 bundled files listed, 4
directory levels.

`allowed-tools` and `model` are surfaced as data; enforcing them is the
runtime's decision.

## Custom slash commands

A markdown file is a prompt template. Its path gives the command its name:

| File | Command |
| --- | --- |
| `.harness/commands/review.md` | `/review` |
| `.harness/commands/frontend/review.md` | `/frontend:review` |

```markdown
---
description: Review a pull request
argument-hint: <pr-number> [focus]
allowed-tools: git_diff, read_file
model: claude-opus-5-5
---

Review pull request #$1, focusing on $2.

Follow the conventions in @docs/review-checklist.md.

Full request: $ARGUMENTS
```

| Key | Meaning |
| --- | --- |
| `description` | Shown in command lists. Defaults to the first line of the body. |
| `argument-hint` | Shown after the name as a hint for what to type. |
| `allowed-tools` | Tools the command asks to be allowed while it runs. |
| `model` | Model the command asks to run under. |

Searched, highest precedence first: `.harness/commands/`, `.claude/commands/`
in the workspace, then `commands/` in the user directory. Sub-directories nest
up to four levels; each path segment must be lowercase letters, digits, `-`,
or `_`.

### Expansion

`CommandCatalog::expand(name, arguments, workspace)` returns the prompt to
send as a user message. `expand_input("/review 42 security", workspace)`
parses a typed line and returns `None` if it is not one of these commands.

- `$ARGUMENTS` is the whole argument string.
- `$1` to `$9` are positional arguments, split the way a shell splits words:
  whitespace separates, `'single'` and `"double"` quotes group, `\` escapes.
  Missing ones become empty.
- If the template uses neither, non-empty arguments are appended as
  `ARGUMENTS: ...`.
- `@path` attaches that file. It must start a line or follow whitespace or an
  opening bracket, so `user@example.com` is not a reference; references inside
  fenced code blocks are ignored. Each attached file is appended after the
  prompt as `<file path="...">...</file>`.

Substitution is a single pass: text that arrives in an argument is never
expanded again.

**Nothing is executed.** Shell syntax such as `` !`git status` `` or
`$(...)` in a template or an argument stays literal text.

File references are resolved inside the workspace only; absolute paths, `..`
escapes, and symlinks leading outside are refused. Limits: 16 references,
32 KiB per file, 128 KiB in total, 32 KiB of arguments. Anything refused or
truncated is listed in `ExpandedCommand::warnings`.

## Agents

An agent definition is a system prompt with a tool allow-list:

```markdown
---
name: db-migrator
description: Writes and checks SQL migrations. Use for any schema change.
tools: read_file, search_content, write_file, run_command
model: claude-sonnet-5-5
---

You write reversible SQL migrations for this project. Always ...
```

| Key | Meaning |
| --- | --- |
| `name` | Lowercase letters, digits, `-`, `_`. Defaults to the file name. |
| `description` | Tells the delegating model when to use this agent. |
| `tools` | Allow-list of tool names; an entry may end in `*` (`mcp__github__*`). Omitted or `*` means every tool. `[]` means none. |
| `model` | Model to run under. Omitted or `inherit` uses the parent's. |

The body is the system prompt and must not be empty.

Searched, highest precedence first: `.harness/agents/`, `.claude/agents/` in
the workspace, then `agents/` in the user directory. A file-defined agent
replaces a built-in of the same name.

Built-ins:

| Name | Tools | Purpose |
| --- | --- | --- |
| `general` | all | A self-contained multi-step task. |
| `explore` | read-only | Find where and how something is implemented. |
| `plan` | read-only | Produce an implementation plan before editing. |
| `review` | read-only | Review a change for defects. |

"Read-only" is `agents::READ_ONLY_TOOLS`: the listing, reading, search,
repository-map, and git-inspection tools, plus `skill`.

`AgentCatalog::get(name)` returns an `AgentDefinition { name, description,
tools, model, system_prompt, scope, path }`. `ToolAccess::filter(names)`
narrows a registry's tool names to what the agent may use, and
`AgentCatalog::render_index` gives one line per agent for a delegation tool's
description.

## Hooks

Hooks are shell commands that run at fixed points in the agent's lifecycle.
The format is compatible with Claude Code's.

`.harness/hooks.json` in the workspace, `hooks.json` in the user directory:

```json
{
  "hooks": {
    "PreToolUse": [
      {
        "matcher": "write_file|edit_file|apply_patch",
        "hooks": [
          { "type": "command", "command": "\"$HARNESS_PROJECT_DIR\"/.harness/check-paths.sh", "timeout": 10 }
        ]
      }
    ],
    "PostToolUse": [
      { "matcher": "write_file", "hooks": [{ "type": "command", "command": "cargo fmt" }] }
    ],
    "Stop": [
      { "hooks": [{ "type": "command", "command": "./scripts/require-green-tests.sh", "timeout": 120 }] }
    ]
  }
}
```

The outer `"hooks"` wrapper is optional.

### Events

| Event | When | Matcher is tested against |
| --- | --- | --- |
| `PreToolUse` | Before a tool runs | tool name |
| `PostToolUse` | After a tool ran | tool name |
| `UserPromptSubmit` | The user submitted a prompt | (always matches) |
| `SessionStart` | A session starts or resumes | source: `startup`, `resume`, `clear`, `compact` |
| `Stop` | The agent is about to stop | (always matches) |
| `SubagentStop` | A sub-agent is about to stop | agent name |
| `PreCompact` | Before the conversation is compacted | trigger: `manual`, `auto` |
| `Notification` | The agent raises a notification | (always matches) |

### Matchers

Omitted, empty, or `*` matches everything. A pattern made only of name
characters, `|`, `*`, and `?` is a set of globs: `read_*|git_status`.
Anything else is a regular expression: `mcp__.*__write.*`. Either way the
whole name must match.

### What a hook receives

- **Standard input**: one JSON object.

  ```json
  {
    "hook_event_name": "PreToolUse",
    "session_id": "…",
    "cwd": "/work/project/services/api",
    "project_dir": "/work/project",
    "tool_name": "write_file",
    "tool_input": { "path": "src/main.rs", "content": "…" }
  }
  ```

  Event-specific fields: `tool_name`, `tool_input` (tool events);
  `tool_response` (`PostToolUse`); `prompt` (`UserPromptSubmit`); `source`
  (`SessionStart`); `stop_hook_active` (`Stop`, `SubagentStop`); `agent`
  (`SubagentStop`); `trigger` (`PreCompact`); `message` (`Notification`).
  A payload over 1 MiB has its bulky fields replaced by
  `{"truncated": true}`; it is always valid JSON.
- **Working directory**: the project directory.
- **Environment**: exactly the variables in the `ExtEnv` given to the runner,
  plus `HARNESS_PROJECT_DIR`, `CLAUDE_PROJECT_DIR` (same value, for
  compatibility), and `HARNESS_HOOK_EVENT`. The harness's own environment is
  not inherited implicitly.
- **Shell**: `/bin/sh -c <command>` (`cmd /C` on Windows).

### What a hook returns

| Exit status | Meaning |
| --- | --- |
| `0` | Continue. Standard output may carry a JSON decision (below). |
| `2` | **Block.** Standard error is given to the model as the reason. |
| anything else | Non-blocking warning shown to the user; the action proceeds. |

A timeout or a failure to start is also a non-blocking warning.

On exit 0, standard output may be a JSON object:

```json
{
  "decision": "approve",
  "reason": "path is on the allow-list",
  "additionalContext": "Remember: generated files live in gen/.",
  "updatedInput": { "path": "src/lib.rs" }
}
```

| Field | Meaning |
| --- | --- |
| `decision` | `approve` (proceed without asking), `ask` (ask the user), `block` (do not proceed). `allow` and `deny` are accepted as synonyms. |
| `reason` | Why. For `block`, this goes to the model. |
| `additionalContext` | Text to add to the conversation. |
| `updatedInput` | Replacement tool input. Honoured only on `PreToolUse`, only as an object, and never when the outcome is a block. |

Claude Code's `hookSpecificOutput.{permissionDecision, permissionDecisionReason,
additionalContext, updatedInput}` and `{"continue": false, "stopReason": "…"}`
are understood too. For `UserPromptSubmit` and `SessionStart`, plain
(non-JSON) standard output is itself treated as `additionalContext`.

### Execution

`HookRunner::run(&HookInput, &CancellationToken)` returns a `HookOutcome`.

- All matching hooks run **in parallel** (8 at a time by default). A command
  matched by several groups runs once.
- Each hook has its own **timeout**: `timeout` seconds (fractions allowed),
  60 by default, 600 at most.
- **Output is bounded**: 64 KiB per stream is kept; the rest is drained and
  discarded, so a noisy hook never blocks on a full pipe.
- Each hook runs in its own **process group**. A timeout, a cancellation, or
  dropping the `run` future kills the whole group, including anything the
  hook started. If a hook exits but something it started still holds its
  output pipes, that is killed too after a short grace period.
- **Merging is deterministic.** Results are combined in configuration order
  (user hooks, then project hooks, each in file order), never in completion
  order. The strongest decision wins: `block` > `ask` > `approve` > none.
  The reason is the reasons of the hooks that made the winning decision.
  The first `updatedInput` in configuration order is used; a disagreement is
  reported as a warning.
- A **cancelled** run reports `cancelled: true` and no decision.

`HookOutcome` fields: `decision`, `reason`, `additional_context`,
`updated_input`, `warnings`, `cancelled`, and `runs` (one `HookRun` per hook
with its status, duration, and captured output). `is_blocked()` and
`block_feedback()` cover the common case.

### Trust

Project hooks are arbitrary commands that arrive with a repository. **They do
not run until the user has trusted them.**

- `HookConfig::project_fingerprint()` is a SHA-256 over the exact bytes of
  `.harness/hooks.json`.
- `HookConfig::requires_trust(trusted)` / `HookRunner::requires_trust()` are
  true while project hooks exist and the fingerprint the user approved is not
  the current one.
- `HookRunner::trust_project(fingerprint)` enables project hooks only while
  the loaded file has exactly that fingerprint. Any edit to the file changes
  the fingerprint and disables them again until re-approved.

The caller stores approved fingerprints per workspace and shows the user the
file before asking. Hooks in the user directory are the user's own and need
no approval.

The fingerprint covers the configuration file, not the scripts it names. A
hook that runs `./scripts/check.sh` trusts that script as it is at each run,
the same way a `Makefile` target would.

## Diagnostics

```rust
pub struct Diagnostic {
    pub severity: Severity,      // Info | Warning | Error
    pub path: Option<PathBuf>,
    pub line: Option<usize>,     // one-based
    pub message: String,
}
```

- `Error`: a file or entry could not be used.
- `Warning`: something was truncated, defaulted, or ignored.
- `Info`: worth knowing, nothing lost (a shadowed definition).

`Display` renders `severity: path:line: message`.
