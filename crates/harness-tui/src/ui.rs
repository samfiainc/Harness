use harness_core::Role;
use ratatui::{
    Frame,
    layout::{Constraint, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Paragraph},
};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::{AppState, NoticeLevel, RunState, ToolState, TranscriptEntry};

pub(crate) fn draw(frame: &mut Frame, state: &mut AppState) -> usize {
    let tools_height = if state.tools().is_empty() {
        0
    } else {
        (state.tools().len() as u16).saturating_add(2).min(6)
    };
    let areas = Layout::vertical([
        Constraint::Length(2),
        Constraint::Length(tools_height),
        Constraint::Min(1),
        Constraint::Length(3),
        Constraint::Length(1),
    ])
    .split(frame.area());

    draw_header(frame, areas[0], state);
    draw_tools(frame, areas[1], state);
    draw_transcript(frame, areas[2], state);
    draw_input(frame, areas[3], state);
    draw_footer(frame, areas[4], state);
    (areas[2].height.saturating_sub(2) as usize).max(1)
}

fn draw_header(frame: &mut Frame, area: Rect, state: &AppState) {
    if area.height == 0 {
        return;
    }
    let lines = vec![
        Line::from(vec![
            Span::styled("Harness", Style::default().fg(Color::Green).add_modifier(Modifier::BOLD)),
            Span::raw("  "),
            Span::styled(state.title(), Style::default().add_modifier(Modifier::BOLD)),
        ]),
        Line::from(format!(
            "session {} · {} · {}",
            state.session_id().short(),
            state.model(),
            state.workspace().display()
        ))
        .style(Style::default().fg(Color::DarkGray)),
    ];
    frame.render_widget(Paragraph::new(lines), area);
}

fn draw_tools(frame: &mut Frame, area: Rect, state: &AppState) {
    if area.height < 2 {
        return;
    }
    let visible = area.height.saturating_sub(2) as usize;
    let first = state.tools().len().saturating_sub(visible);
    let lines = state.tools()[first..]
        .iter()
        .map(|tool| {
            let (symbol, color, status) = match tool.state {
                ToolState::Running => ("●", Color::Yellow, "running".to_owned()),
                ToolState::Succeeded => (
                    "✓",
                    Color::Green,
                    format!("{} ms", tool.duration.map_or(0, |duration| duration.as_millis())),
                ),
                ToolState::Failed => (
                    "✗",
                    Color::Red,
                    format!(
                        "failed · {} ms",
                        tool.duration.map_or(0, |duration| duration.as_millis())
                    ),
                ),
            };
            let truncated = if tool.truncated { " · output truncated" } else { "" };
            Line::from(vec![
                Span::styled(symbol, Style::default().fg(color)),
                Span::raw(format!(" {} · {status}{truncated}", tool.name)),
            ])
        })
        .collect::<Vec<_>>();
    frame.render_widget(Paragraph::new(lines).block(Block::bordered().title("Tools")), area);
}

fn draw_transcript(frame: &mut Frame, area: Rect, state: &mut AppState) {
    if area.height < 2 || area.width < 2 {
        return;
    }
    let width = area.width.saturating_sub(2) as usize;
    let height = area.height.saturating_sub(2) as usize;
    let mut lines = Vec::new();
    for entry in state.transcript() {
        match entry {
            TranscriptEntry::Message { role, text, reasoning, .. } => {
                let (label, color) = match role {
                    Role::User => ("You", Color::Cyan),
                    Role::Assistant => ("Harness", Color::Green),
                    Role::System => ("System", Color::Yellow),
                    Role::Tool => ("Tool", Color::Magenta),
                };
                lines.push(Line::styled(
                    label,
                    Style::default().fg(color).add_modifier(Modifier::BOLD),
                ));
                if !reasoning.is_empty() {
                    push_wrapped(
                        &mut lines,
                        reasoning,
                        width,
                        Style::default().fg(Color::DarkGray).add_modifier(Modifier::ITALIC),
                    );
                }
                if text.is_empty() && reasoning.is_empty() {
                    lines.push(Line::styled("…", Style::default().fg(Color::DarkGray)));
                } else {
                    push_wrapped(&mut lines, text, width, Style::default());
                }
            }
            TranscriptEntry::Notice { level, text } => {
                let (label, color) = match level {
                    NoticeLevel::Info => ("Note", Color::Blue),
                    NoticeLevel::Warning => ("Warning", Color::Yellow),
                    NoticeLevel::Error => ("Error", Color::Red),
                };
                lines.push(Line::styled(
                    label,
                    Style::default().fg(color).add_modifier(Modifier::BOLD),
                ));
                push_wrapped(&mut lines, text, width, Style::default().fg(color));
            }
        }
        lines.push(Line::default());
    }
    if lines.last().is_some_and(|line| line.spans.is_empty()) {
        lines.pop();
    }

    let max_offset = lines.len().saturating_sub(height);
    state.scroll_mut().set_max_offset(max_offset);
    let offset = state.scroll().offset().min(max_offset);
    let title = if state.scroll().is_following() {
        "Transcript · following"
    } else {
        "Transcript · scrolled"
    };
    let visible = lines.into_iter().skip(offset).take(height).collect::<Vec<_>>();
    frame.render_widget(Paragraph::new(visible).block(Block::bordered().title(title)), area);
}

fn draw_input(frame: &mut Frame, area: Rect, state: &AppState) {
    if area.height < 2 || area.width < 2 {
        return;
    }
    let input = state.input();
    let inner_width = area.width.saturating_sub(2) as usize;
    let before_cursor = &input.value()[..input.cursor()];
    let cursor_width = UnicodeWidthStr::width(before_cursor);
    let horizontal_scroll = cursor_width.saturating_sub(inner_width.saturating_sub(1));
    let title = match state.run_state() {
        RunState::Idle => "Input · Enter to send",
        RunState::Running | RunState::Cancelling => "Input · draft next prompt",
    };
    frame.render_widget(
        Paragraph::new(input.value())
            .block(Block::bordered().title(title))
            .scroll((0, horizontal_scroll.min(u16::MAX as usize) as u16)),
        area,
    );
    if inner_width > 0 {
        let visible_column = cursor_width.saturating_sub(horizontal_scroll).min(inner_width - 1);
        frame.set_cursor_position((
            area.x.saturating_add(1).saturating_add(visible_column as u16),
            area.y.saturating_add(1),
        ));
    }
}

fn draw_footer(frame: &mut Frame, area: Rect, state: &AppState) {
    if area.height == 0 {
        return;
    }
    let help = match state.run_state() {
        RunState::Idle => {
            "Enter send · ↑/↓ scroll · PgUp/PgDn page · Ctrl+End follow · Ctrl+C quit"
        }
        RunState::Running => "Esc/Ctrl+C cancel · ↑/↓ scroll · Ctrl+End follow",
        RunState::Cancelling => "Cancelling; waiting for durable shutdown…",
    };
    let usage = state.usage();
    let footer = Line::from(vec![
        Span::styled(help, Style::default().fg(Color::DarkGray)),
        Span::raw(format!("  ·  {} in / {} out tokens", usage.input_tokens, usage.output_tokens)),
    ]);
    frame.render_widget(Paragraph::new(footer), area);
}

fn push_wrapped(lines: &mut Vec<Line<'static>>, text: &str, width: usize, style: Style) {
    if width == 0 {
        return;
    }
    for logical_line in text.split('\n') {
        let mut current = String::new();
        let mut current_width = 0;
        for character in logical_line.chars() {
            let character_width = UnicodeWidthChar::width(character).unwrap_or(0);
            if !current.is_empty() && current_width + character_width > width {
                lines.push(Line::styled(std::mem::take(&mut current), style));
                current_width = 0;
            }
            current.push(character);
            current_width += character_width;
        }
        lines.push(Line::styled(current, style));
    }
}

#[cfg(test)]
mod tests {
    use harness_core::{Event, EventKind, Session};
    use ratatui::{Terminal, backend::TestBackend};

    use super::*;

    #[test]
    fn wrapping_preserves_unicode_and_whitespace() {
        let original = "  code 界\tindent";
        let mut lines = Vec::new();
        push_wrapped(&mut lines, original, 4, Style::default());
        let reconstructed = lines
            .iter()
            .map(|line| line.spans.iter().map(|span| span.content.as_ref()).collect::<String>())
            .collect::<String>();
        assert_eq!(reconstructed, original);
    }

    #[test]
    fn rendering_handles_small_viewports_and_updates_scroll_bounds() {
        let session = Session::new("/workspace".into(), "mock");
        let mut state = AppState::new(&session);
        state.apply(Event::new(
            session.id,
            1,
            EventKind::Message(harness_core::Message::user("a reasonably long prompt")),
        ));
        let backend = TestBackend::new(20, 10);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| {
                draw(frame, &mut state);
            })
            .unwrap();
        assert!(state.scroll().is_following());
        terminal
            .draw(|frame| {
                draw(frame, &mut state);
            })
            .unwrap();
    }
}
