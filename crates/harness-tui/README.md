# harness-tui

The interactive terminal interface for Harness: a streaming Markdown transcript, tool
call cards with diffs, a multi-line prompt editor with history and completion, slash
commands, a tool approval modal, and a status bar — built on
[Ratatui](https://ratatui.rs) and [crossterm](https://docs.rs/crossterm).

```console
$ cargo run -p harness-tui -- --provider anthropic --model claude-sonnet-4-5
$ cargo run -p harness-tui                      # offline, scripted mock provider
$ cargo run -p harness-tui -- --session <id>    # resume a session
```

| Flag | Meaning |
| --- | --- |
| `--workspace <dir>` | Workspace for new sessions (default `.`) |
| `--data-dir <dir>` | Harness state directory (default `~/.harness`, or `HARNESS_DATA_DIR`) |
| `--session <id>` | Resume a session and replay its transcript |
| `--provider <mock\|openai\|anthropic>` | Model provider |
| `--model <name>` | Model identifier (or `HARNESS_MODEL`) |
| `--theme <dark\|light\|no-color>` | Colour theme |
| `--context-window <tokens>` | Enables the context usage estimate |
| `--no-mouse` | Leave the mouse to the terminal (native text selection) |

## Keys

### Prompt

| Key | Action |
| --- | --- |
| `Enter` | Send the prompt. While a run is active it is queued and sent when the run ends |
| `Shift+Enter`, `Alt+Enter`, `Ctrl+J` | Insert a new line. A trailing `\` before `Enter` does the same |
| `Esc` | Interrupt the run; otherwise close the popup, then clear the prompt |
| `Ctrl+C` | Interrupt the run; clear the prompt; press again to quit |
| `Ctrl+D` | Quit when the prompt is empty (otherwise delete forward) |
| `Up` / `Down` | Move between lines; at the first/last line, step through prompt history |
| `Ctrl+P` / `Ctrl+N` | Previous / next prompt in history |
| `Left` / `Right`, `Ctrl+B` / `Ctrl+F` | Move by character |
| `Alt+B` / `Alt+F`, `Ctrl+Left` / `Ctrl+Right` | Move by word |
| `Ctrl+A` / `Ctrl+E`, `Home` / `End` | Start / end of line |
| `Ctrl+K` / `Ctrl+U` | Kill to end / start of line |
| `Ctrl+W`, `Alt+Backspace` | Kill the previous word |
| `Alt+D` | Kill the next word |
| `Ctrl+Y` | Yank (paste) the last kill |
| `Tab` | Accept the highlighted completion |

Pasted text is inserted as-is, including line breaks (bracketed paste). `Shift+Enter` is
only distinguishable in terminals that implement the kitty keyboard protocol (kitty,
WezTerm, Ghostty, foot, recent iTerm2 and Alacritty); `Alt+Enter` and `Ctrl+J` work
everywhere.

### Completion

* Type `/` as the first character for the command popup. `Up`/`Down` select, `Tab`
  completes, `Enter` runs a complete command.
* Type `@` anywhere to fuzzy-search workspace files (`.gitignore` is respected, hidden
  files are skipped). `Tab` or `Enter` inserts the path.

### Transcript

| Key | Action |
| --- | --- |
| `PageUp` / `PageDown`, mouse wheel | Scroll |
| `Shift+Up` / `Shift+Down` | Scroll one line |
| `Ctrl+Home` / `Ctrl+End` | Jump to the top / follow the end again |
| `Home` / `End` | The same, while the prompt is empty |
| `Ctrl+O` | Expand or collapse all tool output |
| click on a tool card | Expand or collapse that card |
| `Ctrl+T` | Show or hide the model's thinking |
| `Ctrl+L` | Redraw the screen |
| `Ctrl+Z` | Suspend to the shell (`fg` to return) |

The view follows new output until you scroll up, and resumes following when you return
to the end.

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

## Commands

| Command | Action |
| --- | --- |
| `/help`, `/?` | Show keys and commands |
| `/clear` | Clear the visible transcript (the session and its context are unchanged) |
| `/new` | Start a new session in the same workspace |
| `/sessions`, `/resume` | Pick a stored session to resume (type to filter) |
| `/model [name]` | Show the model, or switch to `name`[^runtime] |
| `/compact [focus]` | Summarise the conversation to free context[^runtime] |
| `/diff` | Show uncommitted changes in the workspace (`git diff HEAD`) |
| `/undo`, `/rewind` | Roll the workspace back to before the latest run; repeat to go further back. Never overwrites edits made after the run |
| `/cost`, `/usage` | Token usage, estimated cost, and context estimate |
| `/copy` | Copy the last response to the clipboard (OSC 52) |
| `/theme [dark\|light\|no-color]` | Switch theme, or cycle |
| `/quit`, `/exit`, `/q` | Exit |

[^runtime]: Runtime-backed. Without a `CommandHandler` that supports it, the command
    reports "not available" instead of failing silently. The `harness-tui` binary wires
    `/undo`; `/compact` and `/model <name>` are waiting on runtime support.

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
* **Estimates.** The context percentage is estimated from the text in the conversation
  (about four characters per token). Cost is shown only when pricing for the model is
  supplied through `TuiOptions::pricing`.

## Embedding

The binary is a thin wrapper around the library entry point:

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
    .with_approval_responder(Arc::new(approvals));
harness_tui::run(agent, session, options).await?;
```

Two traits are the integration seams:

* `CommandHandler` executes runtime-backed commands (`/model <name>`, `/compact`,
  `/undo`). It receives the idle `Session` mutably and returns a `CommandOutcome`
  (`Completed { message, reload }`, `NotAvailable`, or `Failed`).
* `ApprovalResponder` receives an `ApprovalResponse { session_id, call_id, choice }` when
  the user answers an `EventKind::ApprovalRequested`. The modal closes when the runtime
  emits `ApprovalResolved` (or the tool finishes).

## Architecture

| Layer | Modules | Tested with |
| --- | --- | --- |
| Pure state | `state` (reducer over `harness_core::Event`), `input`, `history`, `completion`, `commands`, `approval`, `keys` | plain unit tests |
| Pure rendering | `markdown`, `highlight`, `diff`, `tools`, `text`, `theme`, `transcript`, `ui` | Ratatui's `TestBackend` |
| Async shell | `app`, `terminal`, `undo` | an in-memory store and the scripted provider |

Rendering stays fast on long sessions because `TranscriptView` caches each entry's
wrapped lines against a revision number: a frame re-wraps only entries that changed (or
everything after a resize or theme change), copies only the lines in the viewport, and
re-parses only the unfinished tail of a streaming message. Redraws are coalesced to 60
frames per second and skipped entirely when nothing changed.

The terminal is restored on every exit path: normal return, error, `SIGTERM`/`SIGHUP`,
and panic (through a panic hook).
