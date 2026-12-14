//! End-to-end rendering through the public API: runtime events in, terminal cells out.

use std::time::Duration;

use harness_core::{
    Event, EventKind, FinishReason, Message, MessageId, ModelPricing, Session, ToolCall,
    ToolResult, Usage,
};
use harness_tui::{AppState, ThemeName, TranscriptView, draw};
use ratatui::{Terminal, backend::TestBackend, style::Color};
use serde_json::json;

struct Screen {
    terminal: Terminal<TestBackend>,
    view: TranscriptView,
}

impl Screen {
    fn new(width: u16, height: u16) -> Self {
        Self {
            terminal: Terminal::new(TestBackend::new(width, height)).unwrap(),
            view: TranscriptView::new(),
        }
    }

    fn draw(&mut self, state: &mut AppState) -> Vec<String> {
        self.terminal
            .draw(|frame| {
                draw(frame, state, &mut self.view);
            })
            .unwrap();
        let buffer = self.terminal.backend().buffer();
        (0..buffer.area.height)
            .map(|row| {
                (0..buffer.area.width)
                    .map(|column| buffer[(column, row)].symbol())
                    .collect::<String>()
                    .trim_end()
                    .to_owned()
            })
            .collect()
    }

    fn has_colour(&self) -> bool {
        let buffer = self.terminal.backend().buffer();
        buffer.content().iter().any(|cell| cell.fg != Color::Reset || cell.bg != Color::Reset)
    }
}

/// A session in which the agent thinks, edits a file, runs the tests, and reports.
fn conversation() -> (Session, Vec<Event>) {
    let session = Session::new("/home/dev/acme".into(), "claude-sonnet");
    let thinking = MessageId::new();
    let answer = Message::assistant(
        "Fixed the **off-by-one** in `parse_range`:\n\n```rust\nlet end = start + len; // exclusive\n```\n\n| Suite | Result |\n|-------|--------|\n| unit  | 42 passed |\n\n1. Updated the parser\n2. Ran the tests",
    );
    let edit = ToolCall::new(
        "edit_file",
        json!({"path": "src/parse.rs", "old_string": "let end = start + len + 1;", "new_string": "let end = start + len;"}),
    );
    let test = ToolCall::new("run_command", json!({"command": "cargo", "args": ["test", "-q"]}));
    let mut edit_result =
        ToolResult::success(edit.id.clone(), "Applied 1 replacement(s) to src/parse.rs");
    edit_result.duration = Duration::from_millis(4);
    let output: String = (1..=9).map(|n| format!("test case_{n} ... ok\n")).collect();
    let mut test_result = ToolResult::success(test.id.clone(), output);
    test_result.duration = Duration::from_millis(2_340);
    let kinds = vec![
        EventKind::RunStarted { model: "claude-sonnet".into() },
        EventKind::Message(Message::user(
            "The range parser drops the last element. Please fix it.",
        )),
        EventKind::ReasoningDelta {
            message_id: thinking,
            delta: "The end bound looks inclusive.\nCheck parse_range.".into(),
        },
        EventKind::TextDelta { message_id: thinking, delta: "I'll look at the parser.".into() },
        EventKind::ToolCallStarted(edit),
        EventKind::ToolCallFinished(edit_result),
        EventKind::ToolCallStarted(test),
        EventKind::ToolCallFinished(test_result),
        EventKind::Message(answer),
        EventKind::RunFinished {
            reason: FinishReason::Completed,
            usage: Usage {
                input_tokens: 18_400,
                output_tokens: 950,
                cache_read_tokens: 12_000,
                cache_write_tokens: 0,
            },
        },
    ];
    let events = kinds
        .into_iter()
        .enumerate()
        .map(|(index, kind)| Event::new(session.id, index as u64 + 1, kind))
        .collect();
    (session, events)
}

#[test]
fn a_full_conversation_renders_as_expected() {
    let (session, events) = conversation();
    let mut state = AppState::resume(&session, events);
    state.set_pricing(Some(ModelPricing::new(300_000_000, 1_500_000_000, 30_000_000, 375_000_000)));
    state.set_context_window(Some(200_000));
    state.set_git_branch(Some("fix/range".into()));
    let mut screen = Screen::new(110, 40);
    let rows = screen.draw(&mut state);
    let text = rows.join("\n");

    let expected = [
        "❯ The range parser drops the last element. Please fix it.",
        "● ✻ Thought · 2 lines (ctrl+t to show)",
        "  I'll look at the parser.",
        "✎ edit_file src/parse.rs  +1 −1  ✓ 4ms",
        "    -let end = start + len + 1;",
        "    +let end = start + len;",
        "$ run_command cargo test -q  ✓ 2.3s",
        "  ⎿ test case_1 ... ok",
        "    … +5 lines (ctrl+o or click to expand)",
        "● Fixed the off-by-one in parse_range:",
        "   rust",
        "   let end = start + len; // exclusive",
        "  ┌───────┬───────────┐",
        "  │ Suite │ Result    │",
        "  │ unit  │ 42 passed │",
        "  1. Updated the parser",
        "  2. Ran the tests",
        "│❯ Ask Harness anything",
    ];
    let mut cursor = 0;
    for line in expected {
        let found = rows[cursor..]
            .iter()
            .position(|row| row == line || row.trim_end_matches('│').trim_end() == line);
        let Some(offset) = found else { panic!("missing or out of order: {line:?}\n{text}") };
        cursor += offset + 1;
    }
    let status = rows.last().unwrap();
    assert!(
        status.contains("claude-sonnet") && status.contains("dev/acme (fix/range)"),
        "{status}"
    );
    assert!(status.ends_with("↑18.4k ↓950 cached 12.0k · $0.0730"), "{status}");
    assert!(screen.has_colour());
}

#[test]
fn the_no_color_theme_emits_no_colours_and_light_differs_from_dark() {
    let (session, events) = conversation();
    let mut state = AppState::resume(&session, events);
    let mut dark = Screen::new(84, 40);
    let dark_rows = dark.draw(&mut state);

    state.set_theme(ThemeName::NoColor);
    let mut plain = Screen::new(84, 40);
    let plain_rows = plain.draw(&mut state);
    assert_eq!(plain_rows, dark_rows, "themes change styling, never content");
    assert!(!plain.has_colour());

    state.set_theme(ThemeName::Light);
    let mut light = Screen::new(84, 40);
    light.draw(&mut state);
    assert_ne!(light.terminal.backend().buffer(), dark.terminal.backend().buffer());
}

#[test]
fn expanding_thinking_and_tools_reveals_the_hidden_lines() {
    let (session, events) = conversation();
    let mut state = AppState::resume(&session, events);
    state.toggle_thinking();
    state.toggle_tool_expansion();
    state.scroll_mut().top();
    let mut screen = Screen::new(84, 60);
    let text = screen.draw(&mut state).join("\n");
    assert!(text.contains("│ The end bound looks inclusive."));
    assert!(text.contains("test case_9 ... ok"));
    assert!(!text.contains("to expand"));
}

#[test]
fn the_same_events_render_identically_live_and_resumed_at_any_size() {
    let (session, events) = conversation();
    for (width, height) in [(120, 50), (60, 30), (30, 12)] {
        let mut resumed = AppState::resume(&session, events.clone());
        let mut live = AppState::new(&session);
        let mut live_screen = Screen::new(width, height);
        for event in events.clone() {
            live.apply(event);
            // Drawing between every event exercises the incremental cache.
            live_screen.draw(&mut live);
        }
        let mut resumed_screen = Screen::new(width, height);
        assert_eq!(
            live_screen.draw(&mut live),
            resumed_screen.draw(&mut resumed),
            "{width}x{height}"
        );
    }
}

/// Text that tries to drive the terminal or mislead the reader: colour and cursor
/// escapes, a title change, a clipboard write, a hyperlink, C1 controls, a bidi
/// override, and zero-width characters.
const HOSTILE: &str = "safe\u{1b}[2J\u{1b}[31m\u{1b}]0;owned\u{7}\u{1b}]52;c;ZXZpbA==\u{7}\u{1b}]8;;https://evil.test\u{1b}\\\u{9b}5m\u{8}\u{7f} \u{202e}desrever\u{202c} zero\u{200b}width\u{feff} end";

fn assert_cells_are_inert(screen: &Screen, context: &str) {
    let buffer = screen.terminal.backend().buffer();
    for cell in buffer.content() {
        for character in cell.symbol().chars() {
            assert!(!character.is_control(), "{context}: control {character:?} reached a cell");
            assert!(
                !matches!(character, '\u{200b}' | '\u{feff}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'),
                "{context}: invisible or bidi {character:?} reached a cell"
            );
        }
    }
}

#[test]
fn hostile_text_is_neutralised_everywhere_it_can_appear() {
    let mut session = Session::new(format!("/home/dev/{HOSTILE}").into(), HOSTILE);
    session.title = HOSTILE.into();
    let message = MessageId::new();
    let shell = ToolCall::new("run_command", json!({"command": HOSTILE, "args": [HOSTILE]}));
    let edit = ToolCall::new(
        "edit_file",
        json!({"path": HOSTILE, "old_string": HOSTILE, "new_string": format!("{HOSTILE}!")}),
    );
    let unknown = ToolCall::new(HOSTILE, json!({ HOSTILE: HOSTILE }));
    let task =
        ToolCall::new("task", json!({"agent": HOSTILE, "description": HOSTILE, "prompt": HOSTILE}));
    let todo = ToolCall::new("todo_write", json!({"todos": []}));
    let mut task_result =
        ToolResult::success(task.id.clone(), format!("# {HOSTILE}\n\n`{HOSTILE}`"));
    task_result.structured =
        json!({"agent": HOSTILE, "steps": 2, "usage": {"input_tokens": 1, "output_tokens": 2}});
    let mut todo_result = ToolResult::success(todo.id.clone(), HOSTILE);
    todo_result.structured = json!({"todos": [
        {"id": HOSTILE, "content": HOSTILE, "status": "in_progress"},
        {"id": "b", "content": HOSTILE, "status": "pending"},
    ]});
    let mut hook = Message::user(HOSTILE);
    hook.metadata = json!({"source": "hook"});
    let mut summary = Message::user(HOSTILE);
    summary.metadata = json!({"compaction": {"kept_from": null}});
    let kinds = vec![
        EventKind::Message(Message::user(HOSTILE)),
        EventKind::ReasoningDelta { message_id: message, delta: HOSTILE.into() },
        EventKind::TextDelta {
            message_id: message,
            delta: format!(
                "# {HOSTILE}\n\n**{HOSTILE}** `{HOSTILE}` [{HOSTILE}](https://x.test/{HOSTILE})\n\n```{HOSTILE}\n{HOSTILE}\n```\n\n| {HOSTILE} |\n|---|\n| {HOSTILE} |\n\n> {HOSTILE}\n\n- {HOSTILE}"
            ),
        },
        EventKind::ToolCallStarted(shell.clone()),
        EventKind::ToolCallFinished(ToolResult::success(shell.id.clone(), HOSTILE.repeat(20))),
        EventKind::ToolCallStarted(edit.clone()),
        EventKind::ToolCallFinished(ToolResult::failure(edit.id.clone(), HOSTILE)),
        EventKind::ToolCallStarted(unknown.clone()),
        EventKind::ToolCallStarted(task.clone()),
        EventKind::ToolCallFinished(task_result),
        EventKind::ToolCallStarted(todo.clone()),
        EventKind::ToolCallFinished(todo_result),
        EventKind::Message(hook),
        EventKind::Message(summary),
        EventKind::Warning { message: format!("context compacted: {HOSTILE}") },
        EventKind::Warning { message: HOSTILE.into() },
        EventKind::Error { message: HOSTILE.into(), recoverable: true },
        EventKind::Checkpoint { label: HOSTILE.into() },
        EventKind::ApprovalRequested { call_id: unknown.id.clone(), reason: HOSTILE.into() },
    ];
    let events: Vec<Event> = kinds
        .into_iter()
        .enumerate()
        .map(|(index, kind)| Event::new(session.id, index as u64 + 1, kind))
        .collect();

    let mut state = AppState::resume(&session, Vec::new());
    state.set_git_branch(Some(HOSTILE.into()));
    state
        .set_custom_commands(vec![(HOSTILE.into(), HOSTILE.into()), ("ok".into(), HOSTILE.into())]);
    state.push_diff(
        HOSTILE,
        format!("--- a/{HOSTILE}\n+++ b/{HOSTILE}\n@@ -1 +1 @@\n-{HOSTILE}\n+{HOSTILE}"),
    );
    state.toggle_thinking();
    let mut screen = Screen::new(100, 50);
    for (index, event) in events.into_iter().enumerate() {
        state.apply(event);
        for expand in [false, true] {
            if expand {
                state.toggle_tool_expansion();
            }
            for (width, height) in [(100, 50), (37, 19)] {
                screen = Screen::new(width, height);
                state.scroll_mut().top();
                screen.draw(&mut state);
                assert_cells_are_inert(&screen, &format!("event {index}, {width}x{height}"));
                state.scroll_mut().bottom();
                screen.draw(&mut state);
                assert_cells_are_inert(&screen, &format!("event {index}, {width}x{height}, end"));
            }
            if expand {
                state.toggle_tool_expansion();
            }
        }
    }
    let text = screen.draw(&mut state).join("\n");
    assert!(text.contains("Permission required"), "the approval modal was exercised: {text}");
    // The modal shows the arguments as JSON, which spells an escape out as \\u001b:
    // inert and honest. Everything else must be free of residue such as "[31m".
    assert!(text.contains("\\u001b"), "{text}");
    state.resolve_approval();
    for expand in [false, true] {
        for scroll_to_top in [false, true] {
            if scroll_to_top {
                state.scroll_mut().top();
            }
            let text = Screen::new(100, 50).draw(&mut state).join("\n");
            assert!(
                !text.contains("[31m") && !text.contains("[2J") && !text.contains("owned"),
                "escape residue (expanded: {expand}): {text}"
            );
            assert!(text.contains("safe") && text.contains("desrever"), "{text}");
        }
        state.toggle_tool_expansion();
    }

    // The overlays and the prompt show the same strings.
    state.set_overlay(harness_tui::Overlay::Help);
    screen.draw(&mut state);
    assert_cells_are_inert(&screen, "help");
    state.set_overlay(harness_tui::Overlay::Sessions(harness_tui::SessionPicker::new(vec![
        harness_tui::SessionChoice {
            id: session.id,
            title: HOSTILE.into(),
            detail: HOSTILE.into(),
        },
    ])));
    screen.draw(&mut state);
    assert_cells_are_inert(&screen, "session picker");
    state.set_overlay(harness_tui::Overlay::None);
    state.input_mut().insert_str(&format!("/{HOSTILE}"));
    state.refresh_completion();
    screen = Screen::new(100, 30);
    let rows = screen.draw(&mut state);
    assert_cells_are_inert(&screen, "prompt");
    assert!(rows.join("\n").contains("safe"), "the readable part is still shown");
}
