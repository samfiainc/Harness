# The terminal UI

`harness` with no arguments, or `harness tui`, opens the full-screen interface: a scrolling transcript with rendered Markdown and tool cards, a prompt editor at the bottom, and a status bar.

The key and command tables on this page were checked against the key handler in `crates/harness-tui/src/keys.rs` and the command table in `crates/harness-tui/src/commands.rs`. The screens were captured from the real binary running in a 110-column pseudo-terminal with the scripted provider.

## Starting

```sh
harness tui
harness tui --mode accept-edits --sandbox workspace
harness tui --continue                 # reopen the latest session for this directory
harness tui --theme light --no-mouse
```

`harness tui` takes every agent option that `run` and `chat` take, plus:

| Flag | Meaning |
| --- | --- |
| `--theme dark\|light\|no-color` | Colour theme. Without it: `no-color` if `NO_COLOR` is set, else `HARNESS_THEME`, else `dark`. |
| `--no-mouse` | Do not capture the mouse, so the terminal's own text selection keeps working. |

It needs a terminal on both standard input and standard output; otherwise it exits with ``the terminal UI needs a terminal; use `harness run "task"` in scripts``.

A bare `harness` cannot take agent flags (`harness --mode plan` is an error; write `harness tui --mode plan`). It does read `HARNESS_MODEL`, `HARNESS_PROVIDER`, `HARNESS_MODE`, and your settings files, exactly as `harness tui` does.

## The screen

```text
❯ update the notes

● I will update the notes.

✎ edit_file notes.txt  +1 −1  ✓ 18ms
    -hello
    +hello, world

● Updated notes.txt.

╭────────────────────────────────────────────────────────────────────────────────────────────────────────────╮
│❯ Ask Harness anything                                                                                      │
╰─────────────────────────────────────────────────── enter send · shift+enter newline · / commands · @ files ╯
 mock · c248394a · tui2/ws (main)                                                             ctx ~0% · ↑0 ↓0
```

- `❯` lines are your prompts; `●` lines are the model's text.
- Each tool call is a card: an icon, the tool and its subject, a diff summary for edits, and `✓` with the duration or `✗` on failure. Click a card, or press `Ctrl+O`, to expand its output.
- The status bar shows the model, the short session id, the workspace with its git branch, an estimate of how full the context window is, and tokens sent (`↑`) and received (`↓`).

The context figure is an estimate from the length of the conversation (about four characters per token), not the provider's count.

## Keys

### Sending and stopping

| Key | Action |
| --- | --- |
| `Enter` | Send the prompt. If a completion popup is open, accept the highlighted item first. |
| `Shift+Enter`, `Alt+Enter`, `Ctrl+J` | Insert a new line. |
| `\` then `Enter` | Also a new line: a trailing backslash before the cursor is replaced by a line break. |
| `Esc` | While a run is active: interrupt it. Otherwise: close the popup, or clear the prompt. |
| `Ctrl+C` | While a run is active: interrupt it; again while it is stopping: quit. Idle with text in the prompt: clear it. Idle and empty: quit. |
| `Ctrl+D` | Quit when the prompt is empty; otherwise delete the character under the cursor. |

`Shift+Enter` can only be told apart from `Enter` in terminals that implement the kitty keyboard protocol (kitty, WezTerm, Ghostty, foot, recent iTerm2 and Alacritty). `Alt+Enter`, `Ctrl+J`, and the backslash work everywhere.

**Typing while a run is active queues the prompt.** The prompt box is titled with what the run is doing and its hint changes to `enter queues a follow-up`. A queued prompt is sent as a new run when the current one finishes; it does not interrupt or redirect the run in progress. To redirect, interrupt with `Esc` and send the new instruction.

### Editing the prompt

| Key | Action |
| --- | --- |
| `Left` / `Right`, `Ctrl+B` / `Ctrl+F` | Move by character. |
| `Ctrl+Left` / `Ctrl+Right`, `Alt+Left` / `Alt+Right`, `Alt+B` / `Alt+F` | Move by word. |
| `Home` / `End`, `Ctrl+A` / `Ctrl+E` | Start / end of the line. (`Home` and `End` scroll the transcript when the prompt is empty.) |
| `Up` / `Down` | Move between lines of a multi-line prompt; from the first or last line, step through prompt history. |
| `Ctrl+P` / `Ctrl+N` | Previous / next prompt in history. |
| `Backspace`, `Ctrl+H` | Delete the character before the cursor. |
| `Delete` | Delete the character under the cursor. |
| `Ctrl+W` | Delete the word before the cursor. |
| `Alt+Backspace`, `Ctrl+Backspace` | Delete back to the previous word part (stops inside `snake_case` and paths). |
| `Alt+D` | Delete the word after the cursor. |
| `Ctrl+K` / `Ctrl+U` | Delete to the end / start of the line. |
| `Ctrl+Y` | Paste back the text most recently removed by a word or line deletion. |

Pasted text is inserted as it is, line breaks included. Prompt history is kept across sessions in `<data dir>/tui-history.jsonl` (the newest 1,000 prompts, readable only by you).

### Completion

- Type `/` as the first character to list commands.
- Type `@` anywhere to search workspace files by fuzzy match. `.gitignore` is respected and hidden files are skipped. The selected path is inserted into the prompt as text; the model reads the file with its tools.

| Key | Action in a popup |
| --- | --- |
| `Up` / `Down`, `Ctrl+P` / `Ctrl+N` | Move the selection. |
| `Tab` | Insert the selection and keep editing. |
| `Enter` | Insert the selection. A command that takes no argument runs at once; one that takes an optional argument (`/model`, `/compact`, `/theme`) is inserted with a trailing space, and a second `Enter` runs it. |
| `Esc` | Close the popup. |

Because `Enter` accepts the highlighted match, typing something that is only a prefix of a command runs that command's completion: `/mo` `Enter` becomes the first match, `/model `. Type the whole name to pick `/mode`.

### Transcript

| Key | Action |
| --- | --- |
| `PageUp` / `PageDown`, mouse wheel | Scroll. |
| `Shift+Up` / `Shift+Down` | Scroll one line. |
| `Ctrl+Home` / `Ctrl+End` | Jump to the top / return to the end and follow new output. |
| `Home` / `End` | The same, while the prompt is empty. |
| `Ctrl+O` | Expand or collapse all tool output. |
| click on a tool card | Expand or collapse that card. |
| `Ctrl+T` | Show or hide the model's reasoning, when the provider streams it. |
| `Ctrl+L` | Redraw the screen. |
| `Ctrl+Z` | Suspend to the shell; `fg` returns. |

The view follows new output until you scroll up, and follows again when you return to the end. `PageUp`, `PageDown`, `Ctrl+Home`, `Ctrl+End`, `Shift+Up`, `Shift+Down`, `Ctrl+C`, `Ctrl+L`, and `Ctrl+Z` work at all times, including while a dialog is open.

## Approval dialog

When a call needs [permission](permissions.md), the run pauses and a dialog shows the tool, why approval is needed, and what the call would do: a diff for file edits, the arguments otherwise.

```text
❯ update the notes
● I will update the notes.
✎ edit_file notes.txt  +1 −1  ⠸ 1.3s
    -hello
    +hello, world
             ╭ Permission required ─────────────────────────────────────────────────────────────╮
             │ ✎ edit_file notes.txt                                                            │
             │ edit tool requires approval                                                      │
             │                                                                                  │
             │ notes.txt  +1 −1                                                                 │
             │ -hello                                                                           │
             │ +hello, world                                                                    │
             │                                                                                  │
             │ ❯ 1. Allow once                                                                  │
             │   2. Allow for this session                                                      │
             │   3. Deny                                                                        │
             │   4. Deny and tell the model what to do instead                                  │
             │                                                                                  │
             │ ↑↓ select · enter confirm · 1-4 choose · y allow · n/esc deny                    │
             ╰──────────────────────────────────────────────────────────────────────────────────╯
╭ waiting for your approval ─────────────────────────────────────────────────────────────────────────────────╮
│❯ Ask Harness anything                                                                                      │
╰────────────────────────────────────────────────────────────────────────────────── enter queues a follow-up ╯
```

| Key | Action |
| --- | --- |
| `Up` / `Down`, `k` / `j`, `Shift+Tab` / `Tab` | Move the selection. |
| `Enter` | Confirm the selection. |
| `1` – `4` | Choose that option directly. |
| `y` | Allow once. |
| `a` | Allow for this session. |
| `n`, `Esc` | Deny. |

Option 4 opens a one-line text field. Type what the model should do instead and press `Enter` to send it with the denial; `Esc` leaves the field. Inside the field, `Left`, `Right`, `Backspace`, `Ctrl+U`, and `Ctrl+W` edit.

"Allow for this session" has the same narrow meaning as at the terminal prompt: the exact command for a command, the tool for a file edit. See [session approvals](permissions.md#session-approvals).

Sub-agents cannot raise this dialog. A sub-agent's call that would need approval is refused immediately, and the sub-agent reports that to the main agent. Pre-approve with rules what you want sub-agents to be able to do.

## Commands

Type `/` to see them. `/help` lists commands and keys in an overlay; any key closes it.

| Command | Action |
| --- | --- |
| `/help`, `/?` | Show commands and keys. |
| `/clear` | Clear the visible transcript. The session and what the model remembers are unchanged. |
| `/new` | Start a new session in the same workspace. |
| `/sessions`, `/resume` | Open the session picker. |
| `/model` | Show the model: `ℹ model: mock`. |
| `/mode [plan\|ask\|accept-edits\|auto]` | Show the permission mode, or switch to the named one. `Shift+Tab` cycles through them. |
| `/status` | Model, mode, session, workspace, usage, and session approvals. |
| `/permissions [clear]` | List the approvals remembered for this session, or forget them. |
| `/tasks` | Collapse or expand the task-list panel the model keeps with `todo_write`. |
| `/export [markdown\|json]` | Write the transcript to a file in the workspace. |
| `/fork` | Copy the session and continue in the copy. |
| `/diff` | Show uncommitted changes in the workspace (`git diff HEAD`) as a card. |
| `/undo`, `/rewind` | Roll the files back to before the latest run: `ℹ rolled back 1 file: notes.txt`. Repeat to go back further. It never overwrites edits made after the run. |
| `/cost`, `/usage` | Token usage, estimated cost when the catalog has a price for the model, and the context estimate. |
| `/copy [code]` | Copy the last response to the clipboard; with `code`, only its last fenced code block. |
| `/theme [dark\|light\|no-color]` | Switch theme; with no argument, cycle. |
| `/quit`, `/exit`, `/q` | Exit. |

`/cost` after one short run with the scripted provider:

```text
ℹ Session usage — input 0 · output 0 · cache read 0 · cache write 0 tokens
  No pricing is configured for mock.
  Context: about 72 tokens (~0% of the window)
```

`/new`, `/sessions`, and `/undo` are available only while no run is active.

### Listed but not available

Two commands appear in the popup and in `/help` and do nothing yet:

```text
⚠ /model is not available: this build's runtime does not support it yet
⚠ /compact is not available: this build's runtime does not support it yet
```

That is the answer to `/model NAME` (switching model mid-session) and to `/compact`. To change model, quit and start again with `--model` and `--continue`. Compaction happens [automatically](sessions.md#long-sessions-pruning-and-compaction).

### Project commands

Files in `.harness/commands/` (and the user command directory) appear in the popup and in `/help` next to the built-in commands. Typing `/review 42` expands the file with its arguments and sends the result as the prompt, exactly as `harness chat` does. A built-in command wins over a project command of the same name. See [extending](extending.md).

### Session picker

`/sessions` lists stored sessions from every workspace, newest first, with age, message count, and short id:

```text
╭ Sessions ────────────────────────────────────────────────────────────────────────╮
│ filter ❯                                                                         │
│                                                                                  │
│ first task                                         just now · 6 msgs · 2d58f471  │
│ update the notes                                   just now · 4 msgs · fe7c457c  │
```

| Key | Action |
| --- | --- |
| typing | Filter the list. |
| `Backspace` | Remove a filter character. |
| `Up` / `Down`, `Tab` | Move the selection. |
| `Enter` | Open the selected session and replay its transcript. |
| `Esc` | Close. |

## Themes

`dark` (the default), `light`, and `no-color`, which uses only bold, dim, italic, underline, and reverse video. The order of precedence is `--theme`, then `NO_COLOR` (any non-empty value means `no-color`), then `HARNESS_THEME`. `/theme` changes it for the running session.

## Mouse, selection, and clipboard

- The UI captures the mouse for scrolling and for clicking tool cards. While it does, the terminal's own text selection is off. Hold `Shift` while dragging (`Option` in iTerm2 and Terminal.app) to select natively, or start with `--no-mouse`.
- `/copy` uses the OSC 52 escape sequence, which works over SSH but needs terminal support. In tmux, enable `set -g set-clipboard on`.

## If the screen is wrong

- `Ctrl+L` repaints.
- After a crash the terminal is restored on every exit path the UI controls, including panics and `SIGTERM`. If a hard kill leaves it in a bad state, run `reset`.
- For a terminal that renders the UI badly, [`harness chat`](getting-started.md#first-run-harness-chat) offers the same agent line by line.
