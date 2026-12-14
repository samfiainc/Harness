//! Byte-budgeted, UTF-8 safe truncation helpers shared by every tool.
//!
//! Tool output is paid for in model tokens, so each helper guarantees that its result never
//! exceeds the requested byte budget and never splits a UTF-8 sequence. Truncation always leaves
//! an explicit marker when the budget allows one, so a model can tell elided output from complete
//! output.

use std::borrow::Cow;

/// Bytes reserved for the elision marker (`\n… [1,234 lines / 56 KB elided] …\n`).
const MARKER_RESERVE: usize = 64;
/// Marker appended by [`truncate_head`].
const HEAD_MARKER: &str = "\n… [output truncated]";

/// Result of a truncation attempt.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Truncated {
    /// Text that fits the byte budget.
    pub text: String,
    /// Whether anything was removed.
    pub truncated: bool,
    /// Number of bytes removed from the input.
    pub elided_bytes: usize,
    /// Number of line breaks removed from the input.
    pub elided_lines: usize,
}

impl Truncated {
    fn untouched(input: &str) -> Self {
        Self { text: input.to_owned(), truncated: false, elided_bytes: 0, elided_lines: 0 }
    }
}

/// Keep the head and tail of `input`, eliding the middle so the result fits `max_bytes`.
///
/// The head receives roughly 60% of the budget because the start of command output and diffs
/// usually carries the most context, while the tail carries the final status. Cuts prefer line
/// boundaries and always fall on character boundaries. The elided span is replaced with a marker
/// such as `… [1,234 lines / 56 KB elided] …`. When the budget is too small to hold a marker the
/// result is a bare prefix of the input.
#[must_use]
pub fn truncate_middle(input: &str, max_bytes: usize) -> Truncated {
    if input.len() <= max_bytes {
        return Truncated::untouched(input);
    }
    if max_bytes < MARKER_RESERVE * 2 {
        return bare_prefix(input, max_bytes);
    }

    let budget = max_bytes - MARKER_RESERVE;
    let head_budget = budget * 3 / 5;
    let tail_budget = budget - head_budget;
    let head_end = head_cut(input, head_budget);
    let tail_start = tail_cut(input, input.len() - tail_budget).max(head_end);

    let elided = &input[head_end..tail_start];
    let elided_lines = count_lines(elided);
    let marker = format!(
        "… [{} / {} elided] …",
        pluralize(elided_lines, "line"),
        format_bytes(elided.len())
    );
    let head = &input[..head_end];
    let tail = &input[tail_start..];
    let mut text = String::with_capacity(head.len() + marker.len() + tail.len() + 2);
    text.push_str(head);
    if !head.is_empty() && !head.ends_with('\n') {
        text.push('\n');
    }
    text.push_str(&marker);
    if !tail.is_empty() {
        text.push('\n');
        text.push_str(tail);
    }
    debug_assert!(text.len() <= max_bytes);
    Truncated { text, truncated: true, elided_bytes: elided.len(), elided_lines }
}

/// Keep only the head of `input`, appending `… [output truncated]` when the budget allows.
#[must_use]
pub fn truncate_head(input: &str, max_bytes: usize) -> Truncated {
    if input.len() <= max_bytes {
        return Truncated::untouched(input);
    }
    if max_bytes < HEAD_MARKER.len() {
        return bare_prefix(input, max_bytes);
    }
    let end = floor_char_boundary(input, max_bytes - HEAD_MARKER.len());
    let elided = &input[end..];
    Truncated {
        text: format!("{}{HEAD_MARKER}", &input[..end]),
        truncated: true,
        elided_bytes: elided.len(),
        elided_lines: count_lines(elided),
    }
}

/// Shorten one line to at most `max_chars` characters, noting how many were dropped.
///
/// Returns the line unchanged (borrowed) when it already fits.
#[must_use]
pub fn truncate_line(line: &str, max_chars: usize) -> Cow<'_, str> {
    // Byte length bounds character count, so short lines skip the character scan entirely.
    if line.len() <= max_chars {
        return Cow::Borrowed(line);
    }
    let Some((cut, _)) = line.char_indices().nth(max_chars) else {
        return Cow::Borrowed(line);
    };
    let dropped = line[cut..].chars().count();
    Cow::Owned(format!("{}… [+{} chars]", &line[..cut], format_count(dropped)))
}

/// Show a window of at most `max_chars` characters of `line` centred on the byte range
/// `focus`, marking elided sides with `…`. Used to keep a search hit visible on very long lines.
#[must_use]
pub fn truncate_line_around(
    line: &str,
    focus: std::ops::Range<usize>,
    max_chars: usize,
) -> Cow<'_, str> {
    if line.len() <= max_chars {
        return Cow::Borrowed(line);
    }
    let total = line.chars().count();
    if total <= max_chars {
        return Cow::Borrowed(line);
    }
    let focus_start = line[..floor_char_boundary(line, focus.start)].chars().count();
    let focus_len = line[floor_char_boundary(line, focus.start)
        ..floor_char_boundary(line, focus.end.max(focus.start))]
        .chars()
        .count();
    let lead = max_chars.saturating_sub(focus_len.min(max_chars)) / 2;
    let start = focus_start.saturating_sub(lead).min(total - max_chars);
    let window: String = line.chars().skip(start).take(max_chars).collect();
    let mut text = String::with_capacity(window.len() + 8);
    if start > 0 {
        text.push('…');
    }
    text.push_str(&window);
    if start + max_chars < total {
        text.push('…');
    }
    Cow::Owned(text)
}

/// Largest index `<= index` that lies on a character boundary of `input`.
#[must_use]
pub fn floor_char_boundary(input: &str, index: usize) -> usize {
    let mut index = index.min(input.len());
    while !input.is_char_boundary(index) {
        index -= 1;
    }
    index
}

/// Format an integer with thousands separators (`1234567` → `1,234,567`).
#[must_use]
pub fn format_count(value: usize) -> String {
    let digits = value.to_string();
    let mut formatted = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            formatted.push(',');
        }
        formatted.push(digit);
    }
    formatted
}

/// Format a byte count compactly (`512 B`, `56 KB`, `1.5 MB`).
#[must_use]
pub fn format_bytes(bytes: usize) -> String {
    const KB: usize = 1024;
    const MB: usize = 1024 * KB;
    const GB: usize = 1024 * MB;
    if bytes < KB {
        format!("{bytes} B")
    } else if bytes < 10 * KB {
        format!("{:.1} KB", bytes as f64 / KB as f64)
    } else if bytes < MB {
        format!("{} KB", bytes / KB)
    } else if bytes < GB {
        format!("{:.1} MB", bytes as f64 / MB as f64)
    } else {
        format!("{:.1} GB", bytes as f64 / GB as f64)
    }
}

pub(crate) fn pluralize(count: usize, noun: &str) -> String {
    if count == 1 { format!("1 {noun}") } else { format!("{} {noun}s", format_count(count)) }
}

fn bare_prefix(input: &str, max_bytes: usize) -> Truncated {
    let end = floor_char_boundary(input, max_bytes);
    let elided = &input[end..];
    Truncated {
        text: input[..end].to_owned(),
        truncated: true,
        elided_bytes: elided.len(),
        elided_lines: count_lines(elided),
    }
}

fn count_lines(text: &str) -> usize {
    text.bytes().filter(|byte| *byte == b'\n').count()
}

/// End of the head: the last line break within `budget`, or a character boundary when the head
/// would otherwise lose more than half its budget to a long line.
fn head_cut(input: &str, budget: usize) -> usize {
    let limit = floor_char_boundary(input, budget);
    match input[..limit].rfind('\n') {
        Some(newline) if newline + 1 >= limit / 2 => newline + 1,
        _ => limit,
    }
}

/// Start of the tail: the first line start at or after `from`, unless that skips more than half
/// of the tail budget.
fn tail_cut(input: &str, from: usize) -> usize {
    let mut start = from.min(input.len());
    while !input.is_char_boundary(start) {
        start += 1;
    }
    let tail_len = input.len() - start;
    match input[start..].find('\n') {
        Some(newline) if newline < tail_len / 2 => start + newline + 1,
        _ => start,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_input_is_returned_untouched() {
        let result = truncate_middle("hello\nworld\n", 1024);
        assert_eq!(result.text, "hello\nworld\n");
        assert!(!result.truncated);
        assert_eq!(result.elided_bytes, 0);
    }

    #[test]
    fn middle_elision_keeps_head_and_tail_on_line_boundaries() {
        let input = (1..=2000).map(|line| format!("line {line}\n")).collect::<String>();
        let result = truncate_middle(&input, 400);
        assert!(result.truncated);
        assert!(result.text.len() <= 400);
        assert!(result.text.starts_with("line 1\nline 2\n"));
        assert!(result.text.ends_with("line 2000\n"));
        let marker = result.text.lines().find(|line| line.starts_with('…')).unwrap();
        assert!(marker.ends_with("elided] …"), "{marker}");
        assert!(marker.contains("lines / "), "{marker}");
        // Every surviving line is intact: no line was cut in half.
        for line in result.text.lines().filter(|line| !line.starts_with('…')) {
            assert!(line.strip_prefix("line ").is_some_and(|n| n.parse::<u32>().is_ok()), "{line}");
        }
        assert_eq!(result.elided_bytes + result.text.len() - marker.len() - 1, input.len());
    }

    #[test]
    fn marker_reports_thousands_separated_counts() {
        let input = "x\n".repeat(50_000);
        let result = truncate_middle(&input, 256);
        assert!(result.text.contains("lines / "));
        assert!(result.text.contains(','), "{}", result.text);
        assert!(result.text.contains("KB elided] …"), "{}", result.text);
        assert_eq!(result.elided_lines, result.elided_bytes / 2);
    }

    #[test]
    fn every_budget_is_respected_without_splitting_utf8() {
        let input = "🦀é界a\n".repeat(200);
        for budget in 0..600 {
            let middle = truncate_middle(&input, budget);
            assert!(middle.text.len() <= budget, "middle {budget}: {}", middle.text.len());
            assert!(middle.truncated);
            let head = truncate_head(&input, budget);
            assert!(head.text.len() <= budget, "head {budget}: {}", head.text.len());
            assert!(head.truncated);
        }
    }

    #[test]
    fn a_single_enormous_line_is_cut_on_character_boundaries() {
        let input = "界".repeat(10_000);
        let result = truncate_middle(&input, 300);
        assert!(result.text.len() <= 300);
        assert!(result.text.starts_with('界'));
        assert!(result.text.ends_with('界'));
        assert!(result.text.contains("0 lines / "));
    }

    #[test]
    fn head_truncation_appends_a_marker_when_it_fits() {
        let result = truncate_head(&"a界b".repeat(10), 24);
        assert_eq!(result.text, "a\n… [output truncated]");
        assert_eq!(truncate_head("a界b", 2).text, "a");
        assert!(!truncate_head("abc", 3).truncated);
    }

    #[test]
    fn long_lines_report_dropped_characters() {
        assert_eq!(truncate_line("short", 10), "short");
        assert_eq!(truncate_line(&"界".repeat(5), 5), "界界界界界");
        assert_eq!(truncate_line(&"é".repeat(1500), 4), "éééé… [+1,496 chars]");
    }

    #[test]
    fn windows_stay_centred_on_the_focus() {
        let line = format!("{}needle{}", "a".repeat(500), "b".repeat(500));
        let window = truncate_line_around(&line, 500..506, 40);
        assert!(window.contains("needle"), "{window}");
        assert!(window.starts_with('…') && window.ends_with('…'));
        assert_eq!(window.chars().count(), 42);

        let start = truncate_line_around(&line, 0..3, 40);
        assert!(start.starts_with("aaa") && start.ends_with('…'));
        let end = truncate_line_around(&line, 1003..1006, 40);
        assert!(end.starts_with('…') && end.ends_with("bbb"));
        assert_eq!(truncate_line_around("tiny", 0..1, 40), "tiny");
    }

    #[test]
    fn counts_and_sizes_are_human_readable() {
        assert_eq!(format_count(0), "0");
        assert_eq!(format_count(999), "999");
        assert_eq!(format_count(1234), "1,234");
        assert_eq!(format_count(1_234_567), "1,234,567");
        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(1536), "1.5 KB");
        assert_eq!(format_bytes(56 * 1024), "56 KB");
        assert_eq!(format_bytes(3 * 1024 * 1024 / 2), "1.5 MB");
        assert_eq!(pluralize(1, "line"), "1 line");
        assert_eq!(pluralize(1234, "line"), "1,234 lines");
    }
}
