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

/// Whether a character is invisible formatting that can make text read differently
/// from what it is: bidirectional overrides and isolates (the "Trojan Source" trick),
/// zero-width spaces and joiners with no visible effect, and the soft hyphen. The
/// zero-width joiner and non-joiner are kept: emoji sequences and several scripts need
/// them, and they cannot reorder text.
pub(crate) const fn is_deceptive_format(character: char) -> bool {
    matches!(
        character,
        '\u{00ad}'
            | '\u{061c}'
            | '\u{180e}'
            | '\u{200b}'
            | '\u{200e}'
            | '\u{200f}'
            | '\u{202a}'..='\u{202e}'
            | '\u{2060}'..='\u{2064}'
            | '\u{2066}'..='\u{2069}'
            | '\u{feff}'
            | '\u{fff9}'..='\u{fffb}'
    )
}

/// Consumes the rest of an escape sequence whose introducer (`ESC` or a C1 control) has
/// just been read, so that none of it reaches the screen.
fn skip_escape_sequence(introducer: char, characters: &mut std::iter::Peekable<std::str::Chars>) {
    // What kind of sequence follows: control (CSI), string (OSC, DCS, APC, PM, SOS), or
    // a short escape.
    let kind = match introducer {
        '\u{1b}' => match characters.peek().copied() {
            Some(next @ ('[' | ']' | 'P' | '_' | '^' | 'X')) => {
                characters.next();
                next
            }
            _ => 'e',
        },
        '\u{9b}' => '[',
        '\u{9d}' | '\u{90}' | '\u{9f}' | '\u{9e}' | '\u{98}' => ']',
        _ => return,
    };
    match kind {
        // CSI: parameter bytes, intermediate bytes, one final byte.
        '[' => {
            while characters.next_if(|next| matches!(next, '\u{30}'..='\u{3f}')).is_some() {}
            while characters.next_if(|next| matches!(next, '\u{20}'..='\u{2f}')).is_some() {}
            characters.next_if(|next| matches!(next, '\u{40}'..='\u{7e}'));
        }
        // A short escape: intermediate bytes and one final byte.
        'e' => {
            while characters.next_if(|next| matches!(next, '\u{20}'..='\u{2f}')).is_some() {}
            characters.next_if(|next| matches!(next, '\u{30}'..='\u{7e}'));
        }
        // A string sequence runs to BEL or ST. An unterminated one must not swallow
        // the rest of the output, so it also ends at the end of the line.
        _ => {
            while let Some(next) = characters.peek().copied() {
                match next {
                    '\n' => break,
                    '\u{7}' | '\u{9c}' => {
                        characters.next();
                        break;
                    }
                    '\u{1b}' => {
                        characters.next();
                        characters.next_if_eq(&'\\');
                        break;
                    }
                    _ => {
                        characters.next();
                    }
                }
            }
        }
    }
}

/// Makes untrusted model and tool output safe and honest to display.
///
/// * Escape sequences (CSI such as colours and cursor movement, OSC such as titles and
///   hyperlinks, and the rest) are removed whole, so the terminal never interprets
///   them and no residue like `[31m` is left behind.
/// * Every other control character is removed; tabs become spaces, carriage returns
///   are dropped, newlines (and Unicode line separators) are kept as `\n`.
/// * Bidirectional controls and invisible format characters are removed, so text
///   cannot be displayed in a different order from the one it is stored in.
#[must_use]
pub(crate) fn sanitize(text: &str) -> Cow<'_, str> {
    let unsafe_character = |character: char| {
        (character != '\n' && character.is_control())
            || is_deceptive_format(character)
            || matches!(character, '\u{2028}' | '\u{2029}')
    };
    if !text.chars().any(unsafe_character) {
        return Cow::Borrowed(text);
    }
    let mut clean = String::with_capacity(text.len());
    let mut characters = text.chars().peekable();
    while let Some(character) = characters.next() {
        match character {
            '\n' | '\u{2028}' | '\u{2029}' => clean.push('\n'),
            '\t' => clean.push_str(TAB),
            '\u{1b}' | '\u{80}'..='\u{9f}' => skip_escape_sequence(character, &mut characters),
            other if other.is_control() || is_deceptive_format(other) => {}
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

/// Splits `text` after the longest prefix that fits in `max_cells` cells, on a grapheme
/// boundary. The cost depends on `max_cells`, not on the length of `text`, so clipping a
/// megabyte-long line before wrapping it is cheap.
#[must_use]
pub(crate) fn split_at_cells(text: &str, max_cells: usize) -> (&str, &str) {
    // A cell is at least one byte wide, so anything this short fits whole.
    if text.len() <= max_cells {
        return (text, "");
    }
    let mut used = 0;
    for (offset, grapheme) in text.grapheme_indices(true) {
        used += grapheme_width(grapheme);
        if used > max_cells {
            return text.split_at(offset);
        }
    }
    (text, "")
}

/// Clips one logical line to `max_cells` cells, replacing what does not fit with a note
/// saying how much was left out; the note counts against the budget. `beyond` is the
/// number of further characters the caller already left out after `line`. Lines that
/// fit (with nothing beyond) are returned as they are. Used for tool output and diffs,
/// where one line can be megabytes of minified data that nobody wants wrapped over
/// thousands of rows.
#[must_use]
pub(crate) fn clip_line(line: &str, max_cells: usize, beyond: usize) -> (&str, Option<String>) {
    let (kept, rest) = split_at_cells(line, max_cells);
    if rest.is_empty() && beyond == 0 {
        return (line, None);
    }
    let note = |hidden: usize| format!(" … +{hidden} more characters on this line");
    // Make room for the note itself (sized for the largest count it could show), then
    // count what it replaces.
    let reserve = display_width(&note(line.len() + beyond));
    let (kept, _) = split_at_cells(kept, max_cells.saturating_sub(reserve));
    let hidden = line[kept.len()..].chars().count() + beyond;
    (kept, Some(note(hidden)))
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

/// Plain text of a rendered line.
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
        assert_eq!(sanitize("a\tb\r\n\u{1b}[31mred"), "a    b\nred");
        assert!(matches!(sanitize("clean\ntext"), Cow::Borrowed(_)));
        assert!(matches!(sanitize("emoji 👨\u{200d}👩\u{200d}👧 and e\u{301}"), Cow::Borrowed(_)));
    }

    #[test]
    fn whole_escape_sequences_are_removed_not_just_their_first_byte() {
        for (input, expected) in [
            // Colours, cursor movement, erase, private modes, with intermediates.
            ("\u{1b}[1;31mred\u{1b}[0m", "red"),
            ("a\u{1b}[2Jb\u{1b}[10;20Hc\u{1b}[?25ld\u{1b}[?1049he", "abcde"),
            ("x\u{1b}[0 qy", "xy"),
            // OSC: window title, hyperlink, clipboard write; BEL- and ST-terminated.
            ("\u{1b}]0;evil title\u{7}shown", "shown"),
            ("\u{1b}]8;;https://x.test\u{1b}\\link\u{1b}]8;;\u{1b}\\ after", "link after"),
            ("\u{1b}]52;c;ZXZpbA==\u{7}done", "done"),
            // DCS, APC, PM, SOS strings.
            ("\u{1b}Pq#0;2;0;0;0#0~~\u{1b}\\ok", "ok"),
            ("\u{1b}_Gf=100;payload\u{1b}\\ok", "ok"),
            ("\u{1b}^private\u{1b}\\ok \u{1b}Xsos\u{9c}ok", "ok ok"),
            // Short escapes: charset selection, save/restore cursor, reset, keypad.
            ("\u{1b}(Ba\u{1b}7b\u{1b}8c\u{1b}cd\u{1b}=e", "abcde"),
            // C1 forms of CSI and OSC, and stray C1 controls.
            ("\u{9b}31mred\u{9b}0m", "red"),
            ("\u{9d}0;title\u{9c}shown \u{85}\u{8d}x", "shown x"),
            // Other C0 controls: backspace, bell, form feed, NUL, DEL.
            ("a\u{8}b\u{7}c\u{c}d\u{0}e\u{7f}f", "abcdef"),
        ] {
            assert_eq!(sanitize(input), expected, "{input:?}");
        }
    }

    #[test]
    fn malformed_and_unterminated_sequences_cannot_swallow_later_output() {
        // An escape at the very end, or followed by something that is not a sequence.
        assert_eq!(sanitize("end\u{1b}"), "end");
        assert_eq!(sanitize("end\u{1b}["), "end");
        assert_eq!(sanitize("\u{1b}\nnext"), "\nnext");
        assert_eq!(sanitize("\u{1b}[31\nnext line"), "\nnext line", "CSI cut by a newline");
        assert_eq!(sanitize("\u{1b}[\u{1b}[31mred"), "red", "an introducer inside a sequence");
        // An unterminated string sequence ends with its line.
        assert_eq!(sanitize("\u{1b}]0;never closed\nvisible"), "\nvisible");
        assert_eq!(sanitize("\u{1b}Pnever closed"), "");
        // Non-ASCII right after an introducer is text, not part of the sequence.
        assert_eq!(sanitize("\u{1b}界\u{1b}[界"), "界界");
        // Whatever the input, no escape or control byte survives.
        let hostile: String =
            (0u32..0x2100).filter_map(char::from_u32).chain("\u{1b}[5m\u{1b}]x".chars()).collect();
        for chunk in [hostile.as_str(), &hostile.repeat(3)] {
            let clean = sanitize(chunk);
            assert!(
                clean.chars().all(|character| character == '\n' || !character.is_control()),
                "a control character survived"
            );
        }
    }

    #[test]
    fn bidi_overrides_and_invisible_characters_are_removed() {
        // "Trojan Source": the stored order must be the displayed order.
        let spoofed = "access = \u{202e}\u{2066}// admin only\u{2069}\u{2066}user";
        assert_eq!(sanitize(spoofed), "access = // admin onlyuser");
        assert_eq!(sanitize("a\u{200e}b\u{200f}c\u{061c}d\u{202a}e\u{202c}f"), "abcdef");
        // Zero-width and invisible characters that hide text or split words.
        assert_eq!(sanitize("pass\u{200b}word\u{feff}\u{2060}\u{00ad}!"), "password!");
        // Line and paragraph separators become ordinary line breaks.
        assert_eq!(sanitize("one\u{2028}two\u{2029}three"), "one\ntwo\nthree");
        // Joiners that scripts and emoji need are kept, and widths still add up.
        let family = "👨\u{200d}👩\u{200d}👧";
        assert_eq!(sanitize(family), family);
        assert_eq!(sanitize("क\u{94d}\u{200d}ष"), "क\u{94d}\u{200d}ष");
        assert_eq!(display_width(&sanitize("a\u{200b}b\u{202e}c")), 3);
        // Right-to-left text itself is untouched: only the overrides go.
        assert_eq!(sanitize("שלום \u{202b}עולם"), "שלום עולם");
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
    fn splitting_at_cells_respects_graphemes_and_wide_characters() {
        assert_eq!(split_at_cells("hello", 10), ("hello", ""));
        assert_eq!(split_at_cells("hello", 3), ("hel", "lo"));
        assert_eq!(split_at_cells("界界界", 4), ("界界", "界"));
        assert_eq!(split_at_cells("界界界", 3), ("界", "界界"), "half a wide character never fits");
        assert_eq!(split_at_cells("e\u{301}e\u{301}", 1), ("e\u{301}", "e\u{301}"));
        assert_eq!(split_at_cells("abc", 0), ("", "abc"));
        assert_eq!(split_at_cells("", 0), ("", ""));
        let family = "👨\u{200d}👩\u{200d}👧";
        assert_eq!(split_at_cells(&format!("{family}{family}"), 2).0, family);
    }

    #[test]
    fn clipping_keeps_short_lines_and_summarises_the_rest_of_long_ones() {
        assert_eq!(clip_line("short", 20, 0), ("short", None));
        let full = "x".repeat(20);
        assert_eq!(clip_line(&full, 20, 0), (full.as_str(), None), "exactly full is not clipped");

        let long = "y".repeat(1_000);
        let (line, note) = clip_line(&long, 120, 0);
        let note = note.unwrap();
        let used = display_width(line) + display_width(&note);
        assert!((116..=120).contains(&used), "kept text and note fill the budget: {used}");
        assert_eq!(note, format!(" … +{} more characters on this line", 1_000 - line.len()));

        // Characters the caller already dropped are counted, and always leave a note.
        let (line, note) = clip_line(&long, 120, 5_000_000);
        let note = note.unwrap();
        assert!(display_width(line) + display_width(&note) <= 120);
        assert_eq!(note, format!(" … +{} more characters on this line", 5_001_000 - line.len()));
        assert_eq!(
            clip_line("fits", 120, 7),
            ("fits", Some(" … +7 more characters on this line".to_owned()))
        );

        // Wide text, and a budget too small to hold even the note.
        let wide = "界".repeat(500);
        let (line, note) = clip_line(&wide, 60, 0);
        assert!(display_width(line) + display_width(&note.unwrap()) <= 60);
        assert_eq!(
            clip_line(&long, 4, 0),
            ("", Some(" … +1000 more characters on this line".to_owned()))
        );
        assert_eq!(clip_line(&long, 0, 0).0, "");
    }

    #[test]
    fn clipping_a_megabyte_line_does_not_scan_it_grapheme_by_grapheme() {
        // Guards the cost, not just the result: a megabyte of combining marks is the
        // slowest thing to segment, and clipping must not segment all of it.
        let line = format!("{}{}", "start ".repeat(20), "e\u{301}".repeat(400_000));
        let started = std::time::Instant::now();
        for _ in 0..200 {
            let (kept, note) = clip_line(&line, 300, 0);
            assert!(display_width(kept) <= 300 && note.is_some());
        }
        assert!(
            started.elapsed() < std::time::Duration::from_secs(10),
            "200 clips of a 1.2 MB line took {:?}",
            started.elapsed()
        );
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
