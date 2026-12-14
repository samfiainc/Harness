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
