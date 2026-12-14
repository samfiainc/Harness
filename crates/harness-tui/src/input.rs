//! The multi-line prompt editor: a pure text buffer with Emacs-style editing.

use std::ops::Range;

use unicode_segmentation::UnicodeSegmentation;

use crate::text::display_width;

/// Upper bound on the prompt buffer; larger pastes are truncated.
pub const MAX_INPUT_BYTES: usize = 256 * 1024;

/// A multi-line text buffer with a cursor, a kill buffer, and grapheme-aware movement.
///
/// The cursor is a byte offset that always lies on a grapheme boundary.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct InputState {
    value: String,
    cursor: usize,
    kill_buffer: String,
    /// The display column vertical movement tries to return to.
    preferred_column: Option<usize>,
}

impl InputState {
    #[must_use]
    pub fn value(&self) -> &str {
        &self.value
    }

    #[must_use]
    pub const fn cursor(&self) -> usize {
        self.cursor
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.value.is_empty()
    }

    #[must_use]
    pub fn line_count(&self) -> usize {
        self.value.split('\n').count()
    }

    /// Zero-based logical line of the cursor and its display column within that line.
    #[must_use]
    pub fn cursor_position(&self) -> (usize, usize) {
        let before = &self.value[..self.cursor];
        let line = before.matches('\n').count();
        (line, display_width(&before[self.line_start()..]))
    }

    /// Inserts one character. Returns `false` if the buffer is full.
    pub fn insert(&mut self, character: char) -> bool {
        let mut buffer = [0; 4];
        self.insert_str(character.encode_utf8(&mut buffer))
    }

    /// Inserts text at the cursor, normalising line endings, expanding tabs, and dropping
    /// other control characters and invisible format characters (bidi overrides,
    /// zero-width spaces). Returns `false` if the text had to be truncated to keep
    /// the buffer within [`MAX_INPUT_BYTES`].
    pub fn insert_str(&mut self, text: &str) -> bool {
        self.preferred_column = None;
        let mut clean = String::with_capacity(text.len());
        let mut characters = text.chars().peekable();
        while let Some(character) = characters.next() {
            match character {
                '\r' => {
                    if characters.peek() == Some(&'\n') {
                        characters.next();
                    }
                    clean.push('\n');
                }
                '\n' => clean.push('\n'),
                '\t' => clean.push_str("    "),
                // Invisible characters would make the prompt differ from what is shown.
                other if other.is_control() || crate::text::is_deceptive_format(other) => {}
                other => clean.push(other),
            }
        }
        let room = MAX_INPUT_BYTES.saturating_sub(self.value.len());
        let complete = clean.len() <= room;
        if !complete {
            let mut end = room;
            while !clean.is_char_boundary(end) {
                end -= 1;
            }
            clean.truncate(end);
        }
        self.value.insert_str(self.cursor, &clean);
        self.cursor += clean.len();
        complete
    }

    /// Replaces a byte range (on character boundaries) and leaves the cursor after it.
    pub fn replace_range(&mut self, range: Range<usize>, replacement: &str) {
        if range.start > range.end
            || range.end > self.value.len()
            || !self.value.is_char_boundary(range.start)
            || !self.value.is_char_boundary(range.end)
        {
            return;
        }
        self.value.replace_range(range.clone(), "");
        self.cursor = range.start;
        self.insert_str(replacement);
    }

    pub fn set(&mut self, text: &str) {
        self.value.clear();
        self.cursor = 0;
        self.insert_str(text);
    }

    pub fn clear(&mut self) {
        self.value.clear();
        self.cursor = 0;
        self.preferred_column = None;
    }

    /// Removes and returns the whole buffer.
    pub fn take(&mut self) -> String {
        self.cursor = 0;
        self.preferred_column = None;
        std::mem::take(&mut self.value)
    }

    fn previous_boundary(&self) -> usize {
        self.value[..self.cursor].grapheme_indices(true).next_back().map_or(0, |(index, _)| index)
    }

    fn next_boundary(&self) -> usize {
        self.value[self.cursor..]
            .graphemes(true)
            .next()
            .map_or(self.value.len(), |grapheme| self.cursor + grapheme.len())
    }

    fn line_start(&self) -> usize {
        self.value[..self.cursor].rfind('\n').map_or(0, |index| index + 1)
    }

    fn line_end(&self) -> usize {
        self.value[self.cursor..].find('\n').map_or(self.value.len(), |index| self.cursor + index)
    }

    fn delete_range(&mut self, range: Range<usize>, kill: bool) {
        if range.is_empty() {
            return;
        }
        let removed: String = self.value.drain(range.clone()).collect();
        if kill {
            self.kill_buffer = removed;
        }
        self.cursor = range.start;
        self.preferred_column = None;
    }

    pub fn backspace(&mut self) {
        self.delete_range(self.previous_boundary()..self.cursor, false);
    }

    pub fn delete(&mut self) {
        self.delete_range(self.cursor..self.next_boundary(), false);
    }

    pub fn left(&mut self) {
        self.cursor = self.previous_boundary();
        self.preferred_column = None;
    }

    pub fn right(&mut self) {
        self.cursor = self.next_boundary();
        self.preferred_column = None;
    }

    /// Moves to the start of the current line.
    pub fn home(&mut self) {
        self.cursor = self.line_start();
        self.preferred_column = None;
    }

    /// Moves to the end of the current line.
    pub fn end(&mut self) {
        self.cursor = self.line_end();
        self.preferred_column = None;
    }

    pub fn buffer_start(&mut self) {
        self.cursor = 0;
        self.preferred_column = None;
    }

    pub fn buffer_end(&mut self) {
        self.cursor = self.value.len();
        self.preferred_column = None;
    }

    fn word_start_before(&self, is_word: impl Fn(char) -> bool) -> usize {
        let mut position = self.cursor;
        let mut seen_word = false;
        for (index, character) in self.value[..self.cursor].char_indices().rev() {
            if is_word(character) {
                seen_word = true;
            } else if seen_word {
                break;
            }
            position = index;
        }
        position
    }

    fn word_end_after(&self, is_word: impl Fn(char) -> bool) -> usize {
        let mut seen_word = false;
        for (index, character) in self.value[self.cursor..].char_indices() {
            if is_word(character) {
                seen_word = true;
            } else if seen_word {
                return self.cursor + index;
            }
        }
        self.value.len()
    }

    pub fn word_left(&mut self) {
        self.cursor = self.word_start_before(is_word_character);
        self.preferred_column = None;
    }

    pub fn word_right(&mut self) {
        self.cursor = self.word_end_after(is_word_character);
        self.preferred_column = None;
    }

    /// Moves up one line, keeping the column. Returns `false` on the first line.
    pub fn up(&mut self) -> bool {
        let start = self.line_start();
        if start == 0 {
            return false;
        }
        let column = self.vertical_column(start);
        let previous_end = start - 1;
        let previous_start = self.value[..previous_end].rfind('\n').map_or(0, |index| index + 1);
        self.cursor =
            previous_start + offset_at_column(&self.value[previous_start..previous_end], column);
        true
    }

    /// Moves down one line, keeping the column. Returns `false` on the last line.
    pub fn down(&mut self) -> bool {
        let end = self.line_end();
        if end == self.value.len() {
            return false;
        }
        let column = self.vertical_column(self.line_start());
        let next_start = end + 1;
        let next_end = self.value[next_start..]
            .find('\n')
            .map_or(self.value.len(), |index| next_start + index);
        self.cursor = next_start + offset_at_column(&self.value[next_start..next_end], column);
        true
    }

    fn vertical_column(&mut self, line_start: usize) -> usize {
        let column = self
            .preferred_column
            .unwrap_or_else(|| display_width(&self.value[line_start..self.cursor]));
        self.preferred_column = Some(column);
        column
    }

    /// Kills to the end of the line, or the line break itself when already there.
    pub fn kill_to_line_end(&mut self) {
        let end = self.line_end();
        let end = if end == self.cursor { self.next_boundary() } else { end };
        self.delete_range(self.cursor..end, true);
    }

    pub fn kill_to_line_start(&mut self) {
        self.delete_range(self.line_start()..self.cursor, true);
    }

    /// Kills the whitespace-delimited word before the cursor (Ctrl+W).
    pub fn kill_word_back(&mut self) {
        self.delete_range(
            self.word_start_before(|character| !character.is_whitespace())..self.cursor,
            true,
        );
    }

    /// Kills back to the previous word boundary (Alt+Backspace).
    pub fn kill_subword_back(&mut self) {
        self.delete_range(self.word_start_before(is_word_character)..self.cursor, true);
    }

    /// Kills forward to the end of the next word (Alt+D).
    pub fn kill_word_forward(&mut self) {
        self.delete_range(self.cursor..self.word_end_after(is_word_character), true);
    }

    /// Re-inserts the most recently killed text (Ctrl+Y).
    pub fn yank(&mut self) {
        let text = self.kill_buffer.clone();
        self.insert_str(&text);
    }
}

fn is_word_character(character: char) -> bool {
    character.is_alphanumeric() || character == '_'
}

/// Byte offset in `line` of the grapheme boundary closest to (not past) `column`.
fn offset_at_column(line: &str, column: usize) -> usize {
    let mut width = 0;
    for (index, grapheme) in line.grapheme_indices(true) {
        let next = width + display_width(grapheme);
        if next > column {
            return index;
        }
        width = next;
    }
    line.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input(text: &str) -> InputState {
        let mut input = InputState::default();
        input.insert_str(text);
        input
    }

    #[test]
    fn editing_respects_grapheme_boundaries() {
        let mut input = input("a界e\u{301}👨\u{200d}👩\u{200d}👧b");
        input.left();
        input.backspace();
        assert_eq!(input.value(), "a界e\u{301}b", "a ZWJ family is one grapheme");
        input.backspace();
        assert_eq!(input.value(), "a界b", "a combining mark is deleted with its base");
        input.left();
        input.delete();
        assert_eq!(input.value(), "ab");
        assert_eq!(input.cursor(), 1);
        input.buffer_start();
        input.left();
        input.backspace();
        input.buffer_end();
        input.right();
        input.delete();
        assert_eq!(input.value(), "ab");
    }

    #[test]
    fn insertion_normalises_line_endings_tabs_and_control_characters() {
        let input = input("a\r\nb\rc\td\u{1b}[0m\u{7}");
        assert_eq!(input.value(), "a\nb\nc    d[0m");
        assert_eq!(input.line_count(), 3);
    }

    #[test]
    fn oversized_input_is_truncated_on_a_character_boundary() {
        let mut input = InputState::default();
        assert!(input.insert_str(&"x".repeat(MAX_INPUT_BYTES - 1)));
        assert!(!input.insert_str("界界"));
        assert_eq!(input.value().len(), MAX_INPUT_BYTES - 1);
        assert!(!input.insert('y') || input.value().len() <= MAX_INPUT_BYTES);
        assert!(input.value().len() <= MAX_INPUT_BYTES);
    }

    #[test]
    fn line_and_buffer_movement() {
        let mut input = input("first\nsecond line\nthird");
        input.home();
        assert_eq!(input.cursor_position(), (2, 0));
        input.up();
        input.end();
        assert_eq!(input.cursor_position(), (1, 11));
        input.buffer_start();
        assert_eq!(input.cursor(), 0);
        input.end();
        assert_eq!(input.cursor_position(), (0, 5));
        input.buffer_end();
        assert_eq!(input.cursor(), input.value().len());
    }

    #[test]
    fn vertical_movement_keeps_the_preferred_display_column() {
        let mut input = input("0123456789\n界界\nabcdefgh");
        input.buffer_start();
        for _ in 0..7 {
            input.right();
        }
        assert!(input.down());
        assert_eq!(input.cursor_position(), (1, 4), "clamped to the short line's end");
        assert!(input.down());
        assert_eq!(input.cursor_position(), (2, 7), "returns to the remembered column");
        assert!(!input.down());
        assert!(input.up());
        assert!(input.up());
        assert_eq!(input.cursor_position(), (0, 7));
        assert!(!input.up());
        // A column inside a wide character snaps to the boundary before it.
        input.buffer_start();
        for _ in 0..3 {
            input.right();
        }
        input.down();
        assert_eq!(input.cursor_position(), (1, 2));
    }

    #[test]
    fn word_movement_skips_punctuation() {
        let mut input = input("foo.bar  baz_qux");
        input.word_left();
        assert_eq!(&input.value()[input.cursor()..], "baz_qux");
        input.word_left();
        assert_eq!(&input.value()[input.cursor()..], "bar  baz_qux");
        input.word_left();
        input.word_left();
        assert_eq!(input.cursor(), 0);
        input.word_right();
        assert_eq!(&input.value()[..input.cursor()], "foo");
        input.word_right();
        input.word_right();
        input.word_right();
        assert_eq!(input.cursor(), input.value().len());
    }

    #[test]
    fn kill_and_yank_round_trip() {
        let mut input = input("alpha beta/gamma delta");
        input.kill_word_back();
        assert_eq!(input.value(), "alpha beta/gamma ");
        input.kill_subword_back();
        assert_eq!(input.value(), "alpha beta/");
        input.yank();
        assert_eq!(input.value(), "alpha beta/gamma ");
        input.home();
        input.kill_word_forward();
        assert_eq!(input.value(), " beta/gamma ");
        input.kill_to_line_end();
        assert_eq!(input.value(), "");
        input.yank();
        input.yank();
        assert_eq!(input.value(), " beta/gamma  beta/gamma ");
        input.kill_to_line_start();
        assert!(input.is_empty());
    }

    #[test]
    fn kill_to_line_end_joins_lines_when_at_the_end() {
        let mut input = input("one\ntwo");
        input.buffer_start();
        input.kill_to_line_end();
        assert_eq!(input.value(), "\ntwo");
        input.kill_to_line_end();
        assert_eq!(input.value(), "two");
        input.end();
        input.kill_to_line_end();
        assert_eq!(input.value(), "two");
    }

    #[test]
    fn range_replacement_validates_boundaries() {
        let mut input = input("see @sr and 界");
        input.replace_range(4..7, "@src/main.rs ");
        assert_eq!(input.value(), "see @src/main.rs  and 界");
        assert_eq!(&input.value()[..input.cursor()], "see @src/main.rs ");
        let before = input.clone();
        let length = input.value().len();
        input.replace_range(length - 1..length, "x");
        let (start, end) = (5, 2);
        input.replace_range(start..end, "x");
        input.replace_range(0..length + 9, "x");
        assert_eq!(input, before);
    }

    #[test]
    fn take_set_and_clear_reset_the_cursor() {
        let mut input = input("draft");
        assert_eq!(input.take(), "draft");
        assert_eq!((input.value(), input.cursor()), ("", 0));
        input.set("next\nprompt");
        assert_eq!(input.cursor(), 11);
        input.clear();
        assert!(input.is_empty());
    }
}
