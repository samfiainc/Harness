//! Unicode-aware measuring, sanitising, wrapping, and truncation of styled text.
//!
//! Widths are measured per grapheme cluster, the same way Ratatui lays cells out, so wide
//! characters, combining marks, and emoji sequences wrap exactly where they will be drawn.

use std::borrow::Cow;

use ratatui::{
    style::Style,
    text::{Line, Span},
};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

const TAB: &str = "    ";

/// Display width of a string in terminal cells.
#[must_use]
pub(crate) fn display_width(text: &str) -> usize {
    text.graphemes(true).map(grapheme_width).sum()
}

fn grapheme_width(grapheme: &str) -> usize {
    UnicodeWidthStr::width(grapheme)
}

/// Expands tabs and removes control characters (including escape sequences' introducers) so
/// untrusted model and tool output cannot move the cursor or corrupt width accounting.
/// Newlines are preserved; carriage returns are dropped.
#[must_use]
pub(crate) fn sanitize(text: &str) -> Cow<'_, str> {
    if !text.chars().any(|character| character != '\n' && character.is_control()) {
        return Cow::Borrowed(text);
    }
    let mut clean = String::with_capacity(text.len());
    for character in text.chars() {
        match character {
            '\n' => clean.push('\n'),
            '\t' => clean.push_str(TAB),
            other if other.is_control() => {}
            other => clean.push(other),
        }
    }
    Cow::Owned(clean)
}

/// Truncates to at most `width` cells, ending with `…` when anything was removed.
#[must_use]
pub(crate) fn truncate(text: &str, width: usize) -> String {
    if display_width(text) <= width {
        return text.to_owned();
    }
    if width == 0 {
        return String::new();
    }
    let mut result = String::new();
    let mut used = 0;
    for grapheme in text.graphemes(true) {
        let grapheme_width = grapheme_width(grapheme);
        if used + grapheme_width > width - 1 {
            break;
        }
        result.push_str(grapheme);
        used += grapheme_width;
    }
    result.push('…');
    result
}

/// Keeps the tail of a string within `width` cells, starting with `…` when truncated.
#[must_use]
pub(crate) fn truncate_start(text: &str, width: usize) -> String {
    if display_width(text) <= width {
        return text.to_owned();
    }
    if width == 0 {
        return String::new();
    }
    let mut kept = Vec::new();
    let mut used = 0;
    for grapheme in text.graphemes(true).rev() {
        let grapheme_width = grapheme_width(grapheme);
        if used + grapheme_width > width - 1 {
            break;
        }
        kept.push(grapheme);
        used += grapheme_width;
    }
    std::iter::once("…").chain(kept.into_iter().rev()).collect()
}

/// Accumulates graphemes into a line, merging neighbours that share a style.
#[derive(Default)]
struct LineBuilder {
    spans: Vec<Span<'static>>,
    width: usize,
}

impl LineBuilder {
    fn with_prefix(prefix: &[Span<'static>]) -> Self {
        Self { spans: prefix.to_vec(), width: 0 }
    }

    fn push(&mut self, text: &str, style: Style, width: usize) {
        self.width += width;
        match self.spans.last_mut() {
            Some(last) if last.style == style => last.content.to_mut().push_str(text),
            _ => self.spans.push(Span::styled(text.to_owned(), style)),
        }
    }

    fn finish(self) -> Line<'static> {
        Line::from(self.spans)
    }
}

/// A run of graphemes that must stay together unless it is wider than a whole line.
struct Word {
    pieces: Vec<(String, Style, usize)>,
    width: usize,
}

enum Token {
    Word(Word),
    Space(String, Style, usize),
    Newline,
}

fn tokenize(spans: &[Span<'static>]) -> Vec<Token> {
    let mut tokens = Vec::new();
    let mut word: Option<Word> = None;
    for span in spans {
        for grapheme in span.content.graphemes(true) {
            if grapheme == "\n" || grapheme == "\r\n" {
                tokens.extend(word.take().map(Token::Word));
                tokens.push(Token::Newline);
                continue;
            }
            let width = grapheme_width(grapheme);
            if grapheme.chars().all(char::is_whitespace) {
                tokens.extend(word.take().map(Token::Word));
                // Non-standard whitespace is normalised to cells of plain spaces.
                let cells = width.max(usize::from(grapheme == " "));
                if cells > 0 {
                    tokens.push(Token::Space(" ".repeat(cells), span.style, cells));
                }
                continue;
            }
            let entry = word.get_or_insert_with(|| Word { pieces: Vec::new(), width: 0 });
            entry.width += width;
            match entry.pieces.last_mut() {
                // Zero-width graphemes can never start a line: glue them to their neighbour.
                Some(last) if last.1 == span.style && width == 0 => last.0.push_str(grapheme),
                _ => entry.pieces.push((grapheme.to_owned(), span.style, width)),
            }
        }
    }
    tokens.extend(word.map(Token::Word));
    tokens
}

/// Word-wraps styled spans to `width` cells.
///
/// `first_prefix` starts the first line and `rest_prefix` every continuation line (list
/// markers, quote bars); the two must have equal display width. Whitespace at a soft wrap is
/// dropped, indentation at the start of a logical line is kept, and words wider than a line
/// are broken between graphemes. Always returns at least one line and never loops forever,
/// even at width zero.
#[must_use]
pub(crate) fn wrap_spans(
    spans: &[Span<'static>],
    width: usize,
    first_prefix: &[Span<'static>],
    rest_prefix: &[Span<'static>],
) -> Vec<Line<'static>> {
    let prefix_width: usize = first_prefix.iter().map(|span| display_width(&span.content)).sum();
    let width = width.saturating_sub(prefix_width).max(1);
    let mut lines = Vec::new();
    let mut line = LineBuilder::with_prefix(first_prefix);
    // True until a word is placed on the current logical line (keeps leading indentation).
    let mut at_logical_start = true;
    let mut pending_space: Vec<(String, Style, usize)> = Vec::new();

    for token in tokenize(spans) {
        match token {
            Token::Newline => {
                lines.push(
                    std::mem::replace(&mut line, LineBuilder::with_prefix(rest_prefix)).finish(),
                );
                pending_space.clear();
                at_logical_start = true;
            }
            Token::Space(text, style, cells) => {
                if at_logical_start {
                    if line.width + cells <= width {
                        line.push(&text, style, cells);
                    }
                } else {
                    pending_space.push((text, style, cells));
                }
            }
            Token::Word(word) => {
                let space_width: usize = pending_space.iter().map(|space| space.2).sum();
                if line.width > 0 && line.width + space_width + word.width > width {
                    lines.push(
                        std::mem::replace(&mut line, LineBuilder::with_prefix(rest_prefix))
                            .finish(),
                    );
                    pending_space.clear();
                } else {
                    for (text, style, cells) in pending_space.drain(..) {
                        line.push(&text, style, cells);
                    }
                }
                for (text, style, cells) in word.pieces {
                    if line.width > 0 && line.width + cells > width {
                        lines.push(
                            std::mem::replace(&mut line, LineBuilder::with_prefix(rest_prefix))
                                .finish(),
                        );
                    }
                    line.push(&text, style, cells);
                }
                at_logical_start = false;
            }
        }
    }
    lines.push(line.finish());
    lines
}

/// Breaks spans at exact cell boundaries without regard for words, preserving all
/// whitespace. Used for code, diffs, and tool output where columns matter.
#[must_use]
pub(crate) fn hard_wrap(spans: &[Span<'static>], width: usize) -> Vec<Vec<Span<'static>>> {
    let width = width.max(1);
    let mut lines = Vec::new();
    let mut line = LineBuilder::default();
    for span in spans {
        for grapheme in span.content.graphemes(true) {
            let cells = grapheme_width(grapheme);
            if line.width > 0 && line.width + cells > width {
                lines.push(std::mem::take(&mut line).spans);
            }
            line.push(grapheme, span.style, cells);
        }
    }
    lines.push(line.spans);
    lines
}

/// Display width of a line of spans.
#[must_use]
pub(crate) fn spans_width(spans: &[Span<'_>]) -> usize {
    spans.iter().map(|span| display_width(&span.content)).sum()
}

/// Pads a line with `style`d spaces up to `width` cells (for full-width backgrounds).
pub(crate) fn pad_to_width(spans: &mut Vec<Span<'static>>, width: usize, style: Style) {
    let used = spans_width(spans);
    if used < width {
        spans.push(Span::styled(" ".repeat(width - used), style));
    }
}

/// Plain text of a rendered line, for tests and clipboard export.
#[must_use]
pub(crate) fn line_text(line: &Line<'_>) -> String {
    line.spans.iter().map(|span| span.content.as_ref()).collect()
}

#[cfg(test)]
mod tests {
    use ratatui::style::Modifier;

    use super::*;

    fn plain(text: &str) -> Vec<Span<'static>> {
        vec![Span::raw(text.to_owned())]
    }

    fn wrapped(text: &str, width: usize) -> Vec<String> {
        wrap_spans(&plain(text), width, &[], &[]).iter().map(line_text).collect()
    }

    #[test]
    fn wraps_at_word_boundaries_and_drops_soft_wrap_whitespace() {
        assert_eq!(wrapped("the quick brown fox", 10), ["the quick", "brown fox"]);
        assert_eq!(wrapped("a  b", 10), ["a  b"]);
        assert_eq!(wrapped("", 10), [""]);
    }

    #[test]
    fn keeps_indentation_and_explicit_newlines() {
        assert_eq!(wrapped("  indented\n\nnext", 20), ["  indented", "", "next"]);
    }

    #[test]
    fn breaks_overlong_words_between_graphemes() {
        assert_eq!(wrapped("abcdefghij", 4), ["abcd", "efgh", "ij"]);
        assert_eq!(wrapped("ab abcdefgh", 4), ["ab", "abcd", "efgh"]);
    }

    #[test]
    fn wide_and_combining_characters_wrap_by_display_width() {
        // Each CJK character occupies two cells.
        assert_eq!(wrapped("界界界", 4), ["界界", "界"]);
        // A combining acute accent has zero width and stays attached to its base letter.
        let lines = wrapped("e\u{301}e\u{301}e\u{301}", 2);
        assert_eq!(lines, ["e\u{301}e\u{301}", "e\u{301}"]);
        // A ZWJ family emoji is a single grapheme and is never split.
        let family = "👨\u{200d}👩\u{200d}👧";
        for line in wrapped(&format!("{family}{family}"), 2) {
            assert!(line.is_empty() || line == family, "{line:?}");
        }
    }

    #[test]
    fn every_line_fits_the_width_when_graphemes_can() {
        let text = "Lorem ipsum 界界 dolor sit amet, consectetur adipiscing elit 😀 sed do";
        for width in 2..30 {
            for line in wrapped(text, width) {
                assert!(display_width(&line) <= width, "{width}: {line:?}");
            }
        }
    }

    #[test]
    fn degenerate_widths_terminate() {
        assert_eq!(wrapped("ab", 0), ["a", "b"]);
        assert_eq!(wrapped("界", 1), ["界"]);
        assert_eq!(hard_wrap(&plain("界a"), 0).len(), 2);
    }

    #[test]
    fn prefixes_reduce_width_and_styles_are_preserved() {
        let bold = Style::new().add_modifier(Modifier::BOLD);
        let spans = vec![Span::raw("plain "), Span::styled("bold words here", bold)];
        let lines = wrap_spans(&spans, 12, &[Span::raw("- ")], &[Span::raw("  ")]);
        let text: Vec<String> = lines.iter().map(line_text).collect();
        assert_eq!(text, ["- plain bold", "  words here"]);
        assert_eq!(lines[1].spans[1].style, bold);
    }

    #[test]
    fn hard_wrap_preserves_every_cell() {
        let lines = hard_wrap(&plain("  let x = 1;  "), 5);
        let joined: String =
            lines.iter().flat_map(|line| line.iter().map(|span| span.content.as_ref())).collect();
        assert_eq!(joined, "  let x = 1;  ");
        assert!(lines.iter().all(|line| spans_width(line) <= 5));
    }

    #[test]
    fn sanitize_expands_tabs_and_strips_escape_sequences() {
        assert_eq!(sanitize("a\tb\r\n\u{1b}[31mred"), "a    b\n[31mred");
        assert!(matches!(sanitize("clean\ntext"), Cow::Borrowed(_)));
    }

    #[test]
    fn truncation_respects_width_and_marks_elision() {
        assert_eq!(truncate("hello", 5), "hello");
        assert_eq!(truncate("hello world", 6), "hello…");
        assert_eq!(truncate("界界界", 4), "界…");
        assert_eq!(truncate("abc", 0), "");
        assert_eq!(truncate_start("src/deep/path/file.rs", 8), "…file.rs");
        assert_eq!(truncate_start("abc", 0), "");
    }

    #[test]
    fn padding_fills_to_the_requested_width() {
        let mut spans = plain("ab");
        pad_to_width(&mut spans, 5, Style::new());
        assert_eq!(spans_width(&spans), 5);
        pad_to_width(&mut spans, 3, Style::new());
        assert_eq!(spans_width(&spans), 5);
    }
}
