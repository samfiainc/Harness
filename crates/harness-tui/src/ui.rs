//! The pure render layer: lays out the transcript, queue, editor, status bar, popups, and
//! modals from an [`AppState`]. Nothing here mutates anything but scroll bounds.

use ratatui::{
    Frame,
    layout::{Constraint, Layout, Position, Rect},
    text::{Line, Span},
    widgets::{Block, BorderType, Clear, Paragraph},
};
use unicode_segmentation::UnicodeSegmentation;

use crate::{
    APPROVAL_OPTIONS, AppState, ApprovalModal, COMMANDS, CompletionKind, InputState, Overlay,
    RunState, SessionPicker, Theme, TodoEntry, TodoState, TranscriptView, diff, keymap,
    text::{self, display_width, wrap_spans},
    tools,
    transcript::SPINNER,
};

/// Rows the editor may occupy before it scrolls.
const MAX_INPUT_ROWS: usize = 8;
/// Tasks listed in the expanded task panel; the rest are counted.
const MAX_TODO_ROWS: usize = 6;
/// Rows of a completion popup.
const MAX_POPUP_ROWS: usize = 8;

/// Draws one frame of the whole interface into `frame`.
///
/// Returns where the text cursor was placed, or `None` if it is hidden. `view` carries
/// the transcript's line cache between frames and must be reused across calls.
pub fn draw(
    frame: &mut Frame,
    state: &mut AppState,
    view: &mut TranscriptView,
) -> Option<Position> {
    let area = frame.area();
    if area.width == 0 || area.height == 0 {
        return None;
    }
    let theme = state.theme().clone();
    let bordered = area.height >= 8 && area.width >= 20;
    let text_width = usize::from(area.width).saturating_sub(if bordered { 4 } else { 2 }).max(1);
    // During a history search the editor previews the match instead of the draft.
    let preview = state.history_search_preview().map(|preview| {
        let mut shown = InputState::default();
        shown.set(preview);
        shown
    });
    let layout = layout_input(preview.as_ref().unwrap_or(state.input()), text_width);
    let max_rows = MAX_INPUT_ROWS.min(usize::from(area.height) / 3).max(1);
    let input_height = if bordered { layout.rows.len().min(max_rows) as u16 + 2 } else { 1 };
    let status_height = u16::from(area.height >= 4);
    let queue_height = if area.height >= 12 { state.queued().len().min(3) as u16 } else { 0 };
    let todo_height = todo_panel_height(state, area.height);
    let areas = Layout::vertical([
        Constraint::Min(0),
        Constraint::Length(todo_height),
        Constraint::Length(queue_height),
        Constraint::Length(input_height),
        Constraint::Length(status_height),
    ])
    .split(area);

    view.draw(frame, areas[0], state);
    draw_todos(frame, areas[1], state, &theme);
    state.set_todo_rows(areas[1].y, areas[1].height);
    draw_queue(frame, areas[2], state, &theme);
    let cursor = draw_input(frame, areas[3], state, &layout, bordered, &theme);
    draw_status(frame, areas[4], state, &theme);
    draw_completion(frame, area, areas[3], state, &theme);

    let modal_cursor = if let Some(modal) = state.approval() {
        Some(draw_approval(frame, area, modal, &theme))
    } else {
        match state.overlay() {
            Overlay::None => None,
            Overlay::Help => None,
            Overlay::Sessions(picker) => Some(draw_sessions(frame, area, picker, &theme)),
        }
    };
    let modal_cursor = if state.approval().is_none() && *state.overlay() == Overlay::Help {
        draw_help(frame, area, state, &theme);
        Some(None)
    } else {
        modal_cursor
    };
    // A modal owns the cursor (or hides it); otherwise it sits in the editor.
    let position = modal_cursor.unwrap_or(cursor).filter(|position| area.contains(*position))?;
    frame.set_cursor_position(position);
    Some(position)
}

/// The editor's text hard-wrapped to visual rows, and where the cursor falls in them.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct InputLayout {
    pub rows: Vec<String>,
    /// Visual (row, column) of the cursor.
    pub cursor: (usize, usize),
}

pub(crate) fn layout_input(input: &InputState, width: usize) -> InputLayout {
    let width = width.max(1);
    let cursor = input.cursor();
    let mut rows = Vec::new();
    let mut position = (0, 0);
    let mut offset = 0;
    for line in input.value().split('\n') {
        let mut row = String::new();
        let mut column = 0;
        for grapheme in line.graphemes(true) {
            let cells = display_width(grapheme);
            if column > 0 && column + cells > width {
                rows.push(std::mem::take(&mut row));
                column = 0;
            }
            if offset == cursor {
                position = (rows.len(), column);
            }
            row.push_str(grapheme);
            column += cells;
            offset += grapheme.len();
        }
        if offset == cursor {
            if column >= width {
                // The cursor sits past a full row: show it at the start of the next one.
                rows.push(std::mem::take(&mut row));
                column = 0;
            }
            position = (rows.len(), column);
        }
        rows.push(row);
        offset += 1;
    }
    InputLayout { rows, cursor: position }
}

/// Rows the task panel takes: none without tasks or on a tiny screen, one when
/// collapsed or finished, otherwise a header plus up to [`MAX_TODO_ROWS`] tasks.
fn todo_panel_height(state: &AppState, screen_height: u16) -> u16 {
    let counts = state.todo_counts();
    if counts.total() == 0 || screen_height < 10 {
        return 0;
    }
    let finished = counts.completed == counts.total();
    if state.todos_collapsed() || finished || screen_height < 16 {
        return 1;
    }
    1 + counts.total().min(MAX_TODO_ROWS) as u16
}

/// The first task shown so that the task in progress (or, failing that, the next
/// pending one) is inside a window of `rows` tasks, with one finished task above it
/// for context when there is room.
fn todo_window_start(todos: &[TodoEntry], rows: usize) -> usize {
    let focus = todos
        .iter()
        .position(|todo| todo.state == TodoState::InProgress)
        .or_else(|| todos.iter().position(|todo| todo.state == TodoState::Pending))
        .unwrap_or(0);
    focus.saturating_sub(1).min(todos.len().saturating_sub(rows))
}

fn draw_todos(frame: &mut Frame, area: Rect, state: &AppState, theme: &Theme) {
    if area.height == 0 || area.width == 0 {
        return;
    }
    let width = usize::from(area.width);
    let todos = state.todos();
    let counts = state.todo_counts();
    let total = counts.total();
    let finished = counts.completed == total;
    let mut summary = format!("{}/{total} done", counts.completed);
    if counts.in_progress > 0 {
        summary.push_str(&format!(" · {} in progress", counts.in_progress));
    }
    if counts.pending > 0 {
        summary.push_str(&format!(" · {} pending", counts.pending));
    }
    let glyph = |state: TodoState| match state {
        TodoState::Pending => ("☐", theme.dim),
        TodoState::InProgress => ("▸", theme.tool_running),
        TodoState::Completed => ("✓", theme.tool_ok),
    };

    let mut header = vec![
        Span::styled(if finished { " ✓ " } else { " ☰ " }, theme.tool_ok),
        Span::styled("Tasks ", theme.tool_name),
        Span::styled(summary, theme.dim),
    ];
    let mut lines = Vec::new();
    if area.height == 1 {
        // One line: the counts and whatever is being worked on right now.
        let current = todos
            .iter()
            .find(|todo| todo.state == TodoState::InProgress)
            .or_else(|| todos.iter().find(|todo| todo.state == TodoState::Pending));
        if let Some(current) = current.filter(|_| !finished) {
            let (mark, style) = glyph(current.state);
            header.push(Span::styled(format!(" · {mark} "), style));
            let room = width.saturating_sub(text::spans_width(&header));
            header.push(Span::styled(
                text::truncate(&text::sanitize(&current.content), room),
                theme.text,
            ));
        }
        lines.push(Line::from(header));
    } else {
        let hint = " alt+t to collapse";
        if text::spans_width(&header) + display_width(hint) < width {
            header.push(Span::styled(hint, theme.dim));
        }
        lines.push(Line::from(header));
        let rows = usize::from(area.height) - 1;
        let start = todo_window_start(todos, rows);
        for (index, todo) in todos.iter().enumerate().skip(start).take(rows) {
            let (mark, style) = glyph(todo.state);
            // The last row says how many tasks follow instead of cutting silently.
            let after = total - index - 1;
            let more = if index + 1 == start + rows && after > 0 {
                format!(" (+{after} more)")
            } else {
                String::new()
            };
            let room = width.saturating_sub(5 + display_width(&more));
            let content_style = match todo.state {
                TodoState::Pending => theme.text,
                TodoState::InProgress => theme.tool_name,
                TodoState::Completed => theme.dim,
            };
            lines.push(Line::from(vec![
                Span::styled(format!("   {mark} "), style),
                Span::styled(text::truncate(&text::sanitize(&todo.content), room), content_style),
                Span::styled(more, theme.dim),
            ]));
        }
    }
    let lines: Vec<Line<'static>> = lines
        .into_iter()
        .map(|line| {
            if text::spans_width(&line.spans) > width {
                Line::styled(text::truncate(&text::line_text(&line), width), theme.dim)
            } else {
                line
            }
        })
        .collect();
    frame.render_widget(Paragraph::new(lines), area);
}

fn draw_queue(frame: &mut Frame, area: Rect, state: &AppState, theme: &Theme) {
    if area.height == 0 {
        return;
    }
    let total = state.queued().len();
    let shown = usize::from(area.height);
    let lines: Vec<Line<'static>> = state
        .queued()
        .take(shown)
        .enumerate()
        .map(|(index, prompt)| {
            let more = if index + 1 == shown && total > shown {
                format!(" (+{} more)", total - shown)
            } else {
                String::new()
            };
            let room = usize::from(area.width).saturating_sub(10 + display_width(&more));
            let clean = text::sanitize(prompt);
            let first_line = clean.lines().next().unwrap_or("");
            Line::from(vec![
                Span::styled("  queued ", theme.dim),
                Span::styled(text::truncate(first_line, room), theme.text),
                Span::styled(more, theme.dim),
            ])
        })
        .collect();
    frame.render_widget(Paragraph::new(lines), area);
}

fn spinner(state: &AppState) -> &'static str {
    SPINNER[(state.animation_frame() % SPINNER.len() as u64) as usize]
}

fn draw_input(
    frame: &mut Frame,
    area: Rect,
    state: &AppState,
    layout: &InputLayout,
    bordered: bool,
    theme: &Theme,
) -> Option<Position> {
    if area.height == 0 || area.width == 0 {
        return None;
    }
    let search = state.history_search().map(|search| {
        let label = if search.is_failing() { "no match for: " } else { "search history: " };
        // The cursor sits after the query, so its tail must stay visible.
        let room = usize::from(area.width).saturating_sub(display_width(label) + 6);
        (label, text::truncate_start(&text::sanitize(search.query()), room))
    });
    let mut search_cursor = None;
    let inner = if bordered {
        let activity = match state.run_state() {
            _ if state.approval().is_some() => " waiting for your approval ".to_owned(),
            _ if search.is_some() => {
                let (label, query) = search.as_ref().map_or(("", ""), |(l, q)| (l, q.as_str()));
                search_cursor = Some(Position::new(
                    area.x + 2 + (display_width(label) + display_width(query)) as u16,
                    area.y,
                ));
                format!(" {label}{query} ")
            }
            RunState::Running => format!(
                " {} working · {} · esc to interrupt ",
                spinner(state),
                tools::format_duration(std::time::Duration::from_secs(
                    state.run_elapsed().unwrap_or_default().as_secs()
                ))
            ),
            RunState::Cancelling => format!(" {} cancelling… ", spinner(state)),
            RunState::Idle => String::new(),
        };
        let hint = match state.run_state() {
            _ if search.is_some() => " enter use · ctrl+r older · ctrl+s newer · esc cancel ",
            _ if state.escape_armed() => " esc again to clear ",
            RunState::Idle => " enter send · shift+enter newline · / commands · @ files ",
            RunState::Running | RunState::Cancelling => " enter queues a follow-up ",
        };
        let mut block = Block::bordered().border_type(BorderType::Rounded).border_style(
            if state.run_state() == RunState::Idle { theme.border_focus } else { theme.border },
        );
        let room = usize::from(area.width).saturating_sub(4);
        if !activity.is_empty() && display_width(&activity) <= room {
            block = block.title_top(Line::styled(activity, theme.tool_running));
        }
        if display_width(hint) <= room {
            block = block.title_bottom(Line::styled(hint, theme.dim).right_aligned());
        }
        let inner = block.inner(area);
        frame.render_widget(block, area);
        inner
    } else {
        area
    };
    if inner.height == 0 || inner.width == 0 {
        return None;
    }
    let visible = usize::from(inner.height);
    let (cursor_row, cursor_column) = layout.cursor;
    let scroll = cursor_row.saturating_sub(visible - 1);
    let shown_empty = layout.rows.iter().all(String::is_empty);
    let lines: Vec<Line<'static>> = if let (Some((label, query)), false) = (&search, bordered) {
        // No border to carry the search line: it takes the editor's row.
        let room = usize::from(inner.width).saturating_sub(display_width(label));
        let query = text::truncate_start(query, room.saturating_sub(1));
        search_cursor = Some(Position::new(
            inner.x + (display_width(label) + display_width(&query)) as u16,
            inner.y,
        ));
        vec![Line::from(vec![
            Span::styled(text::truncate(label, usize::from(inner.width)), theme.dim),
            Span::styled(query, theme.text),
        ])]
    } else if shown_empty && search.is_some() {
        vec![Line::from(vec![
            Span::styled("❯ ", theme.user),
            Span::styled(
                text::truncate(
                    "type to search your prompts",
                    usize::from(inner.width).saturating_sub(2),
                ),
                theme.dim,
            ),
        ])]
    } else if state.input().is_empty() && search.is_none() {
        vec![Line::from(vec![
            Span::styled("❯ ", theme.user),
            Span::styled(
                text::truncate("Ask Harness anything", usize::from(inner.width).saturating_sub(2)),
                theme.dim,
            ),
        ])]
    } else {
        layout
            .rows
            .iter()
            .enumerate()
            .skip(scroll)
            .take(visible)
            .map(|(index, row)| {
                let prefix = if index == 0 { "❯ " } else { "  " };
                Line::from(vec![
                    Span::styled(prefix, theme.user),
                    Span::styled(row.clone(), theme.text),
                ])
            })
            .collect()
    };
    frame.render_widget(Paragraph::new(lines), inner);
    if search.is_some() {
        return search_cursor.filter(|position| area.contains(*position));
    }
    let column = (cursor_column + 2).min(usize::from(inner.width).saturating_sub(1));
    Some(Position::new(inner.x + column as u16, inner.y + (cursor_row - scroll) as u16))
}

/// Formats a token count compactly: `940`, `1.2k`, `3.4M`.
pub(crate) fn format_tokens(tokens: u64) -> String {
    match tokens {
        0..1_000 => tokens.to_string(),
        1_000..1_000_000 => format!("{}.{}k", tokens / 1_000, tokens % 1_000 / 100),
        _ => format!("{}.{}M", tokens / 1_000_000, tokens % 1_000_000 / 100_000),
    }
}

/// Formats a cost in micro-minor units (see [`harness_core::MICROS_PER_MINOR_UNIT`]) as
/// dollars: four decimals below one dollar, two above.
pub(crate) fn format_cost(micros: u128) -> String {
    const MICROS_PER_DOLLAR: u128 = harness_core::MICROS_PER_MINOR_UNIT * 100;
    let dollars = micros / MICROS_PER_DOLLAR;
    let fraction = micros % MICROS_PER_DOLLAR;
    if dollars >= 1 {
        format!("${dollars}.{:02}", fraction * 100 / MICROS_PER_DOLLAR)
    } else {
        format!("$0.{:04}", fraction * 10_000 / MICROS_PER_DOLLAR)
    }
}

/// The last two components of a path, enough to recognise a workspace.
fn short_path(path: &std::path::Path) -> String {
    let parts: Vec<String> = path
        .components()
        .rev()
        .take(2)
        .map(|part| part.as_os_str().to_string_lossy().into_owned())
        .collect();
    let joined = parts.into_iter().rev().collect::<Vec<_>>().join("/");
    joined.trim_start_matches("//").to_owned()
}

fn status_cost(state: &AppState) -> Option<String> {
    let cost = state.cost();
    match cost.total_micros() {
        Some(total) if state.pricing().is_some() => Some(format_cost(total)),
        // Some usage could not be priced: show a lower bound rather than a wrong total.
        None if cost.known_cost().total_micros() > 0 => {
            Some(format!("≥{}", format_cost(cost.known_cost().total_micros())))
        }
        _ => None,
    }
}

fn draw_status(frame: &mut Frame, area: Rect, state: &AppState, theme: &Theme) {
    if area.height == 0 {
        return;
    }
    let width = usize::from(area.width);
    let usage = state.usage();
    let mut right = Vec::new();
    if let Some(percent) = state.context_percent() {
        right.push(format!("ctx ~{percent}%"));
    }
    let mut tokens =
        format!("↑{} ↓{}", format_tokens(usage.input_tokens), format_tokens(usage.output_tokens));
    if usage.cache_read_tokens > 0 {
        tokens.push_str(&format!(" cached {}", format_tokens(usage.cache_read_tokens)));
    }
    right.push(tokens);
    right.extend(status_cost(state));
    let right = right.join(" · ");

    let mode = state.permission_mode();
    let mode_label = format!(" {mode} ");
    let mode_style =
        if mode == harness_runtime::PermissionMode::Auto { theme.mode_auto } else { theme.mode };
    let mode_width = display_width(&mode_label);
    let mut left = vec![state.model().to_owned(), state.session_id().short()];
    let mut location = short_path(state.workspace());
    if let Some(branch) = state.git_branch() {
        location.push_str(&format!(" ({branch})"));
    }
    left.push(location);
    // The model name, path, and branch come from configuration and the repository.
    let left = text::sanitize(&left.join(" · ")).replace('\n', " ");

    let right_width = display_width(&right);
    // The mode always leads: it decides what the agent may do unasked.
    let mut spans = vec![Span::styled(text::truncate(&mode_label, width), mode_style)];
    if mode_width + right_width + 5 > width {
        let left = text::truncate(&left, width.saturating_sub(mode_width + 1));
        if !left.is_empty() {
            spans.push(Span::styled(format!(" {left}"), theme.status_bar));
        }
    } else {
        let left = text::truncate(&left, width - mode_width - right_width - 3);
        let gap = width - mode_width - 1 - display_width(&left) - right_width;
        spans.push(Span::styled(format!(" {left}"), theme.status_bar));
        spans.push(Span::raw(" ".repeat(gap.saturating_sub(1))));
        spans.push(Span::styled(right, theme.status_bar));
    }
    let line = Line::from(spans);
    frame.render_widget(Paragraph::new(line), area);
}

/// A multi-line usage and cost report for `/cost`.
pub(crate) fn cost_report(state: &AppState) -> String {
    let usage = state.usage();
    let mut report = format!(
        "Session usage — input {} · output {} · cache read {} · cache write {} tokens",
        usage.input_tokens, usage.output_tokens, usage.cache_read_tokens, usage.cache_write_tokens
    );
    let cost = state.cost();
    match (state.pricing(), cost.total_micros()) {
        (Some(_), Some(total)) => {
            report.push_str(&format!("\nEstimated cost: {}", format_cost(total)))
        }
        (Some(_), None) => report.push_str(&format!(
            "\nEstimated cost: at least {} (some usage was recorded before pricing was known)",
            format_cost(cost.known_cost().total_micros())
        )),
        (None, _) => report.push_str(&format!("\nNo pricing is configured for {}.", state.model())),
    }
    match state.context_percent() {
        Some(percent) => report.push_str(&format!(
            "\nContext: about {} tokens (~{percent}% of the window)",
            state.context_tokens()
        )),
        None => report.push_str(&format!("\nContext: about {} tokens", state.context_tokens())),
    }
    report.push_str(if state.context_is_measured() {
        ", measured from what is sent to the model"
    } else {
        ", estimated from the whole transcript"
    });
    report
}

fn draw_completion(
    frame: &mut Frame,
    area: Rect,
    input_area: Rect,
    state: &AppState,
    theme: &Theme,
) {
    let Some(popup) = state.completion() else { return };
    if state.approval().is_some() || *state.overlay() != Overlay::None {
        return;
    }
    let above = usize::from(input_area.y.saturating_sub(area.y));
    let height = popup.items.len().min(MAX_POPUP_ROWS).min(above);
    if height == 0 || input_area.width < 12 {
        return;
    }
    let label_width = popup.items.iter().map(|item| display_width(&item.label)).max().unwrap_or(0);
    let detail_width =
        popup.items.iter().map(|item| display_width(&item.detail)).max().unwrap_or(0);
    let natural = label_width + if detail_width > 0 { detail_width + 2 } else { 0 } + 2;
    let width = natural.clamp(16, 78).min(usize::from(input_area.width) - 2);
    let rect = Rect {
        x: input_area.x + 1,
        y: input_area.y - height as u16,
        width: width as u16,
        height: height as u16,
    };
    let first = (popup.selected + 1).saturating_sub(height);
    let lines: Vec<Line<'static>> = popup
        .items
        .iter()
        .enumerate()
        .skip(first)
        .take(height)
        .map(|(index, item)| {
            let style = if index == popup.selected { theme.popup_selected } else { theme.popup };
            // File names and custom command names are not ours to trust.
            let clean = clean_line(&item.label);
            // Paths are most recognisable by their tail; commands by their head.
            let label = match popup.kind {
                CompletionKind::File => text::truncate_start(&clean, width - 2),
                CompletionKind::Command => text::truncate(&clean, width - 2),
            };
            let mut spans = vec![Span::styled(format!(" {label}"), style)];
            let used = display_width(&label) + 1;
            let pad = (label_width + 3).saturating_sub(used).max(2);
            if !item.detail.is_empty() && used + pad < width {
                let detail = text::truncate(&clean_line(&item.detail), width - used - pad);
                spans.push(Span::styled(" ".repeat(pad), style));
                spans.push(Span::styled(
                    detail,
                    if index == popup.selected { style } else { theme.popup.patch(theme.dim) },
                ));
            }
            text::pad_to_width(&mut spans, width, style);
            Line::from(spans)
        })
        .collect();
    frame.render_widget(Clear, rect);
    frame.render_widget(Paragraph::new(lines), rect);
}

/// Untrusted text made safe to show on one line.
fn clean_line(text: &str) -> String {
    text::sanitize(text).replace('\n', " ")
}

fn centered(area: Rect, width: u16, height: u16) -> Rect {
    let width = width.min(area.width);
    let height = height.min(area.height);
    Rect {
        x: area.x + (area.width - width) / 2,
        y: area.y + (area.height - height) / 2,
        width,
        height,
    }
}

fn modal_block(title: &str, theme: &Theme) -> Block<'static> {
    Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(theme.modal_border)
        .title(Line::styled(format!(" {title} "), theme.modal_border))
}

/// Draws a modal sized to its content and returns its inner area.
fn draw_modal(
    frame: &mut Frame,
    area: Rect,
    title: &str,
    lines: Vec<Line<'static>>,
    width: u16,
    theme: &Theme,
) -> Rect {
    let rect = centered(area, width, lines.len() as u16 + 2);
    let block = modal_block(title, theme);
    let inner = block.inner(rect);
    frame.render_widget(Clear, rect);
    frame.render_widget(Paragraph::new(lines).block(block), rect);
    inner
}

/// What the tool is about to do: its diff for edits, otherwise its arguments.
fn approval_preview(
    modal: &ApprovalModal,
    theme: &Theme,
    width: usize,
    limit: usize,
) -> Vec<Line<'static>> {
    let request = modal.request();
    let name = request.tool_name.as_deref().unwrap_or("");
    let mut lines = Vec::new();
    if let Some(files) = diff::for_tool(name, &request.arguments) {
        for file in files {
            lines.push(Line::from(vec![
                Span::styled(
                    text::truncate(&clean_line(&file.path), width.saturating_sub(12)),
                    theme.diff_meta,
                ),
                Span::raw("  "),
                Span::styled(format!("+{}", file.added), theme.diff_added),
                Span::raw(" "),
                Span::styled(format!("−{}", file.removed), theme.diff_removed),
            ]));
            for line in &file.lines {
                let style = match line.kind {
                    diff::DiffKind::Added => theme.diff_added,
                    diff::DiffKind::Removed => theme.diff_removed,
                    diff::DiffKind::Hunk => theme.diff_hunk,
                    diff::DiffKind::Meta => theme.diff_meta,
                    diff::DiffKind::Context => theme.tool_output,
                };
                let content = format!("{}{}", line.marker(), text::sanitize(&line.text));
                lines.push(Line::styled(text::truncate(&content, width), style));
            }
        }
    } else if !request.arguments.is_null() {
        let pretty = serde_json::to_string_pretty(&request.arguments).unwrap_or_default();
        for line in text::sanitize(&pretty).lines() {
            lines.push(Line::styled(text::truncate(line, width), theme.tool_output));
        }
    }
    if lines.len() > limit {
        let hidden = lines.len() - limit.saturating_sub(1);
        lines.truncate(limit.saturating_sub(1));
        lines.push(Line::styled(format!("… +{hidden} more lines"), theme.dim));
    }
    lines
}

fn draw_approval(
    frame: &mut Frame,
    area: Rect,
    modal: &ApprovalModal,
    theme: &Theme,
) -> Option<Position> {
    let width = area.width.saturating_sub(4).clamp(1, 84);
    let inner_width = usize::from(width.saturating_sub(4)).max(1);
    let request = modal.request();
    let name = request.tool_name.as_deref().unwrap_or("tool call");
    let summary = tools::summarize(name, &request.arguments);
    let shown_name = clean_line(name);
    let mut lines = wrap_spans(
        &[
            Span::styled(format!("{} {shown_name}", tools::icon(name)), theme.tool_name),
            Span::styled(format!(" {summary}"), theme.text),
        ],
        inner_width,
        &[],
        &[],
    );
    lines.truncate(3);
    let reason = text::sanitize(&request.reason).into_owned();
    if !reason.trim().is_empty() {
        let mut wrapped = wrap_spans(&[Span::styled(reason, theme.warning)], inner_width, &[], &[]);
        wrapped.truncate(3);
        lines.extend(wrapped);
    }
    // Fixed rows: borders, a blank line either side of the options, options, hint.
    let fixed = lines.len() + APPROVAL_OPTIONS.len() + 5 + usize::from(modal.feedback().is_some());
    let preview =
        approval_preview(modal, theme, inner_width, usize::from(area.height).saturating_sub(fixed));
    if !preview.is_empty() {
        lines.push(Line::default());
        lines.extend(preview);
    }
    lines.push(Line::default());
    for (index, option) in APPROVAL_OPTIONS.iter().enumerate() {
        let selected = index == modal.selected();
        let marker = if selected { "❯" } else { " " };
        let label = text::truncate(&format!("{marker} {}. {option}", index + 1), inner_width);
        lines.push(Line::styled(label, if selected { theme.popup_selected } else { theme.text }));
    }
    let mut feedback_row = None;
    if let Some(feedback) = modal.feedback() {
        feedback_row = Some(lines.len());
        let shown = text::truncate_start(
            &feedback.value().replace('\n', " "),
            inner_width.saturating_sub(3),
        );
        lines.push(Line::from(vec![
            Span::styled("  ❯ ", theme.user),
            Span::styled(shown, theme.text),
        ]));
    }
    lines.push(Line::default());
    let hint = if modal.feedback().is_some() {
        "enter send feedback · esc back"
    } else {
        "↑↓ select · enter confirm · 1-4 choose · y allow · n/esc deny"
    };
    lines.push(Line::styled(text::truncate(hint, inner_width), theme.dim));

    let lines: Vec<Line<'static>> = lines
        .into_iter()
        .map(|line| {
            let mut spans = vec![Span::raw(" ")];
            spans.extend(line.spans);
            Line::from(spans)
        })
        .collect();
    let inner = draw_modal(frame, area, "Permission required", lines, width, theme);
    let row = feedback_row?;
    let feedback = modal.feedback()?;
    let shown =
        text::truncate_start(&feedback.value().replace('\n', " "), inner_width.saturating_sub(3));
    let position = Position::new(inner.x + 5 + display_width(&shown) as u16, inner.y + row as u16);
    inner.contains(position).then_some(position)
}

/// The help overlay's content: commands, then the key table section by section.
fn help_lines(
    inner_width: usize,
    custom: &[(String, String)],
    theme: &Theme,
) -> Vec<Line<'static>> {
    let sections = keymap::help_sections();
    let left_width = sections
        .iter()
        .flat_map(|(_, rows)| rows.iter().map(|(keys, _)| display_width(keys)))
        .chain(COMMANDS.iter().map(|spec| display_width(&spec.usage())))
        .max()
        .unwrap_or(0)
        .min(inner_width / 2);
    // A description that does not fit beside its keys continues on the next row.
    let row = |left: &str, right: &str| -> Vec<Line<'static>> {
        let left = text::truncate(left, left_width);
        let pad = left_width - display_width(&left) + 2;
        let first =
            [Span::styled(format!(" {left}"), theme.status_key), Span::raw(" ".repeat(pad))];
        let rest = [Span::raw(" ".repeat(left_width + 3))];
        wrap_spans(&[Span::styled(right.to_owned(), theme.text)], inner_width + 1, &first, &rest)
    };
    let mut lines = vec![Line::styled(" Commands", theme.heading)];
    lines.extend(COMMANDS.iter().flat_map(|spec| row(&spec.usage(), spec.summary)));
    if !custom.is_empty() {
        lines.push(Line::default());
        lines.push(Line::styled(" Custom commands", theme.heading));
        lines.extend(custom.iter().flat_map(|(name, description)| {
            row(
                &format!("/{}", text::sanitize(name)),
                &text::sanitize(description).replace('\n', " "),
            )
        }));
    }
    for (title, rows) in sections {
        lines.push(Line::default());
        lines.push(Line::styled(format!(" Keys · {title}"), theme.heading));
        lines.extend(rows.iter().flat_map(|(keys, help)| row(keys, help)));
    }
    lines
}

fn draw_help(frame: &mut Frame, area: Rect, state: &mut AppState, theme: &Theme) {
    let width = area.width.saturating_sub(2).clamp(1, 96);
    let inner_width = usize::from(width.saturating_sub(4)).max(1);
    let mut lines = help_lines(inner_width, state.custom_commands(), theme);
    // Borders and the footer take three rows; the rest scrolls.
    let room = usize::from(area.height).saturating_sub(3).max(1);
    let max_scroll = lines.len().saturating_sub(room);
    state.clamp_help_scroll(max_scroll);
    let scroll = state.help_scroll();
    let total = lines.len();
    lines = lines.into_iter().skip(scroll).take(room).collect();
    let footer = if max_scroll == 0 {
        " esc close".to_owned()
    } else {
        format!(
            " ↑↓ PageUp PageDown scroll · esc close · {}–{} of {total}",
            scroll + 1,
            scroll + lines.len()
        )
    };
    lines.push(Line::styled(text::truncate(&footer, inner_width + 1), theme.dim));
    draw_modal(frame, area, "Help", lines, width, theme);
}

fn draw_sessions(
    frame: &mut Frame,
    area: Rect,
    picker: &SessionPicker,
    theme: &Theme,
) -> Option<Position> {
    let width = area.width.saturating_sub(4).clamp(1, 84);
    let inner_width = usize::from(width.saturating_sub(4)).max(1);
    let visible = picker.visible();
    let rows = usize::from(area.height).saturating_sub(7).clamp(1, 12);
    let filter = text::truncate_start(&clean_line(picker.filter()), inner_width.saturating_sub(10));
    let mut lines = vec![
        Line::from(vec![
            Span::styled(" filter ❯ ", theme.dim),
            Span::styled(filter.clone(), theme.text),
        ]),
        Line::default(),
    ];
    if visible.is_empty() {
        lines.push(Line::styled(" no matching sessions", theme.dim));
    }
    let first = (picker.selected() + 1).saturating_sub(rows);
    for (index, choice) in visible.iter().enumerate().skip(first).take(rows) {
        let selected = index == picker.selected();
        let style = if selected { theme.popup_selected } else { theme.text };
        let detail = text::truncate(&clean_line(&choice.detail), inner_width / 2);
        let title_room = inner_width.saturating_sub(display_width(&detail) + 3);
        // Titles are taken from prompts, which may have been pasted from anywhere.
        let title = text::truncate(&text::sanitize(&choice.title).replace('\n', " "), title_room);
        let gap = inner_width.saturating_sub(display_width(&title) + display_width(&detail) + 1);
        lines.push(Line::from(vec![
            Span::styled(format!(" {title}"), style),
            Span::styled(" ".repeat(gap), style),
            Span::styled(detail, if selected { style } else { theme.dim }),
        ]));
    }
    lines.push(Line::default());
    lines.push(Line::styled(" ↑↓ select · enter resume · type to filter · esc close", theme.dim));
    let inner = draw_modal(frame, area, "Sessions", lines, width, theme);
    let position = Position::new(inner.x + 10 + display_width(&filter) as u16, inner.y);
    inner.contains(position).then_some(position)
}

#[cfg(test)]
mod tests {
    use std::{sync::Arc, time::Duration};

    use harness_core::{
        Event, EventKind, FinishReason, Message, ModelPricing, Session, SessionId, ToolCall, Usage,
    };
    use ratatui::{Terminal, backend::TestBackend};
    use serde_json::json;

    use super::*;
    use crate::{SessionChoice, ThemeName};

    fn state() -> (Session, AppState) {
        let session = Session::new("/home/dev/projects/harness".into(), "mock-model");
        let state = AppState::new(&session);
        (session, state)
    }

    fn render(state: &mut AppState, width: u16, height: u16) -> (Vec<String>, Option<Position>) {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        let mut view = TranscriptView::new();
        let mut cursor = None;
        terminal
            .draw(|frame| {
                cursor = draw(frame, state, &mut view);
            })
            .unwrap();
        let buffer = terminal.backend().buffer();
        let rows = (0..height)
            .map(|row| {
                (0..width)
                    .map(|column| buffer[(column, row)].symbol())
                    .collect::<String>()
                    .trim_end()
                    .to_owned()
            })
            .collect();
        (rows, cursor)
    }

    fn screen(state: &mut AppState, width: u16, height: u16) -> Vec<String> {
        render(state, width, height).0
    }

    fn type_text(state: &mut AppState, text: &str) {
        state.input_mut().insert_str(text);
        state.refresh_completion();
    }

    #[test]
    fn input_layout_wraps_and_tracks_the_cursor() {
        let mut input = InputState::default();
        input.insert_str("abcdef\n界界界");
        let layout = layout_input(&input, 4);
        assert_eq!(layout.rows, ["abcd", "ef", "界界", "界"]);
        assert_eq!(layout.cursor, (3, 2));
        input.buffer_start();
        assert_eq!(layout_input(&input, 4).cursor, (0, 0));
        for _ in 0..4 {
            input.right();
        }
        assert_eq!(
            layout_input(&input, 4).cursor,
            (1, 0),
            "a wrapped position is the next row's start"
        );
        input.end();
        assert_eq!(layout_input(&input, 4).cursor, (1, 2));

        let mut full = InputState::default();
        full.insert_str("abcd");
        let layout = layout_input(&full, 4);
        assert_eq!(
            (layout.rows.len(), layout.cursor),
            (2, (1, 0)),
            "a full row pushes the cursor down"
        );
        assert_eq!(
            layout_input(&InputState::default(), 0),
            InputLayout { rows: vec![String::new()], cursor: (0, 0) }
        );
    }

    #[test]
    fn the_idle_screen_shows_welcome_editor_and_status() {
        let (_, mut state) = state();
        state.set_git_branch(Some("main".into()));
        let rows = screen(&mut state, 80, 16);
        assert!(rows[0].contains("Harness"));
        assert!(rows[12].starts_with('╭'));
        assert!(rows[13].contains("❯ Ask Harness anything"));
        assert!(rows[14].contains("enter send"));
        assert!(rows[15].contains("mock-model"), "{rows:#?}");
        assert!(rows[15].contains("projects/harness (main)"));
        assert!(rows[15].ends_with("↑0 ↓0"));
    }

    #[test]
    fn the_status_bar_leads_with_the_permission_mode_and_marks_auto() {
        use harness_runtime::PermissionMode;
        let (_, mut state) = state();
        let mut terminal = Terminal::new(TestBackend::new(80, 10)).unwrap();
        let mut view = TranscriptView::new();
        let mut styles = Vec::new();
        for mode in PermissionMode::ALL {
            state.set_permission_mode(mode);
            terminal
                .draw(|frame| {
                    draw(frame, &mut state, &mut view);
                })
                .unwrap();
            let buffer = terminal.backend().buffer();
            let row: String = (0..80).map(|column| buffer[(column, 9)].symbol()).collect();
            assert!(row.starts_with(&format!(" {mode}  mock-model")), "{row}");
            styles.push(buffer[(1, 9)].style());
        }
        let theme = Theme::default();
        assert_eq!(styles[3].bg, theme.mode_auto.bg, "auto has its own colour");
        assert_ne!(styles[3], styles[1]);
        assert_eq!(styles[0], styles[1], "the other modes share one");

        // Even a narrow status bar keeps the mode.
        state.set_permission_mode(PermissionMode::AcceptEdits);
        for width in [8, 14, 20] {
            let rows = screen(&mut state, width, 5);
            assert!(rows[4].starts_with(" accept"), "{width}: {rows:?}");
        }
    }

    fn with_todos(statuses: &[&str]) -> (Session, AppState) {
        let (session, mut state) = state();
        let todos: Vec<serde_json::Value> = statuses
            .iter()
            .enumerate()
            .map(|(n, status)| json!({"id": n.to_string(), "content": format!("Task number {n}"), "status": status}))
            .collect();
        let call = ToolCall::new("todo_write", json!({"todos": todos.clone()}));
        let mut result = harness_core::ToolResult::success(call.id.clone(), "Todos");
        result.structured = json!({"todos": todos});
        state.apply(Event::new(session.id, 1, EventKind::ToolCallStarted(call)));
        state.apply(Event::new(session.id, 2, EventKind::ToolCallFinished(result)));
        (session, state)
    }

    #[test]
    fn the_task_panel_is_pinned_above_the_editor_with_counts() {
        let (_, mut state) = with_todos(&["completed", "in_progress", "pending"]);
        let rows = screen(&mut state, 70, 20);
        assert_eq!(rows[0], "☑ todo_write 3 tasks · 1 done  ✓ 0ms", "the card stays compact");
        assert_eq!(rows[1], "", "its output is in the panel, not repeated");
        assert!(rows[12].starts_with(" ☰ Tasks 1/3 done · 1 in progress · 1 pending"), "{rows:#?}");
        assert!(rows[12].ends_with("alt+t to collapse"));
        assert_eq!(rows[13], "   ✓ Task number 0");
        assert_eq!(rows[14], "   ▸ Task number 1");
        assert_eq!(rows[15], "   ☐ Task number 2");
        assert!(rows[16].starts_with('╭'), "the editor follows directly");

        state.toggle_todos();
        let rows = screen(&mut state, 70, 20);
        assert_eq!(rows[15], " ☰ Tasks 1/3 done · 1 in progress · 1 pending · ▸ Task number 1");
        assert!(rows[16].starts_with('╭'));

        // With no tasks the panel takes no room at all.
        let (_, mut empty) = state_without_todos();
        let rows = screen(&mut empty, 70, 20);
        assert!(!rows.join("\n").contains("Tasks"));
        assert!(rows[16].starts_with('╭'));
    }

    fn state_without_todos() -> (Session, AppState) {
        with_todos(&[])
    }

    #[test]
    fn long_task_lists_show_a_window_around_the_current_task() {
        let mut statuses = vec!["completed"; 5];
        statuses.push("in_progress");
        statuses.extend(["pending"; 6]);
        let (_, mut state) = with_todos(&statuses);
        let rows = screen(&mut state, 60, 24);
        let header = rows.iter().position(|row| row.contains("Tasks 5/12 done")).unwrap();
        assert_eq!(rows[header + 1], "   ✓ Task number 4", "one finished task for context");
        assert_eq!(rows[header + 2], "   ▸ Task number 5");
        assert_eq!(rows[header + MAX_TODO_ROWS], "   ☐ Task number 9 (+2 more)");
        assert!(rows[header + MAX_TODO_ROWS + 1].starts_with('╭'));

        // A finished list shrinks to one line; small screens get one line or none.
        let (_, mut done) = with_todos(&["completed", "completed"]);
        let rows = screen(&mut done, 60, 24);
        assert_eq!(rows[19], " ✓ Tasks 2/2 done");
        let rows = screen(&mut state, 60, 12);
        assert!(
            rows[7].starts_with(" ☰ Tasks 5/12 done") && rows[7].ends_with("▸ Task num…"),
            "{rows:#?}"
        );
        assert!(!screen(&mut state, 60, 9).join("\n").contains("Tasks 5/12"));
        for width in 0..40 {
            for height in 0..22 {
                screen(&mut state, width, height);
            }
        }
    }

    #[test]
    fn a_history_search_previews_the_match_and_keeps_the_cursor_on_the_query() {
        let (_, mut state) = state();
        state.set_history(crate::PromptHistory::from_entries(
            ["first line\nsecond line".to_owned(), "cargo test".to_owned()],
            10,
        ));
        type_text(&mut state, "my draft");
        state.start_history_search();
        let (rows, cursor) = render(&mut state, 70, 16);
        assert!(rows[12].starts_with("╭ search history:  ─"), "{rows:#?}");
        assert!(rows[13].contains("❯ my draft"), "the draft shows until something matches");
        assert!(rows[14].contains("enter use · ctrl+r older · ctrl+s newer · esc cancel"));
        assert_eq!(cursor, Some(Position::new(2 + 16, 12)));

        state.update_history_search(|search, history| {
            for character in "line".chars() {
                search.push(character, history);
            }
        });
        let (rows, cursor) = render(&mut state, 70, 16);
        assert!(rows[11].starts_with("╭ search history: line ─"), "{rows:#?}");
        assert!(rows[12].contains("❯ first line") && rows[13].contains("  second line"));
        assert_eq!(cursor, Some(Position::new(2 + 16 + 4, 11)));

        state.update_history_search(|search, history| search.push('!', history));
        let rows = screen(&mut state, 70, 16);
        assert!(rows[12].starts_with("╭ no match for: line! ─"), "{rows:#?}");
        assert!(rows[13].contains("❯ my draft"));

        // Without room for a border the search line takes the editor's row.
        let (rows, cursor) = render(&mut state, 30, 5);
        assert_eq!(rows[3], "no match for: line!");
        assert_eq!(cursor, Some(Position::new(19, 3)));
        for width in 0..40 {
            for height in 0..12 {
                screen(&mut state, width, height);
            }
        }
        state.cancel_history_search();
        assert!(screen(&mut state, 70, 16)[13].contains("❯ my draft"));
    }

    #[test]
    fn the_editor_grows_with_multi_line_input_and_places_the_cursor() {
        let (_, mut state) = state();
        type_text(&mut state, "first\nsecond 界");
        let (rows, cursor) = render(&mut state, 40, 16);
        assert!(rows[12].contains("❯ first"));
        assert!(rows[13].contains("  second 界"));
        assert_eq!(cursor, Some(Position::new(1 + 2 + 9, 13)));

        type_text(&mut state, &"\nmore".repeat(20));
        let rows = screen(&mut state, 40, 24);
        let editor_rows = rows.iter().filter(|row| row.starts_with('│')).count();
        assert_eq!(editor_rows, MAX_INPUT_ROWS, "the editor scrolls past its maximum height");
        assert!(rows[21].contains("more"));
    }

    #[test]
    fn a_running_state_shows_activity_queue_and_usage() {
        let (session, mut state) = state();
        state.set_context_window(Some(1_000));
        state.set_pricing(Some(ModelPricing::new(3_000_000, 15_000_000, 300_000, 0)));
        let usage = Usage {
            input_tokens: 12_345,
            output_tokens: 678,
            cache_read_tokens: 2_000_000,
            cache_write_tokens: 0,
        };
        state.apply(Event::new(session.id, 1, EventKind::Message(Message::user("x".repeat(800)))));
        state.apply(Event::new(
            session.id,
            2,
            EventKind::RunFinished { reason: FinishReason::Completed, usage },
        ));
        state.set_context_view_tokens(200);
        type_text(&mut state, "go");
        state.submit();
        state.tick(Duration::from_secs(75));
        for prompt in ["follow up one", "two\nwith more", "three", "four"] {
            type_text(&mut state, prompt);
            state.submit();
        }
        let rows = screen(&mut state, 90, 20);
        assert!(rows[13].contains("queued follow up one"), "{rows:#?}");
        assert!(rows[14].contains("queued two"));
        assert!(rows[15].contains("queued three (+1 more)"));
        assert!(rows[16].contains("working · 1m15s · esc to interrupt"));
        assert!(rows[18].contains("enter queues"));
        assert!(rows[19].ends_with("ctx ~20% · ↑12.3k ↓678 cached 2.0M · $0.0064"), "{}", rows[19]);
    }

    #[test]
    fn completion_popups_sit_above_the_editor() {
        let (_, mut state) = state();
        type_text(&mut state, "/c");
        state.completion_mut().unwrap().select_next();
        let rows = screen(&mut state, 80, 16);
        assert!(rows[8].contains("/clear") && rows[8].contains("Clear the visible transcript"));
        assert!(rows[9].contains("/compact [focus]"));
        assert!(rows[11].contains("/copy"));

        state.input_mut().clear();
        state.set_files(Arc::new(
            (0..40).map(|n| format!("src/deeply/nested/module_{n:02}.rs")).collect(),
        ));
        type_text(&mut state, "see @mod");
        for _ in 0..12 {
            state.completion_mut().unwrap().select_next();
        }
        let rows = screen(&mut state, 60, 16);
        assert!(rows[4].contains("module_05.rs"), "{rows:#?}");
        assert!(rows[11].contains("module_12.rs"), "the selection stays in the window");
    }

    #[test]
    fn the_approval_modal_shows_tool_reason_diff_and_choices() {
        let (session, mut state) = state();
        let call = ToolCall::new(
            "edit_file",
            json!({"path": "src/config.rs", "old_string": "debug = false", "new_string": "debug = true"}),
        );
        state.apply(Event::new(session.id, 1, EventKind::ToolCallStarted(call.clone())));
        state.apply(Event::new(
            session.id,
            2,
            EventKind::ApprovalRequested {
                call_id: call.id,
                reason: "edits a protected file".into(),
            },
        ));
        let (rows, cursor) = render(&mut state, 80, 24);
        let text = rows.join("\n");
        assert!(text.contains("Permission required"));
        assert!(text.contains("✎ edit_file src/config.rs"));
        assert!(text.contains("edits a protected file"));
        assert!(text.contains("-debug = false") && text.contains("+debug = true"));
        assert!(text.contains("❯ 1. Allow once"));
        assert!(text.contains("4. Deny and tell the model what to do instead"));
        assert!(text.contains("waiting for your approval"));
        assert_eq!(cursor, None, "the cursor is hidden until feedback is typed");

        state.approval_mut().unwrap().choose(3);
        state.approval_mut().unwrap().feedback_mut().unwrap().insert_str("use staging");
        let (rows, cursor) = render(&mut state, 80, 24);
        let row = rows.iter().position(|row| row.contains("❯ use staging")).unwrap();
        assert_eq!(cursor.map(|position| position.y), Some(row as u16));
        assert!(rows.join("\n").contains("enter send feedback"));
    }

    #[test]
    fn approval_previews_are_clipped_to_the_screen() {
        let (session, mut state) = state();
        let content: String = (0..200).map(|n| format!("line {n}\n")).collect();
        let call = ToolCall::new("write_file", json!({"path": "big.txt", "content": content}));
        state.apply(Event::new(session.id, 1, EventKind::ToolCallStarted(call.clone())));
        state.apply(Event::new(
            session.id,
            2,
            EventKind::ApprovalRequested { call_id: call.id, reason: "new file".into() },
        ));
        let rows = screen(&mut state, 70, 20);
        let text = rows.join("\n");
        assert!(text.contains("more lines"));
        assert!(text.contains("4. Deny"), "the choices always fit: {rows:#?}");
        assert!(rows[0].contains("Permission required"));
    }

    #[test]
    fn help_and_session_overlays_render() {
        let (_, mut state) = state();
        state.set_overlay(Overlay::Help);
        let text = screen(&mut state, 100, 44).join("\n");
        for spec in COMMANDS {
            assert!(text.contains(&format!("/{}", spec.name)), "{}", spec.name);
        }
        assert!(text.contains("Keys · Prompt") && text.contains("esc close"), "{text}");
        assert!(text.contains("1–41 of"), "a long help says where it is: {text}");
        assert!(text.contains("interrupt the run; otherwise press twice to clear the"), "{text}");

        // Every row of the key table can be reached by scrolling.
        let mut seen = String::new();
        for _ in 0..40 {
            seen.push_str(&screen(&mut state, 100, 24).join("\n"));
            state.scroll_help(10);
        }
        for (title, rows) in keymap::help_sections() {
            assert!(seen.contains(title), "{title}");
            for (keys, help) in rows {
                assert!(seen.contains(&keys), "{keys}");
                // Long descriptions wrap, so look for their words rather than the line.
                for word in help.split_whitespace() {
                    assert!(seen.contains(word), "{keys}: {help} (missing {word:?})");
                }
            }
        }
        let last = screen(&mut state, 100, 24).join("\n");
        assert!(last.contains("Shift+drag"), "scrolling stops at the end: {last}");
        assert!(!seen.contains("Custom commands"));
        state.set_custom_commands(vec![("review".into(), "Review the\ncurrent diff".into())]);
        state.set_overlay(Overlay::Help);
        let mut seen = String::new();
        for _ in 0..6 {
            seen.push_str(&screen(&mut state, 100, 24).join("\n"));
            state.scroll_help(10);
        }
        assert!(seen.contains("Custom commands"), "{seen}");
        assert!(seen.contains("/review") && seen.contains("Review the current diff"));

        let choices = (0..30)
            .map(|n| SessionChoice {
                id: SessionId::new(),
                title: format!("Session {n}"),
                detail: "2h ago · 4 msgs".into(),
            })
            .collect();
        let mut picker = SessionPicker::new(choices);
        for _ in 0..15 {
            picker.select_next();
        }
        picker.push_filter('s');
        state.set_overlay(Overlay::Sessions(picker));
        let (rows, cursor) = render(&mut state, 80, 24);
        let text = rows.join("\n");
        assert!(text.contains("Sessions") && text.contains("filter ❯ s"));
        assert!(text.contains("Session 0") && text.contains("2h ago · 4 msgs"));
        assert!(cursor.is_some());
        state.set_overlay(Overlay::Sessions(SessionPicker::new(Vec::new())));
        assert!(screen(&mut state, 80, 24).join("\n").contains("no matching sessions"));
    }

    #[test]
    fn every_screen_survives_every_small_viewport() {
        let (session, mut state) = state();
        let call = ToolCall::new("run_command", json!({"command": "cargo", "args": ["test"]}));
        state.apply(Event::new(
            session.id,
            1,
            EventKind::Message(Message::user("界 emoji 👨\u{200d}👩\u{200d}👧 e\u{301}")),
        ));
        state.apply(Event::new(session.id, 2, EventKind::ToolCallStarted(call.clone())));
        type_text(&mut state, "/c");
        let variants: [fn(&mut AppState); 4] = [
            |_| {},
            |state| state.set_overlay(Overlay::Help),
            |state| state.set_overlay(Overlay::Sessions(SessionPicker::default())),
            |state| state.set_theme(ThemeName::NoColor),
        ];
        for variant in variants {
            variant(&mut state);
            for width in 0..30 {
                for height in 0..14 {
                    screen(&mut state, width, height);
                }
            }
            state.set_overlay(Overlay::None);
        }
        state.apply(Event::new(
            session.id,
            3,
            EventKind::ApprovalRequested { call_id: call.id, reason: "r".repeat(500) },
        ));
        state.approval_mut().unwrap().choose(3);
        for width in 0..30 {
            for height in 0..14 {
                screen(&mut state, width, height);
            }
        }
    }

    #[test]
    fn tiny_viewports_drop_chrome_but_keep_the_prompt() {
        let (_, mut state) = state();
        type_text(&mut state, "hello");
        let (rows, cursor) = render(&mut state, 30, 5);
        assert_eq!(rows[3], "❯ hello", "no border when there is no room for one");
        assert_eq!(cursor, Some(Position::new(7, 3)));
        assert!(rows[4].contains("mock-model"));
        let rows = screen(&mut state, 30, 2);
        assert_eq!(rows[1], "❯ hello", "below four rows the status bar goes too");
    }

    #[test]
    fn numbers_and_costs_format_compactly() {
        assert_eq!(format_tokens(0), "0");
        assert_eq!(format_tokens(999), "999");
        assert_eq!(format_tokens(1_250), "1.2k");
        assert_eq!(format_tokens(999_999), "999.9k");
        assert_eq!(format_tokens(3_450_000), "3.4M");
        assert_eq!(format_cost(0), "$0.0000");
        assert_eq!(format_cost(1_230_000), "$0.0123");
        assert_eq!(format_cost(123_456_789_000), "$1234.56");
        assert_eq!(short_path(std::path::Path::new("/a/b/c")), "b/c");
        assert_eq!(short_path(std::path::Path::new("/")), "/");
    }

    #[test]
    fn the_cost_report_explains_priced_unpriced_and_partial_usage() {
        let (session, mut state) = state();
        let usage = Usage { input_tokens: 1_000_000, output_tokens: 100_000, ..Usage::default() };
        state.apply(Event::new(
            session.id,
            1,
            EventKind::RunFinished { reason: FinishReason::Completed, usage },
        ));
        assert!(cost_report(&state).contains("No pricing is configured for mock-model"));
        assert!(!screen(&mut state, 80, 10)[9].contains('$'));

        state.set_pricing(Some(ModelPricing::new(3_000_000, 15_000_000, 0, 0)));
        state.set_context_window(Some(200_000));
        let report = cost_report(&state);
        assert!(report.contains("input 1000000 · output 100000"));
        assert!(report.contains("Estimated cost: $0.0450"), "{report}");
        assert!(report.contains("of the window), estimated from the whole transcript"), "{report}");
        state.set_context_view_tokens(50_000);
        let report = cost_report(&state);
        assert!(
            report.contains("about 50000 tokens (~25% of the window), measured from what is sent"),
            "{report}"
        );
        assert!(screen(&mut state, 80, 10)[9].ends_with("$0.0450"));
    }
}
