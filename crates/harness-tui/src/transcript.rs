//! Rendering of transcript entries and the virtualised, cached transcript view.
//!
//! Each entry is wrapped to lines once and cached against its revision. A frame then
//! only copies the lines that are actually on screen, so drawing cost depends on the
//! viewport, not on the length of the conversation.

use harness_core::Role;
use ratatui::{
    Frame,
    layout::Rect,
    style::Style,
    text::{Line, Span},
    widgets::{Paragraph, Scrollbar, ScrollbarOrientation, ScrollbarState},
};

use crate::{
    AppState, NoticeLevel, Theme, ThemeName, ToolState, ToolStatus, TranscriptEntry,
    diff::{self, DiffKind, DiffLine},
    markdown::{self, MarkdownOptions},
    text::{self, hard_wrap, pad_to_width, wrap_spans},
    tools,
};

/// Output lines shown on a collapsed tool card.
const PREVIEW_LINES: usize = 4;
/// Diff lines shown on a collapsed tool card.
const PREVIEW_DIFF_LINES: usize = 14;
/// Output or diff lines shown on an expanded card; the rest is summarised.
const MAX_EXPANDED_LINES: usize = 400;
/// Report lines shown on a collapsed sub-agent card.
const PREVIEW_REPORT_LINES: usize = 8;
/// Rows one logical line of tool output or diff may wrap to on a collapsed card and on
/// an expanded one; the rest of the line is summarised. Without this a single
/// megabyte-long line (minified JSON, a base64 blob) fills thousands of rows.
const PREVIEW_ROWS_PER_LINE: usize = 3;
const EXPANDED_ROWS_PER_LINE: usize = 40;
/// Reasoning lines shown live while the model is still thinking.
const THINKING_TAIL_LINES: usize = 4;
/// Wrapped lines kept in memory for off-screen entries before they are dropped (their
/// heights are kept, and they are re-wrapped if scrolled back into view).
const MAX_CACHED_LINES: usize = 8_000;

/// Off-screen entries re-wrapped per frame after a layout change, and the bytes of
/// entry text that may take. Bounds the cost of a frame for any transcript length.
const SETTLE_ENTRIES_PER_FRAME: usize = 1_000;
const SETTLE_BYTES_PER_FRAME: usize = 512 * 1024;
/// Times the viewport is re-laid-out in one frame while stale entries in it change
/// height. It converges in two or three; the limit only guards against a loop.
const MAX_VIEWPORT_PASSES: usize = 8;

pub(crate) const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

/// Everything entry rendering depends on besides the entry itself.
pub(crate) struct RenderContext<'a> {
    pub theme: &'a Theme,
    pub width: usize,
    pub show_thinking: bool,
    pub expand_tools: bool,
    pub frame: u64,
    pub clock: std::time::Duration,
}

/// Whether the entry's appearance changes with the animation clock.
fn is_animated(entry: &TranscriptEntry) -> bool {
    match entry {
        TranscriptEntry::Tool(tool) => tool.state == ToolState::Running,
        TranscriptEntry::Message { streaming, text, .. } => *streaming && text.is_empty(),
        _ => false,
    }
}

/// Renders one entry to lines no wider than the context width.
pub(crate) fn render_entry(
    entry: &TranscriptEntry,
    context: &RenderContext<'_>,
) -> Vec<Line<'static>> {
    match entry {
        TranscriptEntry::Message { role, text, reasoning, streaming, .. } => {
            render_message(*role, text, reasoning, *streaming, context)
        }
        TranscriptEntry::Tool(tool) => render_tool(tool, context),
        TranscriptEntry::Notice { level, text } => render_notice(*level, text, context),
        TranscriptEntry::Diff { title, diff } => render_diff_entry(title, diff, context),
        TranscriptEntry::Compaction { summary, detail, expanded } => {
            render_compaction(summary, detail, *expanded, context)
        }
        TranscriptEntry::HookNote { text, expanded } => render_hook_note(text, *expanded, context),
    }
}

fn with_gutter(
    lines: Vec<Line<'static>>,
    first: Span<'static>,
    rest: &Span<'static>,
) -> Vec<Line<'static>> {
    let mut first = Some(first);
    lines
        .into_iter()
        .map(|line| {
            let mut spans = Vec::with_capacity(line.spans.len() + 1);
            spans.push(first.take().unwrap_or_else(|| rest.clone()));
            spans.extend(line.spans);
            Line::from(spans)
        })
        .collect()
}

fn render_message(
    role: Role,
    message: &str,
    reasoning: &str,
    streaming: bool,
    context: &RenderContext<'_>,
) -> Vec<Line<'static>> {
    let theme = context.theme;
    let inner = context.width.saturating_sub(2).max(1);
    let indent = Span::raw("  ");
    match role {
        Role::User => {
            let body = vec![Span::styled(text::sanitize(message).into_owned(), theme.text)];
            wrap_spans(&body, context.width, &[Span::styled("❯ ", theme.user)], &[indent])
        }
        Role::System | Role::Tool => {
            let body = vec![Span::styled(text::sanitize(message).into_owned(), theme.dim)];
            wrap_spans(&body, context.width, &[Span::styled("◆ ", theme.system)], &[indent])
        }
        Role::Assistant => {
            let mut lines =
                render_thinking(reasoning, streaming && message.is_empty(), inner, context);
            if !message.is_empty() {
                lines.extend(markdown::render(
                    message,
                    theme,
                    MarkdownOptions { width: inner, streaming },
                ));
            } else if reasoning.is_empty() {
                let frame = SPINNER[(context.frame % SPINNER.len() as u64) as usize];
                let waiting = if streaming { frame } else { "…" };
                lines.push(Line::styled(waiting, theme.dim));
            }
            with_gutter(lines, Span::styled("● ", theme.assistant), &indent)
        }
    }
}

/// How much of a streaming assistant message has been rendered for good.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct StreamProgress {
    /// Bytes of the message text whose rendering is final.
    text_bytes: usize,
    /// Length of the reasoning the thinking block was rendered from.
    reasoning_bytes: usize,
    /// Leading lines of the entry that are final.
    lines: usize,
    /// Whether any of the final lines come from the message text.
    has_text: bool,
}

/// Renders a streaming assistant message incrementally.
///
/// Markdown is re-parsed only from the last stable split point (see
/// [`markdown::stable_split`]); the lines before it are reused from `previous`. The
/// result is identical to [`render_message`], which the tests assert.
fn render_streaming(
    message: &str,
    reasoning: &str,
    context: &RenderContext<'_>,
    previous: Option<(StreamProgress, Vec<Line<'static>>)>,
) -> (Vec<Line<'static>>, StreamProgress) {
    let theme = context.theme;
    let inner = context.width.saturating_sub(2).max(1);
    let indent = Span::raw("  ");
    let gutter = |segment: Vec<Line<'static>>, lines: &mut Vec<Line<'static>>| {
        let first =
            if lines.is_empty() { Span::styled("● ", theme.assistant) } else { indent.clone() };
        lines.extend(with_gutter(segment, first, &indent));
    };
    let (mut progress, mut lines) = match previous {
        Some((progress, mut lines))
            if progress.reasoning_bytes == reasoning.len()
                && progress.lines <= lines.len()
                && progress.text_bytes <= message.len()
                && message.is_char_boundary(progress.text_bytes) =>
        {
            lines.truncate(progress.lines);
            (progress, lines)
        }
        _ => {
            let mut lines = Vec::new();
            gutter(render_thinking(reasoning, false, inner, context), &mut lines);
            let progress = StreamProgress {
                reasoning_bytes: reasoning.len(),
                lines: lines.len(),
                ..StreamProgress::default()
            };
            (progress, lines)
        }
    };

    let split = markdown::stable_split(message, progress.text_bytes);
    let segment =
        |source: &str, streaming: bool, lines: &mut Vec<Line<'static>>, has_text: &mut bool| {
            let rendered =
                markdown::render(source, theme, MarkdownOptions { width: inner, streaming });
            if rendered.is_empty() {
                return;
            }
            if *has_text {
                // The blank line between blocks, as the whole-message renderer emits it.
                gutter(vec![Line::default()], lines);
            }
            gutter(rendered, lines);
            *has_text = true;
        };
    segment(&message[progress.text_bytes..split], false, &mut lines, &mut progress.has_text);
    progress.text_bytes = split;
    progress.lines = lines.len();
    let mut has_text = progress.has_text;
    segment(&message[split..], true, &mut lines, &mut has_text);
    (lines, progress)
}

fn render_thinking(
    reasoning: &str,
    live: bool,
    width: usize,
    context: &RenderContext<'_>,
) -> Vec<Line<'static>> {
    if reasoning.trim().is_empty() {
        return Vec::new();
    }
    let theme = context.theme;
    let bar = [Span::styled("│ ", theme.thinking)];
    let body = vec![Span::styled(text::sanitize(reasoning.trim()).into_owned(), theme.thinking)];
    let wrapped = wrap_spans(&body, width, &bar, &bar);
    let spinner = SPINNER[(context.frame % SPINNER.len() as u64) as usize];
    let mut lines = Vec::new();
    if context.show_thinking {
        let title =
            if live { format!("✻ Thinking {spinner}") } else { "✻ Thinking".to_owned() };
        lines.push(Line::styled(title, theme.thinking));
        lines.extend(wrapped);
    } else if live {
        lines.push(Line::styled(format!("✻ Thinking {spinner}"), theme.thinking));
        let skip = wrapped.len().saturating_sub(THINKING_TAIL_LINES);
        lines.extend(wrapped.into_iter().skip(skip));
    } else {
        let count = wrapped.len();
        lines.push(Line::styled(
            text::truncate(
                &format!("✻ Thought · {count} line{} (ctrl+t to show)", plural(count)),
                width,
            ),
            theme.thinking,
        ));
    }
    lines
}

/// Untrusted text made safe to show on one line.
fn clean_line(text: &str) -> String {
    text::sanitize(text).replace('\n', " ")
}

fn plural(count: usize) -> &'static str {
    if count == 1 { "" } else { "s" }
}

fn render_notice(
    level: NoticeLevel,
    message: &str,
    context: &RenderContext<'_>,
) -> Vec<Line<'static>> {
    let theme = context.theme;
    let (icon, style) = match level {
        NoticeLevel::Info => ("ℹ ", theme.info),
        NoticeLevel::Warning => ("⚠ ", theme.warning),
        NoticeLevel::Error => ("✗ ", theme.error),
    };
    let body = vec![Span::styled(text::sanitize(message).into_owned(), style)];
    wrap_spans(&body, context.width, &[Span::styled(icon, style)], &[Span::raw("  ")])
}

/// A slim divider marking where earlier conversation was replaced by a summary in the
/// model's view. Expanded, it shows the summary the model now works from.
fn render_compaction(
    summary: &str,
    detail: &str,
    expanded: bool,
    context: &RenderContext<'_>,
) -> Vec<Line<'static>> {
    let theme = context.theme;
    let expanded = expanded || context.expand_tools;
    let has_summary = !summary.trim().is_empty();
    let mut label = String::from("context compacted");
    let detail = text::sanitize(detail).replace('\n', " ");
    if !detail.trim().is_empty() {
        label.push_str(" · ");
        label.push_str(detail.trim());
    }
    if has_summary && !expanded {
        label.push_str(" · click to read");
    }
    // "── label ──…" filled to the width; the label gives way before the rule does.
    let label = text::truncate(&label, context.width.saturating_sub(6));
    let mut spans = vec![Span::styled("── ", theme.rule), Span::styled(label, theme.dim)];
    let used = text::spans_width(&spans);
    if context.width > used + 1 {
        spans.push(Span::styled(format!(" {}", "─".repeat(context.width - used - 1)), theme.rule));
    }
    if text::spans_width(&spans) > context.width {
        spans = vec![Span::styled("─".repeat(context.width), theme.rule)];
    }
    let mut lines = vec![Line::from(spans)];
    if expanded && has_summary {
        let inner = context.width.saturating_sub(2).max(1);
        let body =
            markdown::render(summary, theme, MarkdownOptions { width: inner, streaming: false });
        let hidden = body.len().saturating_sub(MAX_EXPANDED_LINES);
        let bar = Span::styled("│ ", theme.thinking);
        lines.extend(with_gutter(
            body.into_iter().take(MAX_EXPANDED_LINES).collect(),
            bar.clone(),
            &bar,
        ));
        lines.extend(hidden_hint(hidden, false, false, context));
    }
    lines
}

/// Text a hook injected into the conversation: a dim note, not a prompt the user typed.
fn render_hook_note(note: &str, expanded: bool, context: &RenderContext<'_>) -> Vec<Line<'static>> {
    let theme = context.theme;
    let expanded = expanded || context.expand_tools;
    let label = [Span::styled("⚑ hook ", theme.dim.patch(theme.strong))];
    let indent = [Span::raw("  ")];
    let body = [Span::styled(text::sanitize(note.trim()).into_owned(), theme.dim)];
    let wrapped = if context.width > 12 {
        wrap_spans(&body, context.width, &label, &[Span::raw("       ")])
    } else {
        wrap_spans(&body, context.width, &[Span::styled("⚑ ", theme.dim)], &indent)
    };
    let limit = if expanded { MAX_EXPANDED_LINES } else { PREVIEW_LINES };
    let hidden = wrapped.len().saturating_sub(limit);
    let mut lines: Vec<Line<'static>> = wrapped.into_iter().take(limit).collect();
    lines.extend(hidden_hint(hidden, false, !expanded, context));
    lines
}

fn diff_style(kind: DiffKind, theme: &Theme) -> Style {
    match kind {
        DiffKind::Added => theme.diff_added,
        DiffKind::Removed => theme.diff_removed,
        DiffKind::Hunk => theme.diff_hunk,
        DiffKind::Meta => theme.diff_meta,
        DiffKind::Context => theme.tool_output,
    }
}

/// Renders diff lines indented by four cells, with changed lines tinted across the full
/// width. Returns the rendered lines; at most `limit` source lines are consumed.
fn render_diff_lines(
    lines: &[DiffLine],
    limit: usize,
    expanded: bool,
    context: &RenderContext<'_>,
) -> Vec<Line<'static>> {
    let theme = context.theme;
    let inner = context.width.saturating_sub(4).max(1);
    let mut output = Vec::new();
    let rows_per_line = if expanded { EXPANDED_ROWS_PER_LINE } else { PREVIEW_ROWS_PER_LINE };
    for line in lines.iter().take(limit) {
        let style = diff_style(line.kind, theme);
        // Clip before sanitising and wrapping, so a huge line costs what is shown.
        // The marker takes the first cell of the first row.
        let (shown, note) =
            clip_source_line(&line.text, row_budget(inner, rows_per_line).saturating_sub(1));
        let content = format!("{}{shown}", line.marker());
        let tinted = matches!(line.kind, DiffKind::Added | DiffKind::Removed);
        let mut spans = vec![Span::styled(content, style)];
        spans.extend(note.map(|note| Span::styled(note, theme.dim)));
        for row in hard_wrap(&spans, inner) {
            let mut spans = vec![Span::raw("    ")];
            let mut row = row;
            if tinted {
                pad_to_width(&mut row, inner, style);
            }
            spans.extend(row);
            output.push(Line::from(spans));
        }
    }
    output
}

/// Sanitises one logical line of untrusted output and clips it to `max_cells` cells
/// (see [`text::clip_line`]). Only a bounded prefix of a huge line is ever sanitised.
fn clip_source_line(line: &str, max_cells: usize) -> (String, Option<String>) {
    // Escape sequences and tabs change the length; a generous prefix always suffices
    // to fill the budget, and anything beyond it is counted as hidden.
    let mut prefix_end = line.len().min(max_cells.saturating_mul(8).saturating_add(64));
    while !line.is_char_boundary(prefix_end) {
        prefix_end -= 1;
    }
    let clean = text::sanitize(&line[..prefix_end]).replace('\n', " ");
    let beyond = line[prefix_end..].chars().count();
    let (shown, note) = text::clip_line(&clean, max_cells, beyond);
    (shown.to_owned(), note)
}

/// Cells of text that are certain to wrap into `rows` rows of `width` cells: a wide
/// character that does not fit at the end of a row leaves one cell unused.
const fn row_budget(width: usize, rows: usize) -> usize {
    width.saturating_sub(1).saturating_mul(rows)
}

fn hidden_hint(
    hidden: usize,
    truncated: bool,
    expandable: bool,
    context: &RenderContext<'_>,
) -> Option<Line<'static>> {
    if hidden == 0 && !truncated {
        return None;
    }
    let mut hint = String::from("    ");
    if hidden > 0 {
        hint.push_str(&format!("… +{hidden} line{}", plural(hidden)));
        if expandable {
            hint.push_str(" (ctrl+o or click to expand)");
        }
    }
    if truncated {
        hint.push_str(if hidden > 0 { " · truncated" } else { "… output truncated" });
    }
    Some(Line::styled(text::truncate(&hint, context.width), context.theme.dim))
}

/// A sub-agent (`task`) call: who was asked to do what, a live timer while it works,
/// and afterwards its report as Markdown with what the delegation cost.
fn render_task(tool: &ToolStatus, context: &RenderContext<'_>) -> Vec<Line<'static>> {
    let theme = context.theme;
    let expanded = tool.expanded || context.expand_tools;
    let argument = |key: &str| {
        tool.arguments
            .get(key)
            .and_then(serde_json::Value::as_str)
            .map(|value| text::sanitize(value).replace('\n', " "))
            .filter(|value| !value.trim().is_empty())
    };
    let agent = tool
        .report
        .as_ref()
        .map(|report| text::sanitize(&report.agent).replace('\n', " "))
        .filter(|agent| !agent.is_empty())
        .or_else(|| argument("agent"))
        .unwrap_or_else(|| "agent".to_owned());
    let description = argument("description").unwrap_or_default();

    let (mut status, status_style) = match tool.state {
        ToolState::Running => {
            let elapsed = context.clock.saturating_sub(tool.started_at);
            let spinner = SPINNER[(context.frame % SPINNER.len() as u64) as usize];
            (format!("{spinner} {}", tools::format_duration(elapsed)), theme.tool_running)
        }
        ToolState::Succeeded => (
            format!("✓ {}", tools::format_duration(tool.duration.unwrap_or_default())),
            theme.tool_ok,
        ),
        ToolState::Failed => (
            format!("✗ failed · {}", tools::format_duration(tool.duration.unwrap_or_default())),
            theme.tool_error,
        ),
        ToolState::Cancelled => ("⊘ cancelled".to_owned(), theme.dim),
    };
    if let Some(report) = &tool.report {
        status.push_str(&format!(" · {} step{}", report.steps, plural(report.steps as usize)));
        status.push_str(&format!(
            " · ↑{} ↓{}",
            crate::ui::format_tokens(report.usage.input_tokens),
            crate::ui::format_tokens(report.usage.output_tokens)
        ));
        match report.finish_reason {
            Some(harness_core::FinishReason::MaxSteps) => status.push_str(" · hit step limit"),
            Some(harness_core::FinishReason::MaxTokens) => status.push_str(" · cut off"),
            _ => {}
        }
    }

    let icon = tools::icon(&tool.name);
    let budget = context.width.saturating_sub(2 + text::display_width(&status) + 2).max(1);
    let agent = text::truncate(&agent, budget);
    let description =
        text::truncate(&description, budget.saturating_sub(text::display_width(&agent) + 1));
    let mut header = vec![
        Span::styled(format!("{icon} "), status_style),
        Span::styled(agent.clone(), theme.accent),
    ];
    if !description.is_empty() {
        header.push(Span::styled(format!(" {description}"), theme.text));
    }
    header.push(Span::raw("  "));
    header.push(Span::styled(status, status_style));
    if text::spans_width(&header) > context.width {
        header = vec![
            Span::styled(format!("{icon} "), status_style),
            Span::styled(text::truncate(&agent, context.width.saturating_sub(2)), theme.accent),
        ];
    }
    let mut lines = vec![Line::from(header)];

    let inner = context.width.saturating_sub(4).max(1);
    let bar = Span::styled("  │ ", theme.dim);
    if tool.state == ToolState::Running || (expanded && tool.output.is_empty()) {
        // Until there is a report, an expanded card shows what was asked.
        if expanded && let Some(prompt) = argument("prompt") {
            let body = [Span::styled(prompt, theme.dim)];
            let wrapped = wrap_spans(&body, inner, &[], &[]);
            let hidden = wrapped.len().saturating_sub(MAX_EXPANDED_LINES);
            lines.extend(with_gutter(
                wrapped.into_iter().take(MAX_EXPANDED_LINES).collect(),
                bar.clone(),
                &bar,
            ));
            lines.extend(hidden_hint(hidden, false, false, context));
        }
        return lines;
    }
    let output = tool.output.trim_end();
    if output.is_empty() {
        lines.extend(hidden_hint(0, tool.truncated, false, context));
        return lines;
    }
    let body = if tool.state == ToolState::Failed {
        let spans = [Span::styled(text::sanitize(output).into_owned(), theme.tool_error)];
        wrap_spans(&spans, inner, &[], &[])
    } else {
        markdown::render(output, theme, MarkdownOptions { width: inner, streaming: false })
    };
    let limit = if expanded { MAX_EXPANDED_LINES } else { PREVIEW_REPORT_LINES };
    let hidden = body.len().saturating_sub(limit);
    lines.extend(with_gutter(body.into_iter().take(limit).collect(), bar.clone(), &bar));
    lines.extend(hidden_hint(hidden, tool.truncated, !expanded, context));
    lines
}

fn render_tool(tool: &ToolStatus, context: &RenderContext<'_>) -> Vec<Line<'static>> {
    if tool.name == harness_runtime::TASK_TOOL {
        return render_task(tool, context);
    }
    let theme = context.theme;
    let expanded = tool.expanded || context.expand_tools;
    let diffs =
        diff::for_tool(&tool.name, &tool.arguments).filter(|_| tool.state != ToolState::Failed);

    let (status, status_style) = match tool.state {
        ToolState::Running => {
            let elapsed = context.clock.saturating_sub(tool.started_at);
            let spinner = SPINNER[(context.frame % SPINNER.len() as u64) as usize];
            (format!("{spinner} {}", tools::format_duration(elapsed)), theme.tool_running)
        }
        ToolState::Succeeded => (
            format!("✓ {}", tools::format_duration(tool.duration.unwrap_or_default())),
            theme.tool_ok,
        ),
        ToolState::Failed => (
            format!("✗ failed · {}", tools::format_duration(tool.duration.unwrap_or_default())),
            theme.tool_error,
        ),
        ToolState::Cancelled => ("⊘ cancelled".to_owned(), theme.dim),
    };
    let counts = diffs.as_ref().map(|files| {
        files
            .iter()
            .fold((0, 0), |(added, removed), file| (added + file.added, removed + file.removed))
    });
    let counts_text = counts.map(|(added, removed)| (format!("+{added}"), format!("−{removed}")));
    let reserved = text::display_width(&status)
        + 2
        + counts_text.as_ref().map_or(0, |(added, removed)| {
            text::display_width(added) + text::display_width(removed) + 3
        });

    let icon = tools::icon(&tool.name);
    let name_budget = context.width.saturating_sub(2 + reserved).max(1);
    let tool_name = text::sanitize(&tool.name).replace('\n', " ");
    let name = text::truncate(&tool_name, name_budget);
    let summary_budget = name_budget.saturating_sub(text::display_width(&name) + 1);
    let summary = text::truncate(&tools::summarize(&tool.name, &tool.arguments), summary_budget);
    let mut header =
        vec![Span::styled(format!("{icon} "), status_style), Span::styled(name, theme.tool_name)];
    if !summary.is_empty() {
        header.push(Span::styled(format!(" {summary}"), theme.text));
    }
    if let Some((added, removed)) = counts_text {
        header.push(Span::raw("  "));
        header.push(Span::styled(added, theme.diff_added));
        header.push(Span::raw(" "));
        header.push(Span::styled(removed, theme.diff_removed));
    }
    header.push(Span::raw("  "));
    header.push(Span::styled(status, status_style));
    if text::spans_width(&header) > context.width {
        // Too narrow for the full header: keep what identifies the call.
        header = vec![
            Span::styled(format!("{icon} "), status_style),
            Span::styled(
                text::truncate(&tool_name, context.width.saturating_sub(2)),
                theme.tool_name,
            ),
        ];
    }
    let mut lines = vec![Line::from(header)];

    if let Some(files) = diffs {
        let limit = if expanded { MAX_EXPANDED_LINES } else { PREVIEW_DIFF_LINES };
        let mut budget = limit;
        let mut hidden = 0;
        let multiple = files.len() > 1;
        for file in &files {
            if multiple && budget > 0 {
                lines.push(Line::styled(
                    format!(
                        "    {}",
                        text::truncate(&clean_line(&file.path), context.width.saturating_sub(4))
                    ),
                    theme.diff_meta,
                ));
            }
            let shown = file.lines.len().min(budget);
            lines.extend(render_diff_lines(&file.lines, shown, expanded, context));
            budget -= shown;
            hidden += file.lines.len() - shown;
        }
        lines.extend(hidden_hint(hidden, false, !expanded, context));
        return lines;
    }

    // The pinned task panel shows the list; the card only records that it changed.
    let in_panel = matches!(tool.name.as_str(), "todo_write" | "todo_read")
        && tool.state == ToolState::Succeeded
        && !expanded;
    let output = if in_panel { "" } else { tool.output.trim_end() };
    if output.is_empty() {
        lines.extend(hidden_hint(0, tool.truncated, false, context));
        return lines;
    }
    let limit = if expanded { MAX_EXPANDED_LINES } else { PREVIEW_LINES };
    let style = if tool.state == ToolState::Failed { theme.tool_error } else { theme.tool_output };
    let inner = context.width.saturating_sub(4).max(1);
    let rows_per_line = if expanded { EXPANDED_ROWS_PER_LINE } else { PREVIEW_ROWS_PER_LINE };
    let mut total = 0usize;
    for (index, line) in output.lines().enumerate() {
        total += 1;
        if index >= limit {
            continue;
        }
        let (shown, note) = clip_source_line(line, row_budget(inner, rows_per_line));
        let mut spans = vec![Span::styled(shown, style)];
        spans.extend(note.map(|note| Span::styled(note, theme.dim)));
        for (row_index, row) in hard_wrap(&spans, inner).into_iter().enumerate() {
            let gutter = if index == 0 && row_index == 0 { "  ⎿ " } else { "    " };
            let mut spans = vec![Span::styled(gutter, theme.dim)];
            spans.extend(row);
            lines.push(Line::from(spans));
        }
    }
    lines.extend(hidden_hint(total.saturating_sub(limit), tool.truncated, !expanded, context));
    lines
}

fn render_diff_entry(
    title: &str,
    diff_text: &str,
    context: &RenderContext<'_>,
) -> Vec<Line<'static>> {
    let theme = context.theme;
    let parsed = diff::parse_unified(diff_text);
    let (added, removed) = diff::counts(&parsed);
    let mut lines = vec![Line::from(vec![
        Span::styled("± ", theme.info),
        Span::styled(
            text::truncate(&clean_line(title), context.width.saturating_sub(16)),
            theme.tool_name,
        ),
        Span::raw("  "),
        Span::styled(format!("+{added}"), theme.diff_added),
        Span::raw(" "),
        Span::styled(format!("−{removed}"), theme.diff_removed),
    ])];
    let limit = if context.expand_tools { MAX_EXPANDED_LINES } else { 60 };
    lines.extend(render_diff_lines(&parsed, limit, context.expand_tools, context));
    lines.extend(hidden_hint(
        parsed.len().saturating_sub(limit),
        false,
        !context.expand_tools,
        context,
    ));
    lines
}

/// Counters describing how much work rendering has done; used to assert that work stays
/// proportional to what changed and what is visible.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct RenderStats {
    /// Entries wrapped to lines (cache misses).
    pub entries_rendered: u64,
    /// Lines copied into frames.
    pub lines_drawn: u64,
    /// Bytes of streaming assistant text parsed as Markdown. While a message streams,
    /// only its unfinished tail is re-parsed, so this grows with the tail, not the message.
    pub streamed_bytes_parsed: u64,
}

/// Everything besides an entry's own content that decides how it wraps.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct ViewKey {
    width: usize,
    theme: ThemeName,
    show_thinking: bool,
    expand_tools: bool,
}

struct CachedEntry {
    revision: u64,
    /// Animation frame the lines were rendered at; zero for static entries.
    frame: u64,
    /// The layout generation (see [`TranscriptView::generation`]) the lines were
    /// wrapped for. Lines from an older generation are stale.
    generation: u64,
    /// Exact when the entry is fresh; otherwise the last known height or an estimate.
    height: usize,
    /// `None` once evicted; the height stays valid.
    lines: Option<Vec<Line<'static>>>,
    /// Incremental progress, for assistant messages that are still streaming.
    stream: Option<StreamProgress>,
}

/// Where the viewport was in the last frame, in terms that survive off-screen entries
/// changing height: the entry at its top and the line within that entry.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Anchor {
    entry: usize,
    line: usize,
    /// The scroll offset this corresponded to. If the state's offset differs, the
    /// user has scrolled since, and the anchor no longer applies.
    offset: usize,
}

/// The transcript viewport: a per-entry line cache plus the scroll window over it.
///
/// Entries are wrapped lazily. What is on screen is always exact; everything else is
/// brought up to date a bounded amount per frame (1,000 entries or 512 KiB of text), using
/// each entry's previous height (or an estimate) until then. A resize or a theme change
/// therefore costs one viewport of wrapping immediately, however long the session is,
/// and [`TranscriptView::is_settling`] asks for further frames to finish the rest.
#[derive(Default)]
pub struct TranscriptView {
    key: Option<ViewKey>,
    /// The transcript epoch the cache was built for.
    epoch: Option<u64>,
    /// Bumped whenever the key changes; entries wrapped for an earlier one are stale.
    generation: u64,
    entries: Vec<CachedEntry>,
    cached_lines: usize,
    stats: RenderStats,
    area: Rect,
    /// Entry index drawn on each viewport row of the last frame.
    rows: Vec<Option<usize>>,
    /// First transcript line of each entry in the last frame.
    tops: Vec<usize>,
    anchor: Option<Anchor>,
    /// Entries still waiting to be wrapped for the current layout.
    pending: usize,
}

impl TranscriptView {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub const fn stats(&self) -> RenderStats {
        self.stats
    }

    /// Whether off-screen entries are still being wrapped for the current layout. The
    /// caller should draw another frame soon; scroll bounds are approximate until then.
    #[must_use]
    pub const fn is_settling(&self) -> bool {
        self.pending > 0
    }

    /// Height of the viewport in the last frame, for page scrolling.
    #[must_use]
    pub fn page_height(&self) -> usize {
        usize::from(self.area.height).max(1)
    }

    /// The transcript entry drawn at a terminal cell in the last frame, for mouse hits.
    #[must_use]
    pub fn entry_at(&self, column: u16, row: u16) -> Option<usize> {
        let inside = column >= self.area.x
            && column < self.area.x.saturating_add(self.area.width)
            && row >= self.area.y;
        if !inside {
            return None;
        }
        self.rows.get(usize::from(row - self.area.y)).copied().flatten()
    }

    /// The transcript line an entry started at in the last frame, for jumping to it.
    #[must_use]
    pub(crate) fn entry_top(&self, index: usize) -> Option<usize> {
        self.tops.get(index).copied()
    }

    fn gap_after(transcript: &[TranscriptEntry], index: usize) -> usize {
        match (transcript.get(index), transcript.get(index + 1)) {
            (_, None) => 0,
            // Consecutive tool cards stack tightly.
            (Some(TranscriptEntry::Tool(_)), Some(TranscriptEntry::Tool(_))) => 0,
            _ => 1,
        }
    }

    /// A rough height for an entry that has never been wrapped, so the scroll bounds
    /// are plausible until it is.
    fn estimate_height(entry: &TranscriptEntry, width: usize) -> usize {
        let bytes = match entry {
            TranscriptEntry::Message { text, .. }
            | TranscriptEntry::Notice { text, .. }
            | TranscriptEntry::HookNote { text, .. } => text.len(),
            TranscriptEntry::Tool(_) => width,
            TranscriptEntry::Diff { .. } => width * 8,
            TranscriptEntry::Compaction { .. } => 0,
        };
        1 + bytes / width.max(1)
    }

    /// How much wrapping an entry costs, for the per-frame budget.
    fn weight(entry: &TranscriptEntry) -> usize {
        256 + match entry {
            TranscriptEntry::Message { text, reasoning, .. } => text.len() + reasoning.len(),
            TranscriptEntry::Tool(tool) => tool.output.len().min(64 * 1024),
            TranscriptEntry::Notice { text, .. } | TranscriptEntry::HookNote { text, .. } => {
                text.len()
            }
            TranscriptEntry::Diff { diff, .. } => diff.len(),
            TranscriptEntry::Compaction { summary, .. } => summary.len(),
        }
    }

    /// The animation frame an entry's rendering depends on (zero if it is static).
    fn entry_frame(entry: &TranscriptEntry, context: &RenderContext<'_>) -> u64 {
        if is_animated(entry) { context.frame + 1 } else { 0 }
    }

    fn is_fresh(&self, index: usize, revision: u64, entry_frame: u64) -> bool {
        self.entries.get(index).is_some_and(|cached| {
            cached.generation == self.generation
                && cached.revision == revision
                && cached.frame == entry_frame
        })
    }

    /// Wraps one entry for the current layout and caches the result.
    fn refresh(
        &mut self,
        index: usize,
        entry: &TranscriptEntry,
        revision: u64,
        context: &RenderContext<'_>,
    ) {
        let generation = self.generation;
        let (lines, stream) = match entry {
            TranscriptEntry::Message {
                role: Role::Assistant,
                text,
                reasoning,
                streaming: true,
                ..
            } if !text.is_empty() => {
                // Reuse the finished part of the previous render of this message, if it
                // was wrapped for this layout.
                let previous = self.entries.get_mut(index).and_then(|cached| {
                    if cached.generation != generation {
                        return None;
                    }
                    let progress = cached.stream?;
                    let lines = cached.lines.take()?;
                    self.cached_lines -= lines.len();
                    Some((progress, lines))
                });
                let reused = previous.as_ref().map_or(0, |(progress, _)| progress.text_bytes);
                let (lines, progress) = render_streaming(text, reasoning, context, previous);
                // A discarded cache re-parses everything; either way this is an upper
                // bound on the Markdown parsed for this frame.
                let parsed =
                    if progress.text_bytes >= reused { text.len() - reused } else { text.len() };
                self.stats.streamed_bytes_parsed += parsed as u64;
                (lines, Some(progress))
            }
            _ => (render_entry(entry, context), None),
        };
        self.stats.entries_rendered += 1;
        self.cached_lines += lines.len();
        let cached = CachedEntry {
            revision,
            frame: Self::entry_frame(entry, context),
            generation,
            height: lines.len(),
            lines: Some(lines),
            stream,
        };
        if let Some(slot) = self.entries.get_mut(index) {
            self.cached_lines -= slot.lines.as_ref().map_or(0, Vec::len);
            *slot = cached;
        }
    }

    /// Recomputes every entry's first line from the current heights. Returns the total.
    fn layout(&mut self, transcript: &[TranscriptEntry]) -> usize {
        self.tops.clear();
        let mut total = 0;
        for (index, cached) in self.entries.iter().enumerate() {
            self.tops.push(total);
            total += cached.height + Self::gap_after(transcript, index);
        }
        total
    }

    /// The entry whose lines (or trailing gap) contain transcript line `offset`.
    fn entry_containing(&self, offset: usize) -> usize {
        self.tops.partition_point(|top| *top <= offset).saturating_sub(1)
    }

    /// Where the viewport starts: at the end when following, at the anchored entry when
    /// the user has not scrolled since the last frame, otherwise where the user put it.
    fn viewport_offset(&self, follow: bool, requested: usize, max_offset: usize) -> usize {
        if follow {
            return max_offset;
        }
        let anchored = self.anchor.filter(|anchor| anchor.offset == requested).and_then(|anchor| {
            let top = self.tops.get(anchor.entry)?;
            let next = self.tops.get(anchor.entry + 1).copied().unwrap_or(usize::MAX);
            Some((top + anchor.line).min(next.saturating_sub(1)))
        });
        anchored.unwrap_or(requested).min(max_offset)
    }

    /// Draws the visible slice of the transcript into `area` and updates the scroll
    /// bounds in `state`.
    pub(crate) fn draw(&mut self, frame: &mut Frame, area: Rect, state: &mut AppState) {
        self.area = area;
        self.rows.clear();
        if area.width == 0 || area.height == 0 {
            // Nothing can be wrapped for no width; whatever is stale waits for a size.
            self.tops.clear();
            self.pending = 0;
            return;
        }
        let scrollbar_width = usize::from(area.width > 8);
        let width = usize::from(area.width) - scrollbar_width;
        let height = usize::from(area.height);
        let key = ViewKey {
            width,
            theme: state.theme().name,
            show_thinking: state.shows_thinking(),
            expand_tools: state.expands_tools(),
        };
        if self.epoch != Some(state.epoch()) {
            // The transcript was rebuilt: cached entries no longer line up with it.
            self.epoch = Some(state.epoch());
            self.entries.clear();
            self.cached_lines = 0;
            self.anchor = None;
        }
        if self.key != Some(key) {
            // Every entry is now stale, but keeps its old height until it is re-wrapped.
            self.key = Some(key);
            self.generation += 1;
        }
        let theme = state.theme().clone();
        let context = RenderContext {
            theme: &theme,
            width,
            show_thinking: key.show_thinking,
            expand_tools: key.expand_tools,
            frame: state.animation_frame(),
            clock: state.clock(),
        };
        let follow = state.scroll().is_following();
        let requested = state.scroll().offset();

        let transcript = state.transcript();
        for removed in self.entries.drain(transcript.len().min(self.entries.len())..) {
            self.cached_lines -= removed.lines.as_ref().map_or(0, Vec::len);
        }
        for entry in &transcript[self.entries.len()..] {
            self.entries.push(CachedEntry {
                revision: 0,
                frame: 0,
                generation: 0,
                height: Self::estimate_height(entry, width),
                lines: None,
                stream: None,
            });
        }
        if transcript.is_empty() {
            self.tops.clear();
            self.pending = 0;
            self.anchor = None;
            state.scroll_mut().set_max_offset(0);
            self.draw_welcome(frame, area, &theme);
            return;
        }

        // Step 1: make what is on screen exact. Wrapping a stale entry can change its
        // height and so what is on screen, so repeat until the viewport is stable.
        let mut offset;
        let mut max_offset;
        let mut passes = 0;
        loop {
            let total = self.layout(transcript);
            max_offset = total.saturating_sub(height);
            offset = self.viewport_offset(follow, requested, max_offset);
            let mut changed = false;
            let mut index = self.entry_containing(offset);
            while index < transcript.len() && self.tops[index] < offset + height {
                let revision = state.entry_revision(index);
                let entry = &transcript[index];
                if !self.is_fresh(index, revision, Self::entry_frame(entry, &context)) {
                    self.refresh(index, entry, revision, &context);
                    changed = true;
                }
                index += 1;
            }
            passes += 1;
            if !changed || passes >= MAX_VIEWPORT_PASSES {
                break;
            }
        }
        // From here on the viewport is pinned to an entry, not to a line number, so
        // re-wrapping entries above it cannot move what is shown.
        let first = self.entry_containing(offset);
        let pinned = Anchor { entry: first, line: offset - self.tops[first], offset: requested };
        if !follow {
            self.anchor = Some(pinned);
        }

        // Step 2: bring a bounded number of off-screen entries up to date, newest
        // first. The rest keep their old heights and are counted as pending.
        let mut entries_left = SETTLE_ENTRIES_PER_FRAME;
        let mut bytes_left = SETTLE_BYTES_PER_FRAME;
        let mut settled_any = false;
        self.pending = 0;
        for index in (0..transcript.len()).rev() {
            let revision = state.entry_revision(index);
            let entry = &transcript[index];
            if self.is_fresh(index, revision, Self::entry_frame(entry, &context)) {
                continue;
            }
            if entries_left == 0 || bytes_left == 0 {
                self.pending += 1;
                continue;
            }
            self.refresh(index, entry, revision, &context);
            entries_left -= 1;
            bytes_left = bytes_left.saturating_sub(Self::weight(entry));
            settled_any = true;
        }
        if settled_any {
            let total = self.layout(transcript);
            max_offset = total.saturating_sub(height);
            offset = self.viewport_offset(follow, requested, max_offset);
        }

        state.scroll_mut().set_max_offset(max_offset);
        if !follow {
            state.scroll_mut().reposition(offset);
        }
        self.anchor = (!follow).then(|| {
            let entry = self.entry_containing(offset);
            Anchor { entry, line: offset - self.tops[entry], offset: state.scroll().offset() }
        });
        let transcript = state.transcript();

        // Step 3: copy only the lines inside the viewport.
        let mut visible: Vec<Line<'static>> = Vec::with_capacity(height);
        let first_visible = self.entry_containing(offset);
        let mut last_visible = first_visible;
        for index in first_visible..transcript.len() {
            let top = self.tops[index];
            if top >= offset + height {
                break;
            }
            last_visible = index;
            let revision = state.entry_revision(index);
            let stale =
                !self.is_fresh(index, revision, Self::entry_frame(&transcript[index], &context));
            if stale || self.entries[index].lines.is_none() {
                // Evicted lines, or an entry the bounded passes above did not reach.
                self.refresh(index, &transcript[index], revision, &context);
            }
            let gap = Self::gap_after(transcript, index);
            let lines = self.entries[index].lines.as_deref().unwrap_or(&[]);
            let skip = offset.saturating_sub(top);
            for line in lines.iter().skip(skip) {
                if visible.len() == height {
                    break;
                }
                visible.push(line.clone());
                self.rows.push(Some(index));
            }
            if gap > 0 && skip <= lines.len() && visible.len() < height {
                visible.push(Line::default());
                self.rows.push(None);
            }
        }
        self.stats.lines_drawn += visible.len() as u64;

        // Keep memory bounded: drop wrapped lines of off-screen entries, keeping heights.
        if self.cached_lines > MAX_CACHED_LINES {
            for (index, cached) in self.entries.iter_mut().enumerate() {
                if (index < first_visible || index > last_visible)
                    && let Some(lines) = cached.lines.take()
                {
                    self.cached_lines -= lines.len();
                    // Without its lines a streaming entry cannot be continued from.
                    cached.stream = None;
                }
            }
        }

        let text_area = Rect { width: area.width - scrollbar_width as u16, ..area };
        frame.render_widget(Paragraph::new(visible), text_area);
        if scrollbar_width > 0 && max_offset > 0 {
            let mut scrollbar = ScrollbarState::new(max_offset).position(offset);
            frame.render_stateful_widget(
                Scrollbar::new(ScrollbarOrientation::VerticalRight)
                    .begin_symbol(None)
                    .end_symbol(None)
                    .track_symbol(Some(" "))
                    .thumb_symbol("▐")
                    .style(theme.dim),
                area,
                &mut scrollbar,
            );
        }
        if !state.scroll().is_following() && area.width >= 24 {
            let label = " ↓ more below · End to follow ";
            let label_width = text::display_width(label) as u16;
            let hint = Rect {
                x: area.x + area.width.saturating_sub(label_width + 2),
                y: area.y + area.height - 1,
                width: label_width,
                height: 1,
            };
            frame.render_widget(Paragraph::new(Line::styled(label, theme.popup_selected)), hint);
        }
    }

    fn draw_welcome(&self, frame: &mut Frame, area: Rect, theme: &Theme) {
        let lines = vec![
            Line::from(vec![
                Span::styled("● ", theme.accent),
                Span::styled("Harness", theme.accent),
                Span::styled(" — a coding agent in your terminal", theme.dim),
            ]),
            Line::default(),
            Line::styled("  Ask for a change, a review, or an explanation.", theme.text),
            Line::styled("  /  commands    @  attach a file path    ?  keys and help", theme.dim),
            Line::styled(
                "  Shift+Tab cycles the permission mode: plan, ask, accept-edits, auto.",
                theme.dim,
            ),
            Line::styled("  Shift+Enter (or Alt+Enter, Ctrl+J) inserts a new line.", theme.dim),
        ];
        frame.render_widget(Paragraph::new(lines), area);
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use harness_core::{Event, EventKind, Message, MessageId, Session, ToolCall, ToolResult};
    use ratatui::{Terminal, backend::TestBackend};
    use serde_json::json;

    use super::*;
    use crate::text::line_text;

    fn context(theme: &Theme, width: usize) -> RenderContext<'_> {
        RenderContext {
            theme,
            width,
            show_thinking: false,
            expand_tools: false,
            frame: 0,
            clock: Duration::from_secs(10),
        }
    }

    fn tool(
        name: &str,
        arguments: serde_json::Value,
        state: ToolState,
        output: &str,
    ) -> ToolStatus {
        ToolStatus {
            id: "call".into(),
            name: name.into(),
            arguments,
            state,
            output: output.into(),
            duration: Some(Duration::from_millis(17)),
            truncated: false,
            started_at: Duration::from_millis(8_800),
            expanded: false,
            report: None,
        }
    }

    fn rendered(entry: &TranscriptEntry, context: &RenderContext<'_>) -> Vec<String> {
        render_entry(entry, context).iter().map(line_text).collect()
    }

    fn buffer_text(terminal: &Terminal<TestBackend>) -> Vec<String> {
        let buffer = terminal.backend().buffer();
        (0..buffer.area.height)
            .map(|row| {
                (0..buffer.area.width)
                    .map(|column| buffer[(column, row)].symbol())
                    .collect::<String>()
                    .trim_end()
                    // The scrollbar thumb occupies the last column.
                    .trim_end_matches('▐')
                    .trim_end()
                    .to_owned()
            })
            .collect()
    }

    #[test]
    fn tool_cards_show_icon_name_summary_and_status() {
        let theme = Theme::default();
        let context = context(&theme, 60);
        let running = tool(
            "read_file",
            json!({"path": "src/main.rs", "offset": 10, "limit": 71}),
            ToolState::Running,
            "",
        );
        assert_eq!(
            rendered(&TranscriptEntry::Tool(running), &context),
            ["◇ read_file src/main.rs:10-80  ⠋ 1.2s"]
        );

        let done = tool(
            "run_command",
            json!({"command": "cargo", "args": ["test"]}),
            ToolState::Succeeded,
            "ok\n",
        );
        assert_eq!(
            rendered(&TranscriptEntry::Tool(done), &context),
            ["$ run_command cargo test  ✓ 17ms", "  ⎿ ok"]
        );

        let failed = tool("read_file", json!({"path": "nope"}), ToolState::Failed, "not found");
        let lines = render_entry(&TranscriptEntry::Tool(failed), &context);
        assert_eq!(line_text(&lines[0]), "◇ read_file nope  ✗ failed · 17ms");
        assert_eq!(lines[1].spans[1].style, theme.tool_error);

        let cancelled = tool("run_command", json!({"command": "sleep"}), ToolState::Cancelled, "");
        assert_eq!(
            rendered(&TranscriptEntry::Tool(cancelled), &context),
            ["$ run_command sleep  ⊘ cancelled"]
        );
    }

    fn task(state: ToolState, output: &str, report: Option<crate::TaskReport>) -> ToolStatus {
        let mut status = tool(
            "task",
            json!({
                "agent": "explore",
                "description": "Find the parser bug",
                "prompt": "Look through src/parse.rs\nand report where ranges are built.",
            }),
            state,
            output,
        );
        status.report = report;
        status
    }

    fn report(steps: u64, reason: harness_core::FinishReason) -> crate::TaskReport {
        crate::TaskReport {
            agent: "explore".into(),
            steps,
            usage: harness_core::Usage {
                input_tokens: 12_345,
                output_tokens: 950,
                ..harness_core::Usage::default()
            },
            finish_reason: Some(reason),
        }
    }

    #[test]
    fn sub_agent_cards_show_who_is_working_on_what_and_for_how_long() {
        let theme = Theme::default();
        let context = context(&theme, 70);
        let running = task(ToolState::Running, "", None);
        let lines = render_entry(&TranscriptEntry::Tool(running.clone()), &context);
        assert_eq!(
            lines.iter().map(line_text).collect::<Vec<_>>(),
            ["◈ explore Find the parser bug  ⠋ 1.2s"]
        );
        assert_eq!(lines[0].spans[1].style, theme.accent, "the agent name stands out");
        assert!(is_animated(&TranscriptEntry::Tool(running.clone())));

        // Expanding a card that has no report yet shows what was asked.
        let expanded = RenderContext { expand_tools: true, ..context };
        assert_eq!(
            rendered(&TranscriptEntry::Tool(running), &expanded)[1..],
            ["  │ Look through src/parse.rs and report where ranges are built."]
        );

        let cancelled = task(ToolState::Cancelled, "", None);
        assert_eq!(
            rendered(&TranscriptEntry::Tool(cancelled), &context),
            ["◈ explore Find the parser bug  ⊘ cancelled"]
        );
    }

    #[test]
    fn finished_sub_agents_report_in_markdown_with_steps_and_tokens() {
        let theme = Theme::default();
        let context = context(&theme, 70);
        let output = "The bug is in **`parse_range`**:\n\n- the end bound is inclusive\n- `len + 1` overshoots";
        let done = task(
            ToolState::Succeeded,
            output,
            Some(report(7, harness_core::FinishReason::Completed)),
        );
        let lines = render_entry(&TranscriptEntry::Tool(done), &context);
        let text: Vec<String> = lines.iter().map(line_text).collect();
        assert_eq!(
            text,
            [
                "◈ explore Find the parser bug  ✓ 17ms · 7 steps · ↑12.3k ↓950",
                "  │ The bug is in parse_range:",
                "  │ ",
                "  │ • the end bound is inclusive",
                "  │ • len + 1 overshoots",
            ]
        );
        assert!(
            lines[1].spans.iter().any(|span| span.style.bg == theme.inline_code.bg
                && span.content.contains("parse_range")),
            "the report is rendered, not shown as source"
        );

        // A long report is previewed; expanding shows all of it.
        let long: String = (1..=30).map(|n| format!("Finding {n}.\n\n")).collect();
        let mut card = task(
            ToolState::Succeeded,
            &long,
            Some(report(1, harness_core::FinishReason::MaxSteps)),
        );
        let collapsed = rendered(&TranscriptEntry::Tool(card.clone()), &context);
        assert!(
            collapsed[0].ends_with("· 1 step · ↑12.3k ↓950 · hit step limit"),
            "{collapsed:#?}"
        );
        assert_eq!(collapsed.len(), 1 + PREVIEW_REPORT_LINES + 1);
        assert_eq!(collapsed.last().unwrap(), "    … +51 lines (ctrl+o or click to expand)");
        card.expanded = true;
        let expanded = rendered(&TranscriptEntry::Tool(card), &context);
        assert_eq!(expanded.len(), 1 + 59);
        assert_eq!(expanded.last().unwrap(), "  │ Finding 30.");

        // A failure shows the error as plain text, never as Markdown or escapes.
        let failed = task(ToolState::Failed, "the sub-agent failed: **boom** \u{1b}[2J", None);
        let lines = render_entry(&TranscriptEntry::Tool(failed), &context);
        assert_eq!(line_text(&lines[0]), "◈ explore Find the parser bug  ✗ failed · 17ms");
        assert_eq!(line_text(&lines[1]), "  │ the sub-agent failed: **boom**");
        assert_eq!(lines[1].spans[1].style, theme.tool_error);
    }

    #[test]
    fn sub_agent_cards_fit_any_width_and_survive_missing_arguments() {
        let theme = Theme::default();
        let bare = ToolStatus {
            arguments: json!(null),
            ..task(
                ToolState::Succeeded,
                "done",
                Some(report(2, harness_core::FinishReason::Completed)),
            )
        };
        assert_eq!(
            rendered(&TranscriptEntry::Tool(bare), &context(&theme, 60)),
            ["◈ explore  ✓ 17ms · 2 steps · ↑12.3k ↓950", "  │ done",]
        );
        let unnamed = ToolStatus { arguments: json!({}), ..task(ToolState::Running, "", None) };
        assert_eq!(
            rendered(&TranscriptEntry::Tool(unnamed), &context(&theme, 60)),
            ["◈ agent  ⠋ 1.2s"]
        );
        let long =
            "界 wide | table |\n|---|---|\n| a | b |\n\n```\ncode that is quite long indeed\n```";
        let card = task(
            ToolState::Succeeded,
            long,
            Some(report(3, harness_core::FinishReason::Completed)),
        );
        for width in 1..60 {
            for line in render_entry(&TranscriptEntry::Tool(card.clone()), &context(&theme, width))
            {
                // Below this a Markdown table cannot shrink any further.
                if width >= 16 {
                    assert!(
                        text::spans_width(&line.spans) <= width,
                        "{width}: {:?}",
                        line_text(&line)
                    );
                }
            }
        }
    }

    #[test]
    fn output_previews_collapse_and_expand() {
        let theme = Theme::default();
        let output: String = (1..=10).map(|n| format!("line {n}\n")).collect();
        let mut status =
            tool("run_command", json!({"command": "ls"}), ToolState::Succeeded, &output);
        status.truncated = true;
        let collapsed = rendered(&TranscriptEntry::Tool(status.clone()), &context(&theme, 60));
        assert_eq!(collapsed.len(), 1 + PREVIEW_LINES + 1);
        assert_eq!(collapsed[1], "  ⎿ line 1");
        assert_eq!(collapsed[5], "    … +6 lines (ctrl+o or click to expand) · truncated");

        status.expanded = true;
        let expanded = rendered(&TranscriptEntry::Tool(status.clone()), &context(&theme, 60));
        assert_eq!(expanded.len(), 1 + 10 + 1);
        assert_eq!(expanded[11], "    … output truncated");

        status.expanded = false;
        let global = RenderContext { expand_tools: true, ..context(&theme, 60) };
        assert_eq!(rendered(&TranscriptEntry::Tool(status), &global).len(), 12);
    }

    #[test]
    fn a_megabyte_single_line_of_output_stays_a_small_card() {
        let theme = Theme::default();
        let context = context(&theme, 80);
        let blob = "x".repeat(1024 * 1024);
        let mut card = tool(
            "run_command",
            json!({"command": "cat", "args": ["min.js"]}),
            ToolState::Succeeded,
            &blob,
        );
        let collapsed = render_entry(&TranscriptEntry::Tool(card.clone()), &context);
        assert_eq!(collapsed.len(), 1 + PREVIEW_ROWS_PER_LINE, "one line of output, three rows");
        let last = line_text(collapsed.last().unwrap());
        assert!(last.ends_with("more characters on this line"), "{last}");
        assert!(last.contains("+1048"), "the note says how much is hidden: {last}");
        card.expanded = true;
        let expanded = render_entry(&TranscriptEntry::Tool(card), &context);
        assert_eq!(expanded.len(), 1 + EXPANDED_ROWS_PER_LINE, "expanding shows more, not all");
        for line in collapsed.iter().chain(&expanded) {
            assert!(text::spans_width(&line.spans) <= 80, "{:?}", line_text(line));
        }

        // The same for escapes, tabs and wide characters, which change the length.
        let noisy = "\u{1b}[31m界\tz\u{1b}]0;t\u{7}".repeat(60_000);
        let card = tool("run_command", json!({"command": "x"}), ToolState::Failed, &noisy);
        let lines = render_entry(&TranscriptEntry::Tool(card), &context);
        assert_eq!(lines.len(), 1 + PREVIEW_ROWS_PER_LINE);
        let text: String = lines.iter().map(line_text).collect();
        assert!(!text.contains('\u{1b}') && !text.contains("[31m") && !text.contains("0;t"));
        assert!(text.contains("界    z界    z"));

        // Many long lines: the line limit and the per-line limit both apply.
        let many: String = (0..50).map(|n| format!("{n}{}\n", "y".repeat(5_000))).collect();
        let card = tool("run_command", json!({"command": "x"}), ToolState::Succeeded, &many);
        let lines = render_entry(&TranscriptEntry::Tool(card), &context);
        assert_eq!(lines.len(), 1 + PREVIEW_LINES * PREVIEW_ROWS_PER_LINE + 1);
        assert!(line_text(lines.last().unwrap()).contains("+46 lines"));
    }

    #[test]
    fn a_megabyte_single_line_in_an_edit_stays_a_small_diff() {
        let theme = Theme::default();
        let context = context(&theme, 80);
        let blob = "界".repeat(400_000);
        let write = tool(
            "write_file",
            json!({"path": "dist/bundle.js", "content": blob.clone()}),
            ToolState::Succeeded,
            "",
        );
        let lines = render_entry(&TranscriptEntry::Tool(write.clone()), &context);
        assert_eq!(line_text(&lines[0]), "✎ write_file dist/bundle.js (1 line)  +1 −0  ✓ 17ms");
        assert_eq!(lines.len(), 1 + PREVIEW_ROWS_PER_LINE);
        let last = line_text(lines.last().unwrap());
        assert!(last.trim_end().ends_with("more characters on this line"), "{last}");
        let expanded = RenderContext { expand_tools: true, ..context };
        assert_eq!(
            render_entry(&TranscriptEntry::Tool(write), &expanded).len(),
            1 + EXPANDED_ROWS_PER_LINE
        );

        let edit = tool(
            "edit_file",
            json!({"path": "a", "old_string": blob.clone(), "new_string": format!("{blob}!")}),
            ToolState::Succeeded,
            "",
        );
        let lines = render_entry(&TranscriptEntry::Tool(edit), &context);
        assert_eq!(lines.len(), 1 + 2 * PREVIEW_ROWS_PER_LINE, "one removed and one added line");
        for line in &lines {
            assert!(text::spans_width(&line.spans) <= 80);
        }
        let diff = TranscriptEntry::Diff { title: "t".into(), diff: format!("+{blob}\n-short") };
        assert_eq!(render_entry(&diff, &context).len(), 1 + PREVIEW_ROWS_PER_LINE + 1);
        assert_eq!(render_entry(&diff, &expanded).len(), 1 + EXPANDED_ROWS_PER_LINE + 1);

        // The summary line of a call with huge arguments is bounded too.
        let command = tool(
            "run_command",
            json!({"command": "x".repeat(1024 * 1024)}),
            ToolState::Running,
            "",
        );
        let header = line_text(&render_entry(&TranscriptEntry::Tool(command), &context)[0]);
        assert!(text::display_width(&header) <= 80 && header.contains('…'), "{header}");
    }

    #[test]
    fn edit_tools_render_a_coloured_diff_with_counts() {
        let theme = Theme::default();
        let context = context(&theme, 40);
        let edit = tool(
            "edit_file",
            json!({"path": "src/a.rs", "old_string": "let a = 1;\nkeep();", "new_string": "let a = 2;\nkeep();"}),
            ToolState::Succeeded,
            "Applied 1 replacement(s) to src/a.rs",
        );
        let lines = render_entry(&TranscriptEntry::Tool(edit), &context);
        let text: Vec<String> = lines.iter().map(line_text).collect();
        assert_eq!(text[0], "✎ edit_file src/a.rs  +1 −1  ✓ 17ms");
        assert_eq!(text[1].trim_end(), "    -let a = 1;");
        assert_eq!(text[2].trim_end(), "    +let a = 2;");
        assert_eq!(text[3], "     keep();");
        assert_eq!(lines[1].spans[1].style, theme.diff_removed);
        assert_eq!(lines[2].spans[1].style, theme.diff_added);
        assert_eq!(text::spans_width(&lines[2].spans), 40, "changed lines are tinted full width");
        assert!(!text.concat().contains("Applied"), "the diff replaces the textual result");
    }

    #[test]
    fn failed_edits_show_the_error_and_patches_list_files() {
        let theme = Theme::default();
        let context = context(&theme, 50);
        let failed = tool(
            "edit_file",
            json!({"path": "a", "old_string": "x", "new_string": "y"}),
            ToolState::Failed,
            "old_string not found",
        );
        assert_eq!(
            rendered(&TranscriptEntry::Tool(failed), &context)[1],
            "  ⎿ old_string not found"
        );

        let patch = "*** Begin Patch\n*** Add File: new.txt\n+hello\n*** Update File: old.txt\n-a\n+b\n*** End Patch";
        let text = rendered(
            &TranscriptEntry::Tool(tool(
                "apply_patch",
                json!({"patch": patch}),
                ToolState::Running,
                "",
            )),
            &context,
        );
        assert!(text[0].starts_with("✎ apply_patch new.txt, old.txt  +2 −1"), "{text:#?}");
        assert_eq!(text[1], "    new.txt");
        assert_eq!(text[3], "    old.txt");
    }

    #[test]
    fn long_diffs_are_previewed_with_a_hidden_line_count() {
        let theme = Theme::default();
        let content: String = (0..100).map(|n| format!("row {n}\n")).collect();
        let write = tool(
            "write_file",
            json!({"path": "big.txt", "content": content}),
            ToolState::Succeeded,
            "",
        );
        let text = rendered(&TranscriptEntry::Tool(write), &context(&theme, 50));
        assert_eq!(text.len(), 1 + PREVIEW_DIFF_LINES + 1);
        assert!(text.last().unwrap().contains("+86 lines"));
    }

    #[test]
    fn thinking_is_collapsed_live_tailed_or_expanded() {
        let theme = Theme::default();
        let reasoning: String = (1..=8).map(|n| format!("step {n}\n")).collect();
        let entry = |text: &str, streaming| TranscriptEntry::Message {
            id: MessageId::new(),
            role: Role::Assistant,
            text: text.into(),
            reasoning: reasoning.clone(),
            streaming,
        };
        let collapsed = rendered(&entry("Answer.", false), &context(&theme, 60));
        assert_eq!(collapsed, ["● ✻ Thought · 8 lines (ctrl+t to show)", "  Answer."]);

        let live = rendered(&entry("", true), &context(&theme, 60));
        assert_eq!(live[0], "● ✻ Thinking ⠋");
        assert_eq!(live.len(), 1 + THINKING_TAIL_LINES);
        assert_eq!(live.last().unwrap(), "  │ step 8");

        let expanded = RenderContext { show_thinking: true, ..context(&theme, 60) };
        let lines = render_entry(&entry("Answer.", false), &expanded);
        assert_eq!(lines.len(), 1 + 8 + 1);
        assert_eq!(lines[1].spans[1].style, theme.thinking, "thinking is dimmed");
    }

    #[test]
    fn messages_notices_and_diffs_have_distinct_gutters() {
        let theme = Theme::default();
        let context = context(&theme, 20);
        let user = TranscriptEntry::Message {
            id: MessageId::new(),
            role: Role::User,
            text: "please fix the parser bug".into(),
            reasoning: String::new(),
            streaming: false,
        };
        assert_eq!(rendered(&user, &context), ["❯ please fix the", "  parser bug"]);
        let notice =
            TranscriptEntry::Notice { level: NoticeLevel::Error, text: "boom \u{1b}[31m".into() };
        assert_eq!(rendered(&notice, &context), ["✗ boom"]);
        let diff = TranscriptEntry::Diff {
            title: "uncommitted changes".into(),
            diff: "--- a/x\n+++ b/x\n@@ -1 +1 @@\n-old\n+new".into(),
        };
        let text = rendered(&diff, &RenderContext { width: 50, ..context });
        assert_eq!(text[0], "± uncommitted changes  +1 −1");
        assert_eq!(text[4].trim_end(), "    -old");
    }

    #[test]
    fn a_compaction_is_a_slim_divider_that_expands_to_its_summary() {
        let theme = Theme::default();
        let entry = |expanded| TranscriptEntry::Compaction {
            summary: "## 1. User goals\n\nShip the **parser** fix.".into(),
            detail: "42 earlier messages summarised (about 90000 → 1200 tokens)".into(),
            expanded,
        };
        let collapsed = render_entry(&entry(false), &context(&theme, 100));
        let text: Vec<String> = collapsed.iter().map(line_text).collect();
        assert_eq!(text.len(), 1, "the summary is not shown as a huge message");
        assert!(
            text[0].starts_with(
                "── context compacted · 42 earlier messages summarised (about 90000 → 1200 tokens) · click to read ─"
            ),
            "{text:?}"
        );
        assert_eq!(text::display_width(&text[0]), 100, "the rule spans the width");
        assert!(collapsed[0].spans.iter().all(|span| span.style != theme.text));

        let expanded = rendered(&entry(true), &context(&theme, 60));
        assert!(!expanded[0].contains("click to read"));
        assert_eq!(expanded[1..], ["│ 1. User goals", "│ ", "│ Ship the parser fix."]);
        let global = RenderContext { expand_tools: true, ..context(&theme, 60) };
        assert_eq!(rendered(&entry(false), &global).len(), 4);

        // Without a summary there is nothing to expand, and the label yields to width.
        let bare = TranscriptEntry::Compaction {
            summary: String::new(),
            detail: String::new(),
            expanded: true,
        };
        assert_eq!(rendered(&bare, &context(&theme, 24)), ["── context compacted ───"]);
        for width in 1..40 {
            for line in render_entry(&entry(true), &context(&theme, width)) {
                assert!(text::spans_width(&line.spans) <= width.max(3), "{width}");
            }
        }
    }

    #[test]
    fn hook_notes_are_dim_labelled_and_previewed() {
        let theme = Theme::default();
        let note = |text: &str, expanded| TranscriptEntry::HookNote { text: text.into(), expanded };
        let lines = render_entry(&note("Run cargo fmt \u{1b}[31mnow", false), &context(&theme, 40));
        assert_eq!(line_text(&lines[0]), "⚑ hook Run cargo fmt now");
        assert_eq!(lines[0].spans[1].style, theme.dim, "not styled as a user prompt");

        let long: String = (1..=10).map(|n| format!("rule {n}\n")).collect();
        let collapsed = rendered(&note(&long, false), &context(&theme, 60));
        assert_eq!(collapsed.len(), PREVIEW_LINES + 1);
        assert_eq!(collapsed[1], "       rule 2");
        assert_eq!(collapsed[4], "    … +6 lines (ctrl+o or click to expand)");
        assert_eq!(rendered(&note(&long, true), &context(&theme, 60)).len(), 10);
        for width in 1..30 {
            for line in render_entry(&note(&long, true), &context(&theme, width)) {
                assert!(text::spans_width(&line.spans) <= width.max(3), "{width}");
            }
        }
    }

    #[test]
    fn every_entry_kind_fits_any_width() {
        let theme = Theme::default();
        let entries = vec![
            TranscriptEntry::Message {
                id: MessageId::new(),
                role: Role::Assistant,
                text: "# 界 Title\n\n- **bold** `code` 👨\u{200d}👩\u{200d}👧\n\n```rust\nfn main() {}\n```\n\n| a | b |\n|---|---|\n| 1 | 2 |".into(),
                reasoning: "thinking e\u{301}".into(),
                streaming: true,
            },
            TranscriptEntry::Tool(tool(
                "edit_file",
                json!({"path": "界/深い/path.rs", "old_string": "a\tb", "new_string": "c"}),
                ToolState::Running,
                "",
            )),
            TranscriptEntry::Tool(tool("run_command", json!({"command": "x"}), ToolState::Failed, "界界界 long output line")),
            TranscriptEntry::Notice { level: NoticeLevel::Warning, text: "careful 界".into() },
            TranscriptEntry::Diff { title: "t".into(), diff: "+界界界界界界\n-x".into() },
        ];
        for width in 1..48 {
            let context = RenderContext { show_thinking: width % 2 == 0, ..context(&theme, width) };
            for entry in &entries {
                for line in render_entry(entry, &context) {
                    let line_width = text::spans_width(&line.spans);
                    if width >= 12 {
                        assert!(line_width <= width, "width {width}: {:?}", line_text(&line));
                    }
                }
            }
        }
    }

    #[test]
    fn incremental_streaming_matches_a_full_render_at_every_step() {
        let theme = Theme::default();
        let source = "Intro **bold** text\nsoft break\n\n- one\n- two\n\n  continued\n\n```rust\nfn a() {}\n\nfn b() {}\n```\n\n| a | b |\n|---|---|\n| 1 | 2 |\n\n> quote\n\nFinal `code` paragraph that is long enough to wrap around.\n";
        for (width, show_thinking, reasoning) in
            [(40, false, "why\nnot"), (24, true, "why\nnot"), (40, false, "")]
        {
            let context = RenderContext { show_thinking, ..context(&theme, width) };
            let mut previous: Option<(StreamProgress, Vec<Line<'static>>)> = None;
            let mut reused = 0;
            for (end, character) in source.char_indices() {
                let text = &source[..end + character.len_utf8()];
                if let Some((progress, _)) = &previous {
                    reused = reused.max(progress.lines);
                }
                let (lines, progress) =
                    render_streaming(text, reasoning, &context, previous.take());
                let full = render_message(Role::Assistant, text, reasoning, true, &context);
                assert_eq!(lines, full, "width {width}, after {text:?}");
                previous = Some((progress, lines));
            }
            assert!(reused > 10, "finished blocks are reused, not re-rendered: {reused}");
        }
        // A cache built from different reasoning is discarded, not trusted.
        let context = context(&theme, 40);
        let (lines, progress) = render_streaming("a\n\nb", "old", &context, None);
        let (changed, _) =
            render_streaming("a\n\nb c", "new reasoning", &context, Some((progress, lines)));
        assert_eq!(
            changed,
            render_message(Role::Assistant, "a\n\nb c", "new reasoning", true, &context)
        );
    }

    fn long_session(entries: usize) -> (Session, AppState) {
        let session = Session::new("/workspace".into(), "mock");
        let mut state = AppState::new(&session);
        for index in 0..entries as u64 {
            let text =
                format!("message {index}\n\n- point one\n- point two\n\nclosing line {index}");
            state.apply(Event::new(session.id, index + 1, EventKind::Message(Message::user(text))));
        }
        (session, state)
    }

    fn draw(terminal: &mut Terminal<TestBackend>, view: &mut TranscriptView, state: &mut AppState) {
        terminal.draw(|frame| view.draw(frame, frame.area(), state)).unwrap();
    }

    /// Draws until no entry is waiting to be re-wrapped; returns the frames it took.
    fn settle(
        terminal: &mut Terminal<TestBackend>,
        view: &mut TranscriptView,
        state: &mut AppState,
    ) -> usize {
        let mut frames = 0;
        while view.is_settling() {
            draw(terminal, view, state);
            frames += 1;
            assert!(frames < 500, "the view never settles");
        }
        frames
    }

    /// The screen a brand-new, fully settled view shows for `state` at this size.
    fn reference(state: &mut AppState, width: u16, height: u16) -> (Vec<String>, usize) {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        let mut view = TranscriptView::new();
        let mut copy = state.clone();
        draw(&mut terminal, &mut view, &mut copy);
        settle(&mut terminal, &mut view, &mut copy);
        draw(&mut terminal, &mut view, &mut copy);
        (buffer_text(&terminal), copy.scroll().max_offset())
    }

    #[test]
    fn a_resize_storm_wraps_a_bounded_amount_per_frame_and_stays_exact_on_screen() {
        let (_, mut state) = long_session(12_000);
        let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
        let mut view = TranscriptView::new();
        draw(&mut terminal, &mut view, &mut state);
        settle(&mut terminal, &mut view, &mut state);

        // Sixty resizes, one frame each: the terminal is being dragged.
        let sizes = (0..60u16).map(|step| (40 + (step * 37) % 90, 8 + (step * 11) % 40));
        for (step, (width, height)) in sizes.enumerate() {
            terminal.backend_mut().resize(width, height);
            let before = view.stats();
            draw(&mut terminal, &mut view, &mut state);
            let after = view.stats();
            assert!(
                after.entries_rendered - before.entries_rendered
                    <= (SETTLE_ENTRIES_PER_FRAME + usize::from(height)) as u64,
                "{width}x{height}: one frame re-wrapped {} entries",
                after.entries_rendered - before.entries_rendered
            );
            assert!(after.lines_drawn - before.lines_drawn <= u64::from(height));
            assert!(view.is_settling(), "12,000 entries cannot be re-wrapped in one frame");
            assert!(state.scroll().is_following());
            // What is on screen is exact even though most heights are still stale.
            let screen = buffer_text(&terminal);
            assert_eq!(screen[usize::from(height) - 1], "  closing line 11999", "{width}x{height}");
            // Checking against a freshly settled view is slow; sample the storm.
            if step % 10 == 0 {
                assert_eq!(screen, reference(&mut state, width, height).0, "{width}x{height}");
            }
        }

        // When the dragging stops the rest catches up in the background.
        terminal.backend_mut().resize(72, 24);
        draw(&mut terminal, &mut view, &mut state);
        let frames = settle(&mut terminal, &mut view, &mut state);
        assert!((10..=14).contains(&frames), "{frames} frames for 12,000 entries");
        draw(&mut terminal, &mut view, &mut state);
        let (screen, max_offset) = reference(&mut state, 72, 24);
        assert_eq!(buffer_text(&terminal), screen);
        assert_eq!(state.scroll().max_offset(), max_offset, "the scroll bounds are exact again");
        assert!(view.cached_lines <= MAX_CACHED_LINES + 24 * 7);
    }

    #[test]
    fn a_scrolled_up_view_stays_on_the_same_entry_while_the_rest_is_rewrapped() {
        let session = Session::new("/workspace".into(), "mock");
        let mut state = AppState::new(&session);
        for index in 0..4_000u64 {
            // Long enough to wrap differently at every width.
            let text = format!("entry {index} {}", "lorem ipsum dolor sit amet ".repeat(8));
            state.apply(Event::new(session.id, index + 1, EventKind::Message(Message::user(text))));
        }
        let mut terminal = Terminal::new(TestBackend::new(100, 20)).unwrap();
        let mut view = TranscriptView::new();
        draw(&mut terminal, &mut view, &mut state);
        settle(&mut terminal, &mut view, &mut state);
        // Put entry 1,000 at the top of the viewport.
        state.scroll_mut().set_offset(view.entry_top(1_000).unwrap());
        draw(&mut terminal, &mut view, &mut state);
        assert!(buffer_text(&terminal)[0].starts_with("❯ entry 1000 lorem"));

        for width in [60, 33, 140, 81, 47] {
            terminal.backend_mut().resize(width, 20);
            loop {
                draw(&mut terminal, &mut view, &mut state);
                let top = buffer_text(&terminal)[0].clone();
                assert!(top.starts_with("❯ entry 1000 lorem"), "width {width}: {top:?}");
                assert!(!state.scroll().is_following());
                if !view.is_settling() {
                    break;
                }
            }
            assert_eq!(state.scroll().offset(), view.entry_top(1_000).unwrap());
        }

        // Scrolling still moves by lines from wherever the view now is.
        let anchored = state.scroll().offset();
        state.scroll_mut().down(2);
        draw(&mut terminal, &mut view, &mut state);
        assert_eq!(state.scroll().offset(), anchored + 2);
        assert!(buffer_text(&terminal)[0].starts_with("  "), "two lines into entry 1000");
        state.scroll_mut().up(3);
        draw(&mut terminal, &mut view, &mut state);
        assert!(buffer_text(&terminal)[1].starts_with("❯ entry 1000 lorem"), "the gap, then it");

        // A line inside an entry stays inside it when the entry gets shorter.
        state.scroll_mut().set_offset(view.entry_top(2_000).unwrap() + 4);
        draw(&mut terminal, &mut view, &mut state);
        terminal.backend_mut().resize(200, 20);
        draw(&mut terminal, &mut view, &mut state);
        settle(&mut terminal, &mut view, &mut state);
        let offset = state.scroll().offset();
        let (top, next) = (view.entry_top(2_000).unwrap(), view.entry_top(2_001).unwrap());
        assert!((top..next).contains(&offset), "{top} <= {offset} < {next}");
    }

    #[test]
    fn a_fifty_thousand_entry_transcript_opens_scrolls_and_resizes_within_a_budget() {
        let (session, mut state) = long_session(50_000);
        let mut terminal = Terminal::new(TestBackend::new(120, 40)).unwrap();
        let mut view = TranscriptView::new();
        let per_frame = (SETTLE_ENTRIES_PER_FRAME + 40) as u64;

        // Opening it shows the end at once and wraps the rest a batch at a time.
        draw(&mut terminal, &mut view, &mut state);
        assert!(view.stats().entries_rendered <= per_frame);
        assert_eq!(buffer_text(&terminal)[39], "  closing line 49999");

        // Jumping to the top before it has settled shows the true beginning.
        state.scroll_mut().top();
        let before = view.stats().entries_rendered;
        draw(&mut terminal, &mut view, &mut state);
        assert!(view.stats().entries_rendered - before <= per_frame);
        assert_eq!(buffer_text(&terminal)[0], "❯ message 0");
        assert_eq!(buffer_text(&terminal)[7], "❯ message 1");

        let frames = settle(&mut terminal, &mut view, &mut state);
        assert!((45..=52).contains(&frames), "{frames} frames to wrap 50,000 entries");
        assert_eq!(view.stats().entries_rendered, 50_000, "each entry was wrapped once");
        assert_eq!(state.scroll().max_offset(), 50_000 * 7 - 1 - 40);
        assert!(view.cached_lines <= MAX_CACHED_LINES + 40 * 7, "memory stays bounded");

        // A settled transcript costs nothing to redraw, and new output only itself.
        let before = view.stats();
        draw(&mut terminal, &mut view, &mut state);
        assert_eq!(view.stats().entries_rendered, before.entries_rendered);
        state.scroll_mut().bottom();
        state.apply(Event::new(session.id, 60_000, EventKind::Message(Message::user("newest"))));
        draw(&mut terminal, &mut view, &mut state);
        assert!(view.stats().entries_rendered - before.entries_rendered <= 8);
        assert_eq!(buffer_text(&terminal)[39], "❯ newest");
        assert!(!view.is_settling());

        // Shrinking to nothing and back loses nothing and never panics.
        for (width, height) in [(0, 0), (1, 1), (0, 40), (120, 0), (9, 3), (120, 40)] {
            terminal.backend_mut().resize(width, height);
            draw(&mut terminal, &mut view, &mut state);
        }
        assert_eq!(buffer_text(&terminal)[39], "❯ newest");
        assert!(state.scroll().is_following());
        settle(&mut terminal, &mut view, &mut state);
        assert_eq!(state.scroll().max_offset(), 50_000 * 7 + 1 - 40);
    }

    #[test]
    fn render_work_is_bounded_by_changes_and_the_viewport_for_long_transcripts() {
        // 2,500 entries of seven lines (six plus a gap): a 17,500-line transcript.
        let (session, mut state) = long_session(2_500);
        let mut terminal = Terminal::new(TestBackend::new(80, 30)).unwrap();
        let mut view = TranscriptView::new();

        draw(&mut terminal, &mut view, &mut state);
        assert!(
            view.stats().entries_rendered <= (SETTLE_ENTRIES_PER_FRAME + 30) as u64,
            "the first frame wraps the viewport and a bounded batch: {:?}",
            view.stats()
        );
        assert!(view.is_settling(), "the rest is wrapped over the next frames");
        assert_eq!(buffer_text(&terminal)[29], "  closing line 2499", "the viewport is exact");
        assert_eq!(settle(&mut terminal, &mut view, &mut state), 2);
        assert_eq!(view.stats().entries_rendered, 2_500, "each entry is wrapped exactly once");
        assert_eq!(state.scroll().max_offset(), 2_500 * 7 - 1 - 30);
        assert!(view.stats().lines_drawn <= 3 * 30, "only the viewport is copied");
        assert!(view.cached_lines <= MAX_CACHED_LINES, "off-screen lines are evicted");

        let before = view.stats();
        draw(&mut terminal, &mut view, &mut state);
        assert_eq!(
            view.stats().entries_rendered,
            before.entries_rendered,
            "an unchanged frame wraps nothing"
        );

        // Streaming into a new message re-wraps only that message.
        let message = MessageId::new();
        for (index, delta) in ["Hel", "lo ", "there"].into_iter().enumerate() {
            let before = view.stats().entries_rendered;
            state.apply(Event::new(
                session.id,
                10_000 + index as u64,
                EventKind::TextDelta { message_id: message, delta: delta.into() },
            ));
            draw(&mut terminal, &mut view, &mut state);
            assert_eq!(view.stats().entries_rendered - before, 1);
        }

        // Scrolling re-wraps at most the entries that enter the viewport.
        for scroll in [
            |state: &mut AppState| state.scroll_mut().up(30),
            |state: &mut AppState| state.scroll_mut().top(),
        ] {
            let before = view.stats();
            scroll(&mut state);
            draw(&mut terminal, &mut view, &mut state);
            let after = view.stats();
            assert!(
                after.entries_rendered - before.entries_rendered <= 30,
                "{before:?} -> {after:?}"
            );
            assert!(after.lines_drawn - before.lines_drawn <= 30);
        }
        assert_eq!(buffer_text(&terminal)[0], "❯ message 0");
    }

    #[test]
    fn streaming_into_a_huge_message_parses_only_its_unfinished_tail() {
        let session = Session::new("/workspace".into(), "mock");
        let mut state = AppState::new(&session);
        let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
        let mut view = TranscriptView::new();
        let message = MessageId::new();
        let paragraph = "A paragraph of **streamed** text with `code` that keeps arriving.\n\n";
        let mut sequence = 0;
        let mut delta = |state: &mut AppState, text: &str| {
            sequence += 1;
            state.apply(Event::new(
                session.id,
                sequence,
                EventKind::TextDelta { message_id: message, delta: text.into() },
            ));
        };
        // Build a single message of roughly 10,000 rendered lines, drawing as it grows.
        for chunk in 0..5_000 {
            delta(&mut state, paragraph);
            if chunk % 50 == 0 {
                draw(&mut terminal, &mut view, &mut state);
            }
        }
        draw(&mut terminal, &mut view, &mut state);
        assert!(state.scroll().max_offset() > 9_000, "{}", state.scroll().max_offset());

        let before = view.stats();
        for word in ["More ", "words ", "arrive ", "one ", "at ", "a ", "time."] {
            delta(&mut state, word);
            draw(&mut terminal, &mut view, &mut state);
        }
        let after = view.stats();
        assert_eq!(after.entries_rendered - before.entries_rendered, 7);
        let parsed = after.streamed_bytes_parsed - before.streamed_bytes_parsed;
        assert!(parsed < 1_000, "seven small deltas re-parsed {parsed} bytes of a 340 kB message");
        assert!(buffer_text(&terminal).concat().contains("More words arrive one at a time."));
    }

    #[test]
    fn resizing_or_restyling_rewraps_and_follow_mode_tracks_the_end() {
        let (session, mut state) = long_session(40);
        let mut terminal = Terminal::new(TestBackend::new(60, 12)).unwrap();
        let mut view = TranscriptView::new();
        draw(&mut terminal, &mut view, &mut state);
        assert!(state.scroll().is_following());
        assert_eq!(buffer_text(&terminal)[11], "  closing line 39");

        terminal.backend_mut().resize(30, 12);
        draw(&mut terminal, &mut view, &mut state);
        assert_eq!(view.stats().entries_rendered, 80, "a new width invalidates every entry");
        state.set_theme(ThemeName::Light);
        draw(&mut terminal, &mut view, &mut state);
        assert_eq!(view.stats().entries_rendered, 120);

        state.apply(Event::new(session.id, 1_000, EventKind::Message(Message::user("the newest"))));
        draw(&mut terminal, &mut view, &mut state);
        assert_eq!(buffer_text(&terminal)[11], "❯ the newest", "follow mode stays at the end");

        state.scroll_mut().up(5);
        state.apply(Event::new(session.id, 1_001, EventKind::Message(Message::user("unseen"))));
        draw(&mut terminal, &mut view, &mut state);
        let screen = buffer_text(&terminal);
        assert!(!screen.concat().contains("unseen"), "a scrolled-up view does not jump");
        assert!(screen[11].contains("more below"), "{screen:#?}");
    }

    #[test]
    fn running_tools_animate_without_rewrapping_static_entries() {
        let (session, mut state) = long_session(20);
        let call = ToolCall::new("run_command", json!({"command": "sleep", "args": ["5"]}));
        state.apply(Event::new(session.id, 100, EventKind::ToolCallStarted(call.clone())));
        let mut terminal = Terminal::new(TestBackend::new(60, 10)).unwrap();
        let mut view = TranscriptView::new();
        draw(&mut terminal, &mut view, &mut state);
        assert!(buffer_text(&terminal)[9].starts_with("$ run_command sleep 5  ⠋ 0ms"));

        let before = view.stats().entries_rendered;
        state.tick(Duration::from_millis(2_480));
        draw(&mut terminal, &mut view, &mut state);
        assert_eq!(view.stats().entries_rendered - before, 1, "only the running card re-renders");
        assert!(buffer_text(&terminal)[9].contains("2.4s"));

        state.apply(Event::new(
            session.id,
            101,
            EventKind::ToolCallFinished(ToolResult::success(call.id, "done")),
        ));
        draw(&mut terminal, &mut view, &mut state);
        let settled = view.stats().entries_rendered;
        state.tick(Duration::from_secs(9));
        draw(&mut terminal, &mut view, &mut state);
        assert_eq!(view.stats().entries_rendered, settled, "finished cards are static");
    }

    #[test]
    fn rows_map_back_to_entries_and_tiny_viewports_are_safe() {
        let (_, mut state) = long_session(3);
        let mut terminal = Terminal::new(TestBackend::new(40, 22)).unwrap();
        let mut view = TranscriptView::new();
        draw(&mut terminal, &mut view, &mut state);
        assert_eq!(view.entry_at(0, 0), Some(0));
        assert_eq!(view.entry_at(0, 5), Some(0));
        assert_eq!(view.entry_at(0, 6), None, "the gap between entries belongs to neither");
        assert_eq!(view.entry_at(0, 7), Some(1));
        assert_eq!(view.entry_at(0, 19), Some(2));
        assert_eq!(view.entry_at(0, 20), None, "below the last entry");
        assert_eq!(view.entry_at(99, 0), None);
        assert_eq!(view.page_height(), 22);

        for (width, height) in [(1, 1), (2, 3), (9, 2), (0, 0)] {
            let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
            let mut view = TranscriptView::new();
            draw(&mut terminal, &mut view, &mut state);
            draw(&mut terminal, &mut view, &mut state);
        }
        let mut empty = AppState::new(&Session::new("/w".into(), "mock"));
        draw(&mut terminal, &mut TranscriptView::new(), &mut empty);
        assert!(buffer_text(&terminal)[0].contains("Harness"));
    }
}
