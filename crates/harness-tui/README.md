# harness-tui

The interactive terminal interface for Harness: a streaming Markdown transcript, tool
call cards with diffs, sub-agent cards, a pinned task list, a multi-line prompt editor
with history search and completion, slash commands, a tool approval modal, and a status
bar — built on [Ratatui](https://ratatui.rs) 0.30 and
[crossterm](https://docs.rs/crossterm) 0.29.

This crate is a library. The `harness` binary hosts it:

```console
$ harness                                  # the TUI is the default command
$ harness tui --provider mock              # offline, scripted provider
$ harness tui --resume <id> --mode plan    # resume a session, read-only
```

| Host flag | Meaning for the interface |
| --- | --- |
| `--theme <dark\|light\|no-color>` | Colour theme |
| `--no-mouse` | Leave the mouse to the terminal (native text selection) |
| `--mode <plan\|ask\|accept-edits\|auto>` | Starting permission mode (switch later with `Shift+Tab` or `/mode`) |
| `--context-window <tokens>` | The window the context percentage is measured against |
| `--resume <id>`, `--continue` | Open a stored session and replay its transcript |

## What is on screen

```text
❯ fix the range parser                                  a prompt you sent
⚑ hook Remember to run cargo fmt.                       text a hook injected
◈ explore Map the parser  ✓ 41.2s · 7 steps · ↑12.3k ↓950   a sub-agent call
  │ The bug is in parse_range: …                        its report, as Markdown
── context compacted · 42 earlier messages summarised ──────  a compaction
✎ edit_file src/parse.rs  +1 −1  ✓ 4ms                  a tool card with its diff
● Fixed the off-by-one in parse_range.                  the response

 ☰ Tasks 1/3 done · 1 in progress · 1 pending  alt+t to collapse   pinned task list
   ✓ Read the parser
   ▸ Fix the range bug
   ☐ Run the tests
╭ ⠹ working · 12s · esc to interrupt ───────────────────╮
│❯                                                      │   the prompt
╰─────────────────────────── enter queues a follow-up ──╯
 ask  claude-sonnet · 1a2b3c4d · dev/acme (main)   ctx ~18% · ↑18.4k ↓950 · $0.07
```

* **Permission mode.** The status bar leads with the mode the runtime is in: `plan`
  (read-only), `ask`, `accept-edits`, or `auto`, which is drawn in a loud style because
  nothing asks first. `Shift+Tab` cycles it and `/mode [name]` shows or sets it. Both
  act on `agent.permissions()` directly, so a change applies to a run in progress.
* **Task list.** The latest successful `todo_write` (or `todo_read`) result is pinned
  above the prompt as a checklist with pending / in-progress / done counts. It is hidden
  while there are no tasks, collapses to one line with `Alt+T`, `/tasks`, or a click,
  shrinks to one line once everything is done or the screen is short, and shows a window
  around the task in progress when the list is long.
* **Sub-agent cards.** A `task` call shows the agent's name and the description with a
  spinner and elapsed time while it runs. When it finishes, the report is rendered as
  Markdown (eight lines, expandable) and the header gains the steps and tokens it used,
  plus a note if it hit its step or output limit.
* **Compaction.** When the runtime summarises earlier conversation, the summary is not
  shown as a message. A slim `context compacted` divider marks the point; click it (or
  press `Ctrl+O`) to read the summary the model now works from.
* **Hook notes and warnings.** User messages injected by hooks are dim `⚑ hook` notes;
  other runtime warnings are `⚠` notices.
* **Context percentage.** `ctx ~N%` is measured from the model's *view* of the session
  (`harness_runtime::context_view`: the transcript after compaction), with the runtime's
  own token estimator, each time the interface holds the session — at start, after
  every run or runtime command, and after switching sessions. Messages that arrive
  during a run are added to that figure, and a compaction mid-run resets it to the size
  the runtime reports. It is never derived from a run's cumulative usage. `/status` and
  `/cost` say whether the number is measured or a transcript-wide fallback.

## Keys

`?` (with an empty prompt) or `F1` opens the full list. That overlay is generated from
the same key table the key handler dispatches through (`keymap::BINDINGS`), so it cannot
drift from what the keys do; the tables below are a summary.

### Prompt

| Key | Action |
| --- | --- |
| `Enter` | Send the prompt. While a run is active it is queued and sent when the run ends |
| `Shift+Enter`, `Alt+Enter`, `Ctrl+J` | Insert a new line. A trailing `\` before `Enter` does the same |
| `Esc` | Interrupt the run; otherwise close the popup; otherwise press twice to clear the prompt |
| `Ctrl+C` | Interrupt the run; clear the prompt; press again to quit |
| `Ctrl+D` | Quit when the prompt is empty (otherwise delete forward) |
| `Shift+Tab` | Cycle the permission mode: plan → ask → accept-edits → auto |
| `Up` / `Down` | Move between lines; at the first/last line, step through prompt history |
| `Ctrl+P` / `Ctrl+N` | Previous / next prompt in history |
| `Ctrl+R` | Search prompt history backwards (see below) |
| `Left` / `Right`, `Ctrl+B` / `Ctrl+F` | Move by character |
| `Alt+B` / `Alt+F`, `Ctrl+Left` / `Ctrl+Right` | Move by word |
| `Ctrl+A` / `Ctrl+E`, `Home` / `End` | Start / end of line |
| `Ctrl+K` / `Ctrl+U` | Kill to end / start of line |
| `Ctrl+W`, `Alt+Backspace` | Kill the previous word / word part |
| `Alt+D` | Kill the next word |
| `Ctrl+Y` | Yank (paste) the last kill |
| `Tab` | Insert the highlighted completion |
| `?`, `F1` | Help (`?` only while the prompt is empty) |

Pasted text is inserted as-is, including line breaks (bracketed paste); control and
invisible characters are dropped. `Shift+Enter` is only distinguishable in terminals
that implement the kitty keyboard protocol (kitty, WezTerm, Ghostty, foot, recent iTerm2
and Alacritty); `Alt+Enter` and `Ctrl+J` work everywhere.

### History search (`Ctrl+R`)

Type to find the newest prompt containing the text (case is ignored unless you type a
capital). The match is previewed in the editor and the query is shown on its border.

| Key | Action |
| --- | --- |
| `Ctrl+R` / `Ctrl+S` | Older / newer match |
| `Enter`, `Tab` | Put the match in the prompt to edit or send (it is not sent) |
| `Esc`, `Ctrl+G`, `Ctrl+C` | Stop searching and keep the draft |
| any editing key | Take the match, then apply the key |

### Completion

* Type `/` as the first character for the command popup. `Up`/`Down` select, `Tab`
  completes, `Enter` runs a command that is complete or typed in full.
* Type `@` anywhere to fuzzy-search workspace files (`.gitignore` is respected, hidden
  files are skipped). `Tab` or `Enter` inserts the path.

### Transcript

| Key | Action |
| --- | --- |
| `PageUp` / `PageDown`, mouse wheel | Scroll |
| `Shift+Up` / `Shift+Down` | Scroll one line |
| `Alt+Up` / `Alt+Down`, `Ctrl+Up` / `Ctrl+Down` | Jump to the previous / next prompt you sent |
| `Ctrl+Home` / `Ctrl+End` | Jump to the top / follow the end again |
| `Home` / `End` | The same, while the prompt is empty |
| `Ctrl+O` | Expand or collapse all tool output, reports, summaries, and hook notes |
| click | Expand or collapse that card, divider, or note; on the task list, collapse it |
| `Alt+T` | Collapse or expand the task list |
| `Ctrl+T` | Show or hide the model's thinking |
| `Ctrl+L` | Redraw the screen |
| `Ctrl+Z` | Suspend to the shell (`fg` to return) |

The view follows new output until you scroll up, and resumes following when you return
to the end. A scrolled-up view is anchored to the entry at its top, so it stays put when
the terminal is resized.

### Approval modal

When a tool call needs permission, a modal shows the tool, why approval is needed, and
what it would do (a diff for file edits, the arguments otherwise).

| Key | Action |
| --- | --- |
| `Up` / `Down`, `Tab` | Select |
| `Enter` | Confirm the selection |
| `1`–`4` | Choose directly |
| `y` / `a` | Allow once / allow for the session |
| `n`, `Esc` | Deny |
| `4` | Deny and type what the model should do instead |

"Allow for the session" is remembered as a session grant: see `/permissions`.

## Commands

| Command | Action |
| --- | --- |
| `/help`, `/?` | Show commands and keys |
| `/clear` | Clear the visible transcript (the session and its context are unchanged) |
| `/new` | Start a new session in the same workspace |
| `/sessions`, `/resume` | Pick a stored session: title, age, message count. Type to search (every word must match the title, the detail, or the id). Sub-agent sessions are not listed |
| `/fork` | Copy this session and its history, and continue in the copy |
| `/export [markdown\|json]` | Write the transcript to `harness-session-<id>.md` or `.json` in the workspace and report the path |
| `/status` | Model, mode, session id, workspace, token usage, cost, context, and session grants |
| `/permissions [clear]` | List the approvals remembered for this session, or forget them |
| `/mode [plan\|ask\|accept-edits\|auto]` | Show or switch the permission mode |
| `/model [name]` | Show the model, or switch to `name`[^runtime] |
| `/tasks`, `/todos` | Collapse or expand the task list |
| `/compact [focus]` | Summarise the conversation to free context[^runtime] |
| `/diff` | Show uncommitted changes in the workspace (`git diff HEAD`) |
| `/undo`, `/rewind` | Roll the workspace back to before the latest run; repeat to go further back. Never overwrites edits made after the run |
| `/cost`, `/usage` | Token usage, estimated cost, and context |
| `/copy [code]` | Copy the last response, or with `code` its last fenced code block, to the clipboard (OSC 52) |
| `/theme [dark\|light\|no-color]` | Switch theme, or cycle |
| `/quit`, `/exit`, `/q` | Exit |

[^runtime]: Runtime-backed. Without a `CommandHandler` that supports it, the command
    reports "not available" instead of failing silently. The `harness` binary wires
    `/undo`; `/compact` and `/model <name>` are waiting on runtime support.

`/export` never overwrites: a second export is written to `…-2.md`, and so on. The file
is created readable only by its owner, because a transcript can contain anything the
session saw; nothing is redacted. Strings too large to inline are written to a sibling
`….artifacts` directory under the names the transcript refers to them by.

**Custom commands.** A host can supply its own slash commands (for example prompt
templates from `.harness/commands`) through `TuiOptions::with_custom_commands`. They are
listed in the completion popup and in `/help`, and a submitted line is expanded into a
prompt that runs, or queues behind an active run. Built-in names take precedence.

## Themes

`dark` (default), `light`, and `no-color`, which uses only bold, dim, italic, underline,
and reverse video. Selection order: `--theme`, then `NO_COLOR` (any non-empty value
selects `no-color`), then `HARNESS_THEME`. `/theme` switches at runtime. Every colour in
the interface comes from the `Theme` struct.

## Notes

* **Mouse and selection.** Capturing the mouse disables the terminal's own text
  selection. Hold `Shift` (`Option` in iTerm2 and Terminal.app) while dragging to select
  natively, use `/copy`, or start with `--no-mouse`.
* **Clipboard.** `/copy` uses the OSC 52 escape sequence, so it works over SSH. In tmux,
  enable `set -g set-clipboard on`.
* **History.** Prompts are saved to `<data-dir>/tui-history.jsonl` (owner-readable only,
  the newest 1,000 kept).
* **Cost.** Shown only when pricing for the model is supplied through
  `TuiOptions::pricing`.

## Untrusted text

Everything the model, a tool, a hook, or the repository supplies is sanitised before it
is drawn:

* Escape sequences are removed whole — CSI (colours, cursor movement, erase), OSC
  (titles, hyperlinks, clipboard writes), DCS/APC/PM/SOS strings, short escapes, and
  their C1 forms — so the terminal never interprets them and no residue such as `[31m`
  is left. An unterminated sequence ends with its line instead of swallowing later
  output. Other control characters are dropped; tabs become spaces.
* Bidirectional overrides and isolates, zero-width spaces, and other invisible format
  characters are removed, so text is always displayed in the order it is stored. The
  zero-width joiner and non-joiner are kept for emoji and scripts that need them.
* One logical line of tool output or diff is shown in at most three rows (forty when
  expanded) followed by a count of what was left out, so a megabyte of minified output
  is a small card. The cost of drawing it depends on what is shown, not on its length.
* Tool output is kept up to 256 KiB per call and notices up to 16 KiB.

## Embedding

```rust,ignore
use std::sync::Arc;
use harness_tui::{ChannelApprovalResponder, CheckpointCommands, TuiOptions};

let (approvals, decisions) = ChannelApprovalResponder::channel();
// Hand `decisions` (an `UnboundedReceiver<ApprovalResponse>`) to the runtime.
let options = TuiOptions::default()
    .with_data_dir(data_dir.clone())
    .with_pricing(pricing)
    .with_context_window(Some(200_000))
    .with_command_handler(Arc::new(CheckpointCommands::new(data_dir.join("checkpoints"))))
    .with_custom_commands(Arc::new(my_commands))   // optional
    .with_approval_responder(Arc::new(approvals));
harness_tui::run(agent, session, options).await?;
```

Three traits are the integration seams:

* `CommandHandler` executes runtime-backed commands (`/model <name>`, `/compact`,
  `/undo`). It receives the idle `Session` mutably and returns a `CommandOutcome`
  (`Completed { message, reload }`, `NotAvailable`, or `Failed`).
* `ApprovalResponder` receives an `ApprovalResponse { session_id, call_id, choice }` when
  the user answers an `EventKind::ApprovalRequested`. The modal closes when the runtime
  emits `ApprovalResolved` (or the tool finishes).
* `CustomCommands` supplies host-defined slash commands:

  ```rust,ignore
  pub trait CustomCommands: Send + Sync {
      /// `(name, description)` pairs, names without the slash.
      fn list(&self) -> Vec<(String, String)>;
      /// The prompt for a submitted line such as `/review src/lib.rs`. `None` means the
      /// line names no custom command; `Err` says why it could not be expanded.
      fn expand(&self, line: &str) -> Option<Result<String, String>>;
  }
  ```

  `list` is read at start, after switching sessions, and when a listed command turns out
  to be gone. `expand` is called on the event loop and should not block. A failure is
  shown as an error and the typed line is handed back to the editor.

The permission mode and session grants are read from and written to
`agent.permissions()`; no option is needed for them.

## Architecture

| Layer | Modules | Tested with |
| --- | --- | --- |
| Pure state | `state` (reducer over `harness_core::Event`), `input`, `history`, `completion`, `commands`, `approval`, `keymap` (the key table), `keys` | plain unit tests |
| Pure rendering | `markdown`, `highlight`, `diff`, `tools`, `text`, `theme`, `transcript`, `ui` | Ratatui's `TestBackend` |
| Async shell | `app`, `terminal`, `undo` | an in-memory store and the scripted provider |

Rendering stays fast on long sessions because `TranscriptView` caches each entry's
wrapped lines against a revision number and wraps lazily:

* A frame re-wraps only entries that changed, copies only the lines in the viewport, and
  re-parses only the unfinished tail of a streaming message.
* After a resize, a theme change, or a toggle, what is on screen is re-wrapped at once
  and everything else at most 1,000 entries (or 512 KiB of text) per frame, keeping its
  previous height until its turn. A 50,000-entry session costs a few milliseconds per
  frame during a resize drag instead of a full re-wrap for every step, and settles in
  the background in under a second.
* Wrapped lines of off-screen entries are dropped beyond 8,000 lines; heights are kept.

Redraws are coalesced to 60 frames per second and skipped entirely when nothing changed.

The terminal is restored on every exit path: normal return, error, `SIGTERM`/`SIGHUP`,
and panic (through a panic hook). The screen is cleared without querying the terminal
(`terminal::repaint`), so the interface also runs where nothing answers such queries.

## Development

```console
$ cargo test -p harness-tui
$ cargo clippy -p harness-tui --all-targets -- -D warnings
```

Besides unit tests per module, `tests/screen.rs` drives the public API end to end
(events in, terminal cells out): a full conversation, themes, live versus resumed
rendering, hostile text through every kind of entry and overlay, every mode of the
interface at every size from 0×0 upwards, a 600-step resize storm, and odd Unicode with
megabyte-long lines.

To watch it against the real binary without a model, script the mock provider:

```console
$ echo '[{"tool_calls":[{"name":"todo_write","arguments":{"todos":[{"id":"1","content":"Read the readme","status":"in_progress"}]}}]},{"text":"Done."}]' > /tmp/script.json
$ HARNESS_MOCK_SCRIPT=/tmp/script.json harness tui --provider mock
```
