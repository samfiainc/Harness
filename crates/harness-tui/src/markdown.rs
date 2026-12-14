//! A dependency-free Markdown renderer that turns assistant text into styled lines.
//!
//! The renderer is *streaming-safe*: it is re-run on the growing text of a message, so a
//! construct that has been opened but not yet closed (a code fence, `**bold`, a link whose
//! URL is still arriving) is rendered as if it were already closed. Output therefore only
//! ever grows smoothly instead of flickering between literal markers and styled text, and
//! no input can make it panic.

use ratatui::{
    style::{Modifier, Style},
    text::{Line, Span},
};

use crate::{
    Theme,
    highlight::{Highlighter, Language},
    text::{self, hard_wrap, pad_to_width, spans_width, wrap_spans},
};

#[derive(Clone, Copy, Debug)]
pub(crate) struct MarkdownOptions {
    /// Available width in cells.
    pub width: usize,
    /// The text is still being streamed: treat unclosed trailing constructs as open.
    pub streaming: bool,
}

/// Renders Markdown `source` to lines no wider than `options.width` (when the width can
/// hold a single grapheme).
#[must_use]
pub(crate) fn render(source: &str, theme: &Theme, options: MarkdownOptions) -> Vec<Line<'static>> {
    let source = text::sanitize(source);
    let lines: Vec<&str> = source.lines().collect();
    let context = Context {
        theme,
        width: options.width.max(1),
        base: theme.text,
        tail: options.streaming,
        depth: 0,
    };
    render_blocks(&lines, context)
}

/// The contents of every fenced code block in `source`, in order, without their
/// fences or the fence's indentation. A block still open at the end of the text (a
/// response that is streaming or was cut off) is included.
#[must_use]
pub(crate) fn code_blocks(source: &str) -> Vec<String> {
    /// The fence character and run length a line opens or closes with, if any.
    fn fence(trimmed: &str) -> Option<(char, usize)> {
        let marker = trimmed.chars().next().filter(|marker| matches!(marker, '`' | '~'))?;
        let length = trimmed.chars().take_while(|character| *character == marker).count();
        (length >= 3).then_some((marker, length))
    }

    let mut blocks = Vec::new();
    // The open block: fence character, fence length, fence indentation, body so far.
    let mut open: Option<(char, usize, usize, String)> = None;
    for line in source.lines() {
        let trimmed = line.trim_start_matches(' ');
        let indent = line.len() - trimmed.len();
        match &mut open {
            None => {
                // A backtick fence's info string cannot itself contain backticks; that
                // is inline code such as ```x```.
                if let Some((marker, length)) = fence(trimmed)
                    && (marker != '`' || !trimmed[length..].contains('`'))
                {
                    open = Some((marker, length, indent, String::new()));
                }
            }
            Some((marker, length, fence_indent, body)) => {
                let closes = fence(trimmed).is_some_and(|(closing, closing_length)| {
                    closing == *marker
                        && closing_length >= *length
                        && trimmed[closing_length..].trim().is_empty()
                });
                if closes {
                    blocks.push(std::mem::take(body));
                    open = None;
                } else {
                    body.push_str(&line[indent.min(*fence_indent)..]);
                    body.push('\n');
                }
            }
        }
    }
    blocks.extend(open.map(|(.., body)| body));
    for block in &mut blocks {
        if block.ends_with('\n') {
            block.pop();
        }
    }
    blocks
}

/// Finds the largest byte offset at which a still-growing Markdown text can be split so
/// that everything before it is final: rendering the two parts separately (with one blank
/// line between) gives exactly what rendering the whole text would, and stays so however
/// the text continues. Scanning starts at `from`, which must itself be such an offset
/// (or zero). Returns `from` when there is no later split point.
///
/// A split point is the start of a non-indented line that follows a blank line outside
/// any code fence. Indented lines are excluded because they may continue a list item.
#[must_use]
pub(crate) fn stable_split(source: &str, from: usize) -> usize {
    let mut split = from;
    let mut open_fence: Option<Fence> = None;
    let mut after_blank = false;
    let mut seen_content = false;
    let mut offset = from;
    for line in source[from..].split_inclusive('\n') {
        let start = offset;
        offset += line.len();
        // Without its newline the line is still being written and may yet change kind.
        let complete = line.ends_with('\n');
        let line = line.trim_end_matches(['\n', '\r']);
        if let Some(fence) = &open_fence {
            if complete && is_fence_end(line, fence) {
                open_fence = None;
            }
            after_blank = false;
            continue;
        }
        if line.trim().is_empty() {
            after_blank = seen_content;
            continue;
        }
        if after_blank && indent_of(line) < 2 && !line.starts_with('\t') {
            split = start;
        }
        after_blank = false;
        seen_content = true;
        if complete {
            open_fence = fence_start(line);
        } else if fence_start(line).is_some() || line.trim_start().starts_with(['`', '~']) {
            // A fence may be opening on this unfinished line; nothing after it is stable.
            break;
        }
    }
    split
}

/// Nested containers deeper than this are rendered as plain paragraphs, bounding recursion
/// on adversarial input such as thousands of `>` markers.
const MAX_DEPTH: usize = 12;

#[derive(Clone, Copy)]
struct Context<'a> {
    theme: &'a Theme,
    width: usize,
    base: Style,
    /// This block sequence runs to the end of a message that is still streaming.
    tail: bool,
    depth: usize,
}

impl Context<'_> {
    fn nested(self, prefix_width: usize, reaches_end: bool) -> Self {
        Self {
            width: self.width.saturating_sub(prefix_width).max(1),
            tail: self.tail && reaches_end,
            depth: self.depth + 1,
            ..self
        }
    }
}

fn render_blocks(lines: &[&str], context: Context<'_>) -> Vec<Line<'static>> {
    let mut output: Vec<Line<'static>> = Vec::new();
    let mut index = 0;
    let mut blank_before = false;
    let mut previous_stands_apart = false;
    while index < lines.len() {
        let line = lines[index];
        if line.trim().is_empty() {
            index += 1;
            blank_before = true;
            continue;
        }
        // Code, tables, and headings are always set apart; other neighbours are separated
        // only where the source has a blank line, which keeps "Steps:" tight to its list.
        let mut stands_apart = false;
        let (block, next) = if context.depth >= MAX_DEPTH {
            paragraph(lines, index, context, true)
        } else if let Some(fence) = fence_start(line) {
            stands_apart = true;
            code_block(lines, index, &fence, context)
        } else if let Some((level, heading_text)) = heading(line) {
            blank_before = true;
            (render_heading(level, heading_text, context, index + 1 == lines.len()), index + 1)
        } else if is_rule(line) {
            (vec![Line::styled("─".repeat(context.width.min(48)), context.theme.rule)], index + 1)
        } else if is_quote(line) {
            block_quote(lines, index, context)
        } else if list_marker(line).is_some() {
            list(lines, index, context)
        } else if is_table_start(lines, index) {
            stands_apart = true;
            table(lines, index, context)
        } else {
            paragraph(lines, index, context, false)
        };
        if !output.is_empty()
            && !block.is_empty()
            && (blank_before || stands_apart || previous_stands_apart)
        {
            output.push(Line::default());
        }
        if !block.is_empty() {
            blank_before = false;
            previous_stands_apart = stands_apart;
        }
        output.extend(block);
        // Every branch consumes at least one line; the max is a belt-and-braces guarantee
        // of termination.
        index = next.max(index + 1);
    }
    output
}

// ---------------------------------------------------------------------------------------
// Block recognisers
// ---------------------------------------------------------------------------------------

fn indent_of(line: &str) -> usize {
    line.len() - line.trim_start_matches(' ').len()
}

struct Fence {
    marker: char,
    length: usize,
    indent: usize,
    info: String,
}

fn fence_start(line: &str) -> Option<Fence> {
    let indent = indent_of(line);
    if indent > 3 {
        return None;
    }
    let body = &line[indent..];
    let marker = body.chars().next().filter(|character| matches!(character, '`' | '~'))?;
    let length = body.chars().take_while(|character| *character == marker).count();
    let info = body[length..].trim();
    // A backtick fence's info string cannot contain backticks (that is inline code).
    if length < 3 || (marker == '`' && info.contains('`')) {
        return None;
    }
    Some(Fence { marker, length, indent, info: info.to_owned() })
}

fn is_fence_end(line: &str, fence: &Fence) -> bool {
    let body = line.trim();
    body.len() >= fence.length && body.chars().all(|character| character == fence.marker)
}

fn heading(line: &str) -> Option<(usize, &str)> {
    let indent = indent_of(line);
    if indent > 3 {
        return None;
    }
    let body = &line[indent..];
    let level = body.chars().take_while(|character| *character == '#').count();
    if !(1..=6).contains(&level) {
        return None;
    }
    let rest = &body[level..];
    if !(rest.is_empty() || rest.starts_with(' ')) {
        return None;
    }
    let rest = rest.trim();
    // Drop an optional closing sequence: "## Title ##".
    let stripped = rest.trim_end_matches('#');
    let rest =
        if stripped.is_empty() || stripped.ends_with(' ') { stripped.trim_end() } else { rest };
    Some((level, rest))
}

fn is_rule(line: &str) -> bool {
    let body = line.trim();
    let Some(marker) = body.chars().next().filter(|character| matches!(character, '-' | '*' | '_'))
    else {
        return false;
    };
    indent_of(line) <= 3
        && body.chars().all(|character| character == marker || character == ' ')
        && body.chars().filter(|character| *character == marker).count() >= 3
}

fn is_quote(line: &str) -> bool {
    indent_of(line) <= 3 && line.trim_start().starts_with('>')
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum MarkerKind {
    Bullet,
    Ordered(String),
}

struct Marker<'a> {
    indent: usize,
    /// Width of the marker and the space after it.
    width: usize,
    kind: MarkerKind,
    rest: &'a str,
}

fn list_marker(line: &str) -> Option<Marker<'_>> {
    let indent = indent_of(line);
    let body = &line[indent..];
    let first = body.chars().next()?;
    if matches!(first, '-' | '*' | '+') {
        let rest = &body[1..];
        if rest.is_empty() {
            return Some(Marker { indent, width: 2, kind: MarkerKind::Bullet, rest: "" });
        }
        return rest.strip_prefix(' ').map(|rest| Marker {
            indent,
            width: 2,
            kind: MarkerKind::Bullet,
            rest,
        });
    }
    let digits = body.chars().take_while(char::is_ascii_digit).count();
    if !(1..=9).contains(&digits) {
        return None;
    }
    let after = &body[digits..];
    let delimiter = after.chars().next().filter(|character| matches!(character, '.' | ')'))?;
    let rest = &after[1..];
    if !(rest.is_empty() || rest.starts_with(' ')) {
        return None;
    }
    Some(Marker {
        indent,
        width: digits + 2,
        kind: MarkerKind::Ordered(format!("{}{delimiter}", &body[..digits])),
        rest: rest.strip_prefix(' ').unwrap_or(rest),
    })
}

fn split_row(line: &str) -> Vec<String> {
    let body = line.trim();
    let body = body.strip_prefix('|').unwrap_or(body);
    let mut cells = Vec::new();
    let mut cell = String::new();
    let mut in_code = false;
    let mut characters = body.chars().peekable();
    while let Some(character) = characters.next() {
        match character {
            '\\' if characters.peek() == Some(&'|') => {
                cell.push('|');
                characters.next();
            }
            '`' => {
                in_code = !in_code;
                cell.push(character);
            }
            '|' if !in_code => cells.push(std::mem::take(&mut cell).trim().to_owned()),
            other => cell.push(other),
        }
    }
    if !cell.trim().is_empty() {
        cells.push(cell.trim().to_owned());
    }
    cells
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Alignment {
    Left,
    Center,
    Right,
}

fn delimiter_row(line: &str) -> Option<Vec<Alignment>> {
    if !line.contains('-') {
        return None;
    }
    let cells = split_row(line);
    if cells.is_empty() {
        return None;
    }
    cells
        .iter()
        .map(|cell| {
            let dashes = cell.trim_matches(':');
            if dashes.is_empty() || !dashes.chars().all(|character| character == '-') {
                return None;
            }
            Some(match (cell.starts_with(':'), cell.ends_with(':')) {
                (true, true) => Alignment::Center,
                (false, true) => Alignment::Right,
                _ => Alignment::Left,
            })
        })
        .collect()
}

fn is_table_start(lines: &[&str], index: usize) -> bool {
    lines[index].contains('|')
        && lines
            .get(index + 1)
            .and_then(|line| delimiter_row(line))
            .is_some_and(|alignments| alignments.len() == split_row(lines[index]).len())
}

/// Whether `line` begins a block that may interrupt a paragraph.
fn interrupts_paragraph(lines: &[&str], index: usize) -> bool {
    let line = lines[index];
    fence_start(line).is_some()
        || heading(line).is_some()
        || is_rule(line)
        || is_quote(line)
        || is_table_start(lines, index)
        || list_marker(line).is_some_and(|marker| {
            !marker.rest.trim().is_empty()
                && match &marker.kind {
                    MarkerKind::Bullet => true,
                    MarkerKind::Ordered(number) => number.starts_with('1') && number.len() == 2,
                }
        })
}

// ---------------------------------------------------------------------------------------
// Block renderers
// ---------------------------------------------------------------------------------------

fn paragraph(
    lines: &[&str],
    start: usize,
    context: Context<'_>,
    greedy: bool,
) -> (Vec<Line<'static>>, usize) {
    let mut end = start + 1;
    while end < lines.len()
        && !lines[end].trim().is_empty()
        && (greedy || !interrupts_paragraph(lines, end))
    {
        end += 1;
    }
    let mut joined = String::new();
    for (offset, line) in lines[start..end].iter().enumerate() {
        let is_last = start + offset + 1 == end;
        let hard_break = !is_last && (line.ends_with("  ") || line.ends_with('\\'));
        joined.push_str(line.trim().trim_end_matches('\\'));
        if !is_last {
            joined.push(if hard_break { '\n' } else { ' ' });
        }
    }
    let tail = context.tail && end == lines.len();
    let spans = inline(&joined, context.base, context.theme, tail);
    (wrap_spans(&spans, context.width, &[], &[]), end)
}

fn render_heading(
    level: usize,
    heading_text: &str,
    context: Context<'_>,
    is_last: bool,
) -> Vec<Line<'static>> {
    let mut style = context.theme.heading;
    if level == 1 {
        style = style.add_modifier(Modifier::UNDERLINED);
    } else if level >= 3 {
        style = style.add_modifier(Modifier::ITALIC);
    }
    let spans = inline(heading_text, style, context.theme, context.tail && is_last);
    wrap_spans(&spans, context.width, &[], &[])
}

fn code_block(
    lines: &[&str],
    start: usize,
    fence: &Fence,
    context: Context<'_>,
) -> (Vec<Line<'static>>, usize) {
    let mut end = start + 1;
    while end < lines.len() && !is_fence_end(lines[end], fence) {
        end += 1;
    }
    let mut body = &lines[start + 1..end];
    // An unclosed fence simply extends to the end of the text.
    let next = (end + 1).min(lines.len());
    if context.tail && end == lines.len() {
        // While streaming, a last line made only of fence characters is the closing
        // fence arriving one character at a time; withhold it instead of flashing it.
        if let Some((last, rest)) = body.split_last() {
            let trimmed = last.trim();
            if !trimmed.is_empty() && trimmed.chars().all(|character| character == fence.marker) {
                body = rest;
            }
        }
    }
    let label = fence.info.split_whitespace().next().unwrap_or("");
    let language = Language::from_label(&fence.info);
    let dedented: Vec<&str> =
        body.iter().map(|line| &line[indent_of(line).min(fence.indent)..]).collect();
    (render_code(&dedented, label, language, context.theme, context.width), next)
}

/// Renders pre-formatted code with a language label, a tinted full-width background, and
/// syntax highlighting. Long lines are hard-wrapped so no column is lost.
#[must_use]
pub(crate) fn render_code(
    body: &[&str],
    label: &str,
    language: Option<Language>,
    theme: &Theme,
    width: usize,
) -> Vec<Line<'static>> {
    let width = width.max(1);
    let mut output = Vec::with_capacity(body.len() + 1);
    if !label.is_empty() {
        let mut spans =
            vec![Span::styled(text::truncate(&format!(" {label} "), width), theme.code_label)];
        pad_to_width(&mut spans, width, theme.code_block);
        output.push(Line::from(spans));
    }
    let mut highlighter = language.map(Highlighter::new);
    let gutter = usize::from(width > 2);
    for line in body {
        let spans: Vec<Span<'static>> = match &mut highlighter {
            Some(highlighter) => highlighter
                .line(line)
                .into_iter()
                .map(|(kind, token)| Span::styled(token.to_owned(), kind.style(theme)))
                .collect(),
            None => vec![Span::styled((*line).to_owned(), theme.code_block)],
        };
        for row in hard_wrap(&spans, width - 2 * gutter) {
            let mut padded = Vec::with_capacity(row.len() + 2);
            if gutter > 0 {
                padded.push(Span::styled(" ", theme.code_block));
            }
            padded.extend(row);
            pad_to_width(&mut padded, width, theme.code_block);
            output.push(Line::from(padded));
        }
    }
    output
}

fn block_quote(lines: &[&str], start: usize, context: Context<'_>) -> (Vec<Line<'static>>, usize) {
    let mut end = start;
    let mut inner = Vec::new();
    while end < lines.len() && is_quote(lines[end]) {
        let body = lines[end].trim_start().strip_prefix('>').unwrap_or("");
        inner.push(body.strip_prefix(' ').unwrap_or(body));
        end += 1;
    }
    let nested = Context { base: context.theme.quote, ..context.nested(2, end == lines.len()) };
    let bar = Span::styled("▎ ", context.theme.quote);
    let rendered =
        render_blocks(&inner, nested).into_iter().map(|line| prefixed(bar.clone(), line)).collect();
    (rendered, end)
}

fn prefixed(prefix: Span<'static>, line: Line<'static>) -> Line<'static> {
    let mut spans = Vec::with_capacity(line.spans.len() + 1);
    spans.push(prefix);
    spans.extend(line.spans);
    Line::from(spans)
}

fn list(lines: &[&str], start: usize, context: Context<'_>) -> (Vec<Line<'static>>, usize) {
    let Some(first) = list_marker(lines[start]) else {
        return paragraph(lines, start, context, true);
    };
    let base_indent = first.indent;
    let ordered = matches!(first.kind, MarkerKind::Ordered(_));
    let mut output = Vec::new();
    let mut index = start;
    let mut loose_gap = false;

    while index < lines.len() {
        let Some(marker) = list_marker(lines[index]).filter(|marker| {
            marker.indent < base_indent + 2
                && matches!(marker.kind, MarkerKind::Ordered(_)) == ordered
                && !is_rule(lines[index])
        }) else {
            break;
        };
        // Collect the item's lines: its first line, indented continuations, blank lines
        // that are followed by more of the item, and lazy paragraph continuations.
        let mut item: Vec<&str> = vec![marker.rest];
        let strip = base_indent + marker.width;
        let mut next = index + 1;
        while next < lines.len() {
            let line = lines[next];
            if line.trim().is_empty() {
                let resumes = lines[next + 1..]
                    .iter()
                    .find(|line| !line.trim().is_empty())
                    .is_some_and(|line| indent_of(line) >= base_indent + 2);
                if !resumes {
                    break;
                }
                item.push("");
            } else if indent_of(line) >= base_indent + 2 {
                item.push(&line[indent_of(line).min(strip)..]);
            } else if !item.last().is_some_and(|previous| previous.trim().is_empty())
                && !interrupts_paragraph(lines, next)
                && list_marker(line).is_none()
            {
                item.push(line.trim_start());
            } else {
                break;
            }
            next += 1;
        }

        let (label, body_start) = item_label(&marker.kind, item[0]);
        item[0] = body_start;
        let label_width = text::display_width(&label);
        let rendered = render_blocks(&item, context.nested(label_width, next == lines.len()));
        if loose_gap && !output.is_empty() {
            output.push(Line::default());
        }
        let continuation = Span::raw(" ".repeat(label_width));
        if rendered.is_empty() {
            output.push(Line::from(Span::styled(label.clone(), context.theme.list_marker)));
        }
        for (row, line) in rendered.into_iter().enumerate() {
            let prefix = if row == 0 {
                Span::styled(label.clone(), context.theme.list_marker)
            } else {
                continuation.clone()
            };
            output.push(prefixed(prefix, line));
        }

        index = next;
        // Blank lines between items make the list loose.
        let mut lookahead = index;
        while lookahead < lines.len() && lines[lookahead].trim().is_empty() {
            lookahead += 1;
        }
        if lookahead > index {
            let continues = lookahead < lines.len()
                && list_marker(lines[lookahead]).is_some_and(|marker| {
                    marker.indent < base_indent + 2
                        && matches!(marker.kind, MarkerKind::Ordered(_)) == ordered
                });
            if !continues {
                break;
            }
            loose_gap = true;
            index = lookahead;
        }
    }
    (output, index.max(start + 1))
}

/// The rendered marker for a list item, and the item text after any task checkbox.
fn item_label<'a>(kind: &MarkerKind, first_line: &'a str) -> (String, &'a str) {
    for (checkbox, symbol) in [("[ ]", "☐ "), ("[x]", "☑ "), ("[X]", "☑ ")] {
        if let Some(rest) = first_line.strip_prefix(checkbox)
            && (rest.is_empty() || rest.starts_with(' '))
        {
            return (symbol.to_owned(), rest.trim_start());
        }
    }
    match kind {
        MarkerKind::Bullet => ("• ".to_owned(), first_line),
        MarkerKind::Ordered(number) => (format!("{number} "), first_line),
    }
}

fn table(lines: &[&str], start: usize, context: Context<'_>) -> (Vec<Line<'static>>, usize) {
    let Some(alignments) = lines.get(start + 1).and_then(|line| delimiter_row(line)) else {
        return paragraph(lines, start, context, true);
    };
    let columns = alignments.len();
    let mut end = start + 2;
    while end < lines.len() && !lines[end].trim().is_empty() && lines[end].contains('|') {
        end += 1;
    }
    let tail = context.tail && end == lines.len();
    let theme = context.theme;
    let parse_row = |line: &str, style: Style, tail: bool| -> Vec<Vec<Span<'static>>> {
        let mut cells = split_row(line);
        cells.resize(columns, String::new());
        cells.iter().map(|cell| inline(cell, style, theme, tail)).collect()
    };
    let header = parse_row(lines[start], context.base.patch(theme.table_header), false);
    let body: Vec<Vec<Vec<Span<'static>>>> = lines[start + 2..end]
        .iter()
        .enumerate()
        .map(|(row, line)| parse_row(line, context.base, tail && start + 3 + row == end))
        .collect();

    // Borders cost one cell per column plus one, and each cell has a space either side.
    let overhead = 3 * columns + 1;
    if context.width < overhead + columns {
        // Too narrow for a grid: fall back to one "header: value" line per cell.
        let mut output = Vec::new();
        for row in &body {
            for (column, cell) in row.iter().enumerate() {
                let mut spans = header[column].clone();
                spans.push(Span::styled(": ", theme.table_border));
                spans.extend(cell.iter().cloned());
                output.extend(wrap_spans(&spans, context.width, &[], &[]));
            }
            output.push(Line::default());
        }
        output.pop();
        return (output, end);
    }

    let natural: Vec<usize> = (0..columns)
        .map(|column| {
            std::iter::once(&header)
                .chain(body.iter())
                .map(|row| spans_width(&row[column]))
                .max()
                .unwrap_or(0)
                .max(1)
        })
        .collect();
    let widths = fit_columns(&natural, context.width - overhead);

    let border = |left: &str, middle: &str, right: &str| -> Line<'static> {
        let mut rule = String::from(left);
        for (column, width) in widths.iter().enumerate() {
            rule.push_str(&"─".repeat(width + 2));
            rule.push_str(if column + 1 == columns { right } else { middle });
        }
        Line::styled(rule, theme.table_border)
    };
    let render_row = |row: &[Vec<Span<'static>>], output: &mut Vec<Line<'static>>| {
        let cells: Vec<Vec<Line<'static>>> = row
            .iter()
            .zip(&widths)
            .map(|(cell, width)| wrap_spans(cell, *width, &[], &[]))
            .collect();
        let height = cells.iter().map(Vec::len).max().unwrap_or(1);
        for line_index in 0..height {
            let mut spans = vec![Span::styled("│", theme.table_border)];
            for (column, cell) in cells.iter().enumerate() {
                let content = cell.get(line_index).map_or(&[][..], |line| &line.spans[..]);
                let free = widths[column].saturating_sub(spans_width(content));
                let (left, right) = match alignments[column] {
                    Alignment::Left => (0, free),
                    Alignment::Right => (free, 0),
                    Alignment::Center => (free / 2, free - free / 2),
                };
                spans.push(Span::raw(" ".repeat(left + 1)));
                spans.extend(content.iter().cloned());
                spans.push(Span::raw(" ".repeat(right + 1)));
                spans.push(Span::styled("│", theme.table_border));
            }
            output.push(Line::from(spans));
        }
    };

    let mut output = vec![border("┌", "┬", "┐")];
    render_row(&header, &mut output);
    output.push(border("├", "┼", "┤"));
    for row in &body {
        render_row(row, &mut output);
    }
    output.push(border("└", "┴", "┘"));
    (output, end)
}

/// Shrinks natural column widths to fit `available` cells: narrow columns keep their
/// width and the remaining space is shared evenly among the wide ones.
fn fit_columns(natural: &[usize], available: usize) -> Vec<usize> {
    let mut widths = natural.to_vec();
    if natural.iter().sum::<usize>() <= available {
        return widths;
    }
    let mut remaining = available;
    let mut unresolved: Vec<usize> = (0..natural.len()).collect();
    loop {
        let share = (remaining / unresolved.len().max(1)).max(1);
        let (fits, wide): (Vec<usize>, Vec<usize>) =
            unresolved.iter().partition(|column| natural[**column] <= share);
        if fits.is_empty() || wide.is_empty() {
            let mut spare = remaining.saturating_sub(share * wide.len());
            for column in wide {
                widths[column] = share + usize::from(spare > 0);
                spare = spare.saturating_sub(1);
            }
            return widths;
        }
        for column in fits {
            remaining = remaining.saturating_sub(natural[column]);
        }
        unresolved = wide;
    }
}

// ---------------------------------------------------------------------------------------
// Inline parsing
// ---------------------------------------------------------------------------------------

/// Parses inline Markdown to styled spans. With `tail`, constructs left open at the end
/// of `source` are styled as though closed, and a dangling delimiter run is withheld.
#[must_use]
pub(crate) fn inline(source: &str, base: Style, theme: &Theme, tail: bool) -> Vec<Span<'static>> {
    let characters: Vec<char> = source.chars().collect();
    let mut output = Vec::new();
    inline_into(&characters, base, theme, tail, 0, &mut output);
    output
}

fn push(output: &mut Vec<Span<'static>>, content: &str, style: Style) {
    if content.is_empty() {
        return;
    }
    match output.last_mut() {
        Some(last) if last.style == style => last.content.to_mut().push_str(content),
        _ => output.push(Span::styled(content.to_owned(), style)),
    }
}

fn run_length(characters: &[char], start: usize) -> usize {
    characters[start..].iter().take_while(|character| **character == characters[start]).count()
}

fn is_word(character: char) -> bool {
    character.is_alphanumeric()
}

fn left_flanking(characters: &[char], start: usize, length: usize) -> bool {
    let marker = characters[start];
    characters.get(start + length).is_some_and(|next| !next.is_whitespace())
        && (marker != '_' || !start.checked_sub(1).is_some_and(|index| is_word(characters[index])))
}

fn right_flanking(characters: &[char], start: usize, length: usize) -> bool {
    let marker = characters[start];
    start.checked_sub(1).is_some_and(|index| !characters[index].is_whitespace())
        && (marker != '_' || !characters.get(start + length).is_some_and(|next| is_word(*next)))
}

/// Finds the end of a code span whose opening run of `length` backticks ends at `start`.
fn code_span_end(characters: &[char], start: usize, length: usize) -> Option<usize> {
    let mut index = start;
    while index < characters.len() {
        if characters[index] == '`' {
            let run = run_length(characters, index);
            if run == length {
                return Some(index);
            }
            index += run;
        } else {
            index += 1;
        }
    }
    None
}

/// Finds the index of the delimiter run closing an emphasis opened with `length` copies
/// of `marker`, skipping escapes, code spans, and nested emphasis of other lengths.
fn find_closer(
    characters: &[char],
    start: usize,
    marker: char,
    length: usize,
    depth: usize,
) -> Option<usize> {
    let mut index = start;
    while index < characters.len() {
        let character = characters[index];
        if character == '\\' {
            index += 2;
        } else if character == '`' {
            let run = run_length(characters, index);
            index =
                code_span_end(characters, index + run, run).map_or(index + run, |end| end + run);
        } else if character == marker {
            let run = run_length(characters, index);
            let opens = left_flanking(characters, index, run);
            if right_flanking(characters, index, run) && run >= length && (run == length || !opens)
            {
                return Some(index);
            }
            let nested = if opens && run != length && depth < MAX_DEPTH {
                find_closer(characters, index + run, marker, run.min(3), depth + 1)
            } else {
                None
            };
            index = nested.map_or(index + run, |closer| closer + run.min(3));
        } else {
            index += 1;
        }
    }
    None
}

fn matching_bracket(characters: &[char], start: usize, open: char, close: char) -> Option<usize> {
    let mut depth = 0usize;
    let mut index = start;
    while index < characters.len() {
        match characters[index] {
            '\\' => index += 1,
            character if character == open => depth += 1,
            character if character == close => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    return Some(index);
                }
            }
            _ => {}
        }
        index += 1;
    }
    None
}

fn url_end(characters: &[char], start: usize) -> usize {
    let mut end = start;
    while end < characters.len()
        && !characters[end].is_whitespace()
        && !"<>\"`".contains(characters[end])
    {
        end += 1;
    }
    // Sentence punctuation and unbalanced closers directly after a URL are not part of it.
    while end > start {
        let last = characters[end - 1];
        let unbalanced_paren = last == ')'
            && characters[start..end].iter().filter(|c| **c == ')').count()
                > characters[start..end].iter().filter(|c| **c == '(').count();
        if ".,;:!?'*_]".contains(last) || unbalanced_paren {
            end -= 1;
        } else {
            break;
        }
    }
    end
}

fn starts_with(characters: &[char], index: usize, pattern: &str) -> bool {
    (index..)
        .zip(pattern.chars())
        .all(|(position, expected)| characters.get(position) == Some(&expected))
}

fn collect(characters: &[char]) -> String {
    characters.iter().collect()
}

#[allow(clippy::too_many_lines)]
fn inline_into(
    characters: &[char],
    style: Style,
    theme: &Theme,
    tail: bool,
    depth: usize,
    output: &mut Vec<Span<'static>>,
) {
    if depth > MAX_DEPTH {
        push(output, &collect(characters), style);
        return;
    }
    let length = characters.len();
    let mut literal = String::new();
    let mut index = 0;
    macro_rules! flush {
        () => {
            push(output, &literal, style);
            literal.clear();
        };
    }
    while index < length {
        let character = characters[index];
        match character {
            '\\' if characters.get(index + 1).is_some_and(char::is_ascii_punctuation) => {
                literal.push(characters[index + 1]);
                index += 2;
            }
            '`' => {
                let run = run_length(characters, index);
                let body_start = index + run;
                let (body_end, next) = match code_span_end(characters, body_start, run) {
                    Some(end) => (end, end + run),
                    None if tail => (length, length),
                    None => {
                        literal.extend(std::iter::repeat_n('`', run));
                        index = body_start;
                        continue;
                    }
                };
                flush!();
                let mut body = &characters[body_start..body_end];
                if body.len() > 2
                    && body[0] == ' '
                    && body[body.len() - 1] == ' '
                    && body.iter().any(|character| *character != ' ')
                {
                    body = &body[1..body.len() - 1];
                }
                push(output, &collect(body), style.patch(theme.inline_code));
                index = next;
            }
            '*' | '_' | '~' => {
                let run = run_length(characters, index);
                let usable = if character == '~' { run == 2 } else { run <= 3 };
                if !usable || !left_flanking(characters, index, run) {
                    // A dangling run at the very end of a stream may yet become an
                    // opener, so it is withheld rather than shown and later removed.
                    if !(tail && index + run == length && usable) {
                        literal.extend(std::iter::repeat_n(character, run));
                    }
                    index += run;
                    continue;
                }
                let body_start = index + run;
                let closer = find_closer(characters, body_start, character, run, 0);
                if closer.is_none() && !tail {
                    literal.extend(std::iter::repeat_n(character, run));
                    index = body_start;
                    continue;
                }
                flush!();
                let patch = match (character, run) {
                    ('~', _) => theme.strike,
                    (_, 1) => theme.emphasis,
                    (_, 2) => theme.strong,
                    _ => theme.strong.patch(theme.emphasis),
                };
                let body_end = closer.unwrap_or(length);
                inline_into(
                    &characters[body_start..body_end],
                    style.patch(patch),
                    theme,
                    tail && closer.is_none(),
                    depth + 1,
                    output,
                );
                index = closer.map_or(length, |closer| closer + run);
            }
            '!' if characters.get(index + 1) == Some(&'[') => {
                // Images render as their alt text link; drop the bang.
                index += 1;
            }
            '[' => {
                let Some(close) = matching_bracket(characters, index, '[', ']') else {
                    if !(tail && index + 1 == length) {
                        literal.push('[');
                    }
                    index += 1;
                    continue;
                };
                if characters.get(close + 1) != Some(&'(') {
                    literal.push('[');
                    index += 1;
                    continue;
                }
                let url_close = matching_bracket(characters, close + 1, '(', ')');
                if url_close.is_none() && !tail {
                    literal.push('[');
                    index += 1;
                    continue;
                }
                flush!();
                let label = &characters[index + 1..close];
                inline_into(label, style.patch(theme.link), theme, false, depth + 1, output);
                if let Some(url_close) = url_close {
                    let target = collect(&characters[close + 2..url_close]);
                    // Strip an optional title: (url "title").
                    let url = target.split_whitespace().next().unwrap_or("");
                    if !url.is_empty() && url != collect(label) && !url.starts_with('#') {
                        push(output, &format!(" ({url})"), style.patch(theme.link_url));
                    }
                }
                index = url_close.map_or(length, |url_close| url_close + 1);
            }
            '<' => {
                let end = characters[index..].iter().position(|character| *character == '>');
                let body = end.map(|end| collect(&characters[index + 1..index + end]));
                match body {
                    Some(body)
                        if body.eq_ignore_ascii_case("br") || body.eq_ignore_ascii_case("br/") =>
                    {
                        literal.push('\n');
                        index += body.len() + 2;
                    }
                    Some(body)
                        if !body.contains(char::is_whitespace)
                            && (body.contains("://") || body.starts_with("mailto:")) =>
                    {
                        flush!();
                        push(output, &body, style.patch(theme.link));
                        index += body.chars().count() + 2;
                    }
                    _ => {
                        literal.push('<');
                        index += 1;
                    }
                }
            }
            'h' if (starts_with(characters, index, "http://")
                || starts_with(characters, index, "https://"))
                && !index.checked_sub(1).is_some_and(|previous| is_word(characters[previous])) =>
            {
                let end = url_end(characters, index);
                flush!();
                push(output, &collect(&characters[index..end]), style.patch(theme.link));
                index = end.max(index + 1);
            }
            other => {
                literal.push(other);
                index += 1;
            }
        }
    }
    flush!();
}

#[cfg(test)]
mod tests {
    use crate::{ThemeName, text::line_text};

    use super::*;

    #[test]
    fn code_blocks_are_extracted_without_fences_or_fence_indentation() {
        let source = "Intro `inline` text\n\n```rust\nfn main() {\n    run();\n}\n```\n\n~~~\nplain ``` inside\n~~~\n\n- item\n\n  ```sh\n  echo one\n    echo indented\n  ```\n";
        assert_eq!(
            code_blocks(source),
            ["fn main() {\n    run();\n}", "plain ``` inside", "echo one\n  echo indented"]
        );
        // A longer fence holds shorter ones; a closing fence needs the same character.
        assert_eq!(code_blocks("````md\n```\ninner\n```\n````"), ["```\ninner\n```"]);
        assert_eq!(code_blocks("```\na\n~~~\nb\n```"), ["a\n~~~\nb"]);
        // Inline triple backticks are not a fence; an unterminated block is kept.
        assert!(code_blocks("use ```x``` here").is_empty());
        assert_eq!(code_blocks("text\n```py\nprint(1)\nprint(2)"), ["print(1)\nprint(2)"]);
        assert_eq!(code_blocks("```\n```"), [""]);
        assert!(code_blocks("no code at all").is_empty());
        assert!(code_blocks("").is_empty());
    }

    fn theme() -> Theme {
        Theme::named(ThemeName::Dark)
    }

    fn lines(source: &str, width: usize) -> Vec<Line<'static>> {
        render(source, &theme(), MarkdownOptions { width, streaming: false })
    }

    fn rendered(source: &str, width: usize) -> Vec<String> {
        lines(source, width).iter().map(line_text).collect()
    }

    fn streamed(source: &str) -> Vec<String> {
        render(source, &theme(), MarkdownOptions { width: 60, streaming: true })
            .iter()
            .map(line_text)
            .collect()
    }

    fn span_with<'a>(lines: &'a [Line<'static>], needle: &str) -> &'a Span<'static> {
        lines
            .iter()
            .flat_map(|line| &line.spans)
            .find(|span| span.content.contains(needle))
            .unwrap_or_else(|| panic!("no span containing {needle:?} in {lines:?}"))
    }

    #[test]
    fn paragraphs_join_soft_breaks_and_separate_with_blank_lines() {
        assert_eq!(
            rendered("first line\nsecond line\n\n\nnext paragraph", 80),
            ["first line second line", "", "next paragraph"]
        );
        assert_eq!(rendered("hard  \nbreak\\\nhere", 80), ["hard", "break", "here"]);
        assert!(rendered("", 80).is_empty());
        assert!(rendered("\n\n  \n", 80).is_empty());
    }

    #[test]
    fn inline_styles_are_applied_and_markers_removed() {
        let theme = theme();
        let output = lines("**bold** *it* _also_ ~~gone~~ `code` ***both***", 80);
        assert_eq!(line_text(&output[0]), "bold it also gone code both");
        assert_eq!(span_with(&output, "bold").style, theme.text.patch(theme.strong));
        assert_eq!(span_with(&output, "it").style, theme.text.patch(theme.emphasis));
        assert_eq!(span_with(&output, "also").style, theme.text.patch(theme.emphasis));
        assert_eq!(span_with(&output, "gone").style, theme.text.patch(theme.strike));
        assert_eq!(span_with(&output, "code").style, theme.text.patch(theme.inline_code));
        assert_eq!(
            span_with(&output, "both").style,
            theme.text.patch(theme.strong.patch(theme.emphasis))
        );
    }

    #[test]
    fn nested_emphasis_resolves_inner_and_outer_runs() {
        let theme = theme();
        let output = lines("*a **b** c* and **x *y* z**", 80);
        assert_eq!(line_text(&output[0]), "a b c and x y z");
        assert_eq!(
            span_with(&output, "b").style,
            theme.text.patch(theme.emphasis).patch(theme.strong)
        );
        assert_eq!(span_with(&output, "c").style, theme.text.patch(theme.emphasis));
        assert_eq!(
            span_with(&output, "y").style,
            theme.text.patch(theme.strong).patch(theme.emphasis)
        );
    }

    #[test]
    fn literal_delimiters_are_not_mistaken_for_emphasis() {
        assert_eq!(rendered("2 * 3 * 4", 80), ["2 * 3 * 4"]);
        assert_eq!(
            rendered("snake_case_name and __init__.py", 80),
            ["snake_case_name and init.py"]
        );
        assert_eq!(rendered("a \\*literal\\* star", 80), ["a *literal* star"]);
        assert_eq!(rendered("unclosed *star and `tick", 80), ["unclosed *star and `tick"]);
        assert_eq!(rendered("`a * b` and `` x`y ``", 80), ["a * b and x`y"]);
        assert_eq!(rendered("[not a link] and [x]", 80), ["[not a link] and [x]"]);
    }

    #[test]
    fn links_show_their_target_unless_redundant() {
        let theme = theme();
        let output = lines("see [the docs](https://example.test/a_(b)) now", 80);
        assert_eq!(line_text(&output[0]), "see the docs (https://example.test/a_(b)) now");
        assert_eq!(span_with(&output, "the docs").style, theme.text.patch(theme.link));
        assert_eq!(
            rendered("[https://x.test](https://x.test) <https://y.test> ![alt](img.png)", 80),
            ["https://x.test https://y.test alt (img.png)"]
        );
        let bare = lines("go to https://example.test/path. Then stop", 80);
        assert_eq!(span_with(&bare, "https://").content, "https://example.test/path");
    }

    #[test]
    fn headings_render_without_markers() {
        let theme = theme();
        let output = lines("# Title\n## Sub ##\n#hashtag\n####### seven", 80);
        let text: Vec<String> = output.iter().map(line_text).collect();
        assert_eq!(text, ["Title", "", "Sub", "#hashtag ####### seven"]);
        assert!(output[0].spans[0].style.add_modifier.contains(Modifier::UNDERLINED));
        assert_eq!(output[2].spans[0].style, theme.heading);
    }

    #[test]
    fn fenced_code_has_a_label_and_a_full_width_background() {
        let theme = theme();
        let output = lines("before\n```rust\nlet x = 1;\n\n  indented();\n```\nafter", 20);
        let text: Vec<String> = output.iter().map(line_text).collect();
        assert_eq!(text[0], "before");
        assert_eq!(text[2].trim_end(), " rust");
        assert_eq!(text[3].trim_end(), " let x = 1;");
        assert_eq!(text[5].trim_end(), "   indented();");
        assert_eq!(text[7], "after");
        for line in &output[2..6] {
            assert_eq!(spans_width(&line.spans), 20, "code lines are padded to full width");
            assert!(line.spans.iter().all(|span| span.style.bg.is_some()));
        }
        assert_eq!(span_with(&output, "let").style, theme.code_block.patch(theme.syntax_keyword));
    }

    #[test]
    fn code_is_hard_wrapped_and_never_parsed_as_markdown() {
        let output = rendered("~~~\n**not bold** # not heading\n- not a list\n~~~", 14);
        assert_eq!(output.concat().replace(' ', ""), "**notbold**#notheading-notalist");
        assert!(output.iter().all(|line| text::display_width(line) == 14));
    }

    #[test]
    fn lists_nest_wrap_and_keep_their_numbering() {
        assert_eq!(
            rendered("- one\n- two\n  - nested item\n  - again\n- three", 80),
            ["• one", "• two", "  • nested item", "  • again", "• three"]
        );
        assert_eq!(
            rendered("Steps:\n1. first\n2. second\n10. tenth", 80),
            ["Steps:", "1. first", "2. second", "10. tenth"]
        );
        assert_eq!(
            rendered("- a long item that wraps around", 16),
            ["• a long item", "  that wraps", "  around"]
        );
        assert_eq!(rendered("- [ ] todo\n- [x] done", 80), ["☐ todo", "☑ done"]);
    }

    #[test]
    fn list_items_hold_paragraphs_code_and_lazy_continuations() {
        let output = rendered("1. intro\ncontinued\n\n   ```sh\n   ls\n   ```\n\n2. next", 30);
        assert_eq!(output[0], "1. intro continued");
        assert_eq!(output[1].trim_end(), "");
        assert_eq!(output[2].trim_end(), "    sh");
        assert_eq!(output[3].trim_end(), "    ls");
        assert_eq!(output.last().map(String::as_str), Some("2. next"));
    }

    #[test]
    fn block_quotes_are_barred_and_recursive() {
        assert_eq!(
            rendered("> quoted **text**\n> - item\n>\n> > deeper", 80),
            ["▎ quoted text", "▎ • item", "▎ ", "▎ ▎ deeper"]
        );
    }

    #[test]
    fn rules_and_list_markers_are_distinguished() {
        assert_eq!(
            rendered("a\n\n---\n\nb\n\n* * *", 10),
            ["a", "", "──────────", "", "b", "", "──────────"]
        );
    }

    #[test]
    fn tables_align_columns_and_draw_borders() {
        let output = rendered("| Name | Qty |\n|:-----|----:|\n| apple | 3 |\n| kiwi | 12 |", 40);
        assert_eq!(
            output,
            [
                "┌───────┬─────┐",
                "│ Name  │ Qty │",
                "├───────┼─────┤",
                "│ apple │   3 │",
                "│ kiwi  │  12 │",
                "└───────┴─────┘",
            ]
        );
    }

    #[test]
    fn wide_tables_wrap_cells_and_narrow_ones_fall_back() {
        let source = "a | b\n--|--\nshort | a considerably longer cell of text\n界界界界 | `x|y`";
        let output = rendered(source, 24);
        assert!(output.iter().all(|line| text::display_width(line) <= 24), "{output:#?}");
        assert!(output.len() > 6, "long cells wrap onto extra rows: {output:#?}");
        assert!(output.concat().contains("x|y"));
        let narrow = rendered(source, 6);
        assert!(narrow.iter().any(|line| line.starts_with("a:")), "{narrow:#?}");
        assert!(narrow.iter().all(|line| !line.contains('│')));
    }

    #[test]
    fn a_pipe_without_a_delimiter_row_is_just_text() {
        assert_eq!(rendered("a | b\nc | d", 80), ["a | b c | d"]);
    }

    #[test]
    fn streaming_treats_open_constructs_as_closed() {
        assert_eq!(streamed("some **bold te"), ["some bold te"]);
        assert_eq!(streamed("call `fn_na"), ["call fn_na"]);
        assert_eq!(streamed("see [the docs](https://exa"), ["see the docs"]);
        assert_eq!(streamed("text\n```rust\nlet x")[2].trim_end(), " rust");
        assert_eq!(streamed("text\n```rust\nlet x")[3].trim_end(), " let x");
        // Dangling delimiters that may become openers are withheld, not shown then removed.
        assert_eq!(streamed("almost **"), ["almost"]);
        assert_eq!(streamed("a link ["), ["a link"]);
        assert_eq!(streamed("tick `"), ["tick"]);
    }

    #[test]
    fn streaming_output_never_shows_then_hides_emphasis_markers() {
        let source = "Intro with **bold text**, *emphasis*, `inline code` and a [link](https://x.test).\n\n- item **one**\n- item `two`\n\n```python\nprint(\"hi\")\n```\n\n| a | b |\n|---|---|\n| **1** | `2` |\n";
        let final_text = rendered(source, 60).concat();
        let boundaries: Vec<usize> = source.char_indices().map(|(index, _)| index).collect();
        for end in boundaries {
            let partial = streamed(&source[..end]).concat();
            assert!(!partial.contains("**"), "marker leaked at {end}: {partial:?}");
            assert!(!partial.contains('`'), "backtick leaked at {end}: {partial:?}");
        }
        assert!(final_text.contains("bold text"));
    }

    #[test]
    fn every_prefix_of_hostile_input_renders_within_width() {
        let source = "# H *x\n> - [ ] `a\n>> 1. **b\n```\n|a|b\n|-|-\n|c\n~~~ \\\n- \n1)\n[x](y [z](\n<br> <http://a> ![\n***\n___ _ *** **a*b**c*\n  * \u{1b}[31m界\t👨\u{200d}👩\u{200d}👧 e\u{301}\n| x |\n|:-:|\n";
        let theme = theme();
        let mut boundaries: Vec<usize> = source.char_indices().map(|(index, _)| index).collect();
        boundaries.push(source.len());
        for end in boundaries {
            for width in [0, 1, 2, 3, 7, 40] {
                for streaming in [false, true] {
                    let output =
                        render(&source[..end], &theme, MarkdownOptions { width, streaming });
                    for line in &output {
                        let text = line_text(line);
                        assert!(!text.contains('\u{1b}'));
                        if width >= 8 {
                            assert!(text::display_width(&text) <= width, "{width}: {text:?}");
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn deeply_nested_containers_are_bounded() {
        let quotes = format!("{} deep", ">".repeat(5_000));
        assert!(!rendered(&quotes, 40).is_empty());
        let emphasis = format!("{}x", "*a ".repeat(5_000));
        assert!(!rendered(&emphasis, 40).is_empty());
        let brackets = "[".repeat(5_000);
        assert!(!rendered(&brackets, 40).is_empty());
    }

    #[test]
    fn stable_splits_fall_on_top_level_blank_lines_outside_fences() {
        fn at(source: &str) -> &str {
            &source[stable_split(source, 0)..]
        }
        assert_eq!(at("one\n\ntwo\n\nthree"), "three");
        assert_eq!(at("no blank line\nyet"), "no blank line\nyet");
        assert_eq!(at("para\n\n"), "para\n\n", "nothing follows the blank line yet");
        assert_eq!(at("- item\n\n  continuation"), "- item\n\n  continuation");
        assert_eq!(at("- item\n\n- sibling"), "- sibling");
        assert_eq!(at("a\n\n```\ncode\n\nmore code"), "```\ncode\n\nmore code");
        assert_eq!(at("a\n\n```\ncode\n```\n\nafter"), "after");
        assert_eq!(at("a\n\n``"), "``", "a possible fence starts the unstable tail");
        assert_eq!(at("a\n\n```rust"), "```rust");
        assert_eq!(at("\n\nfirst"), "\n\nfirst", "leading blank lines are not a boundary");
        let source = "one\n\ntwo\n\nthree\n\nfour";
        let first = stable_split(source, 0);
        assert_eq!(stable_split(source, source.find("two").unwrap()), first, "scans resume");
    }

    #[test]
    fn rendering_split_parts_matches_rendering_the_whole() {
        let source = "# Title\n\nIntro **bold**\nsoft\n\n- a\n- b\n\n  continued\n\n- c\n\n1. x\n\n2. y\n\n> quote\n\n> more\n\n```rust\nfn a() {}\n\nfn b() {}\n```\n\n| a | b |\n|---|---|\n| 1 | 2 |\n\n---\n\n  indented para\n\nlast `code` line\n";
        let theme = theme();
        let mut boundaries: Vec<usize> = source.char_indices().map(|(index, _)| index).collect();
        boundaries.push(source.len());
        for end in boundaries {
            let partial = &source[..end];
            let split = stable_split(partial, 0);
            let whole = render(partial, &theme, MarkdownOptions { width: 30, streaming: true });
            let mut parts =
                render(&partial[..split], &theme, MarkdownOptions { width: 30, streaming: false });
            let tail =
                render(&partial[split..], &theme, MarkdownOptions { width: 30, streaming: true });
            if !parts.is_empty() && !tail.is_empty() {
                parts.push(Line::default());
            }
            parts.extend(tail);
            assert_eq!(parts, whole, "split at {split} of {partial:?}");
        }
    }

    #[test]
    fn column_fitting_preserves_narrow_columns() {
        assert_eq!(fit_columns(&[3, 4], 20), [3, 4]);
        assert_eq!(fit_columns(&[2, 40], 20), [2, 18]);
        assert_eq!(fit_columns(&[30, 30], 21), [11, 10]);
        assert_eq!(fit_columns(&[30, 30, 30], 2), [1, 1, 1]);
    }
}
