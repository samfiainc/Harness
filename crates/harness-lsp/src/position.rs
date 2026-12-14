//! Position-encoding negotiation and column conversion.
//!
//! LSP positions count *code units* of a negotiated encoding (UTF-16 unless the
//! server agrees to something else). The rest of Harness — and the model — think
//! in Unicode scalar values ("characters"), so every column crossing the wire is
//! converted against the text of the line it refers to.

use lsp_types::PositionEncodingKind;

/// The unit a server counts `Position::character` in.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash)]
pub enum PositionEncoding {
    Utf8,
    /// The protocol default, used whenever a server does not negotiate.
    #[default]
    Utf16,
    Utf32,
}

impl PositionEncoding {
    /// Encodings offered to servers, most preferred first.
    #[must_use]
    pub fn offered() -> Vec<PositionEncodingKind> {
        vec![PositionEncodingKind::UTF8, PositionEncodingKind::UTF32, PositionEncodingKind::UTF16]
    }

    /// Interpret the encoding a server selected; unknown or absent means UTF-16.
    #[must_use]
    pub fn negotiated(kind: Option<&PositionEncodingKind>) -> Self {
        match kind.map(PositionEncodingKind::as_str) {
            Some("utf-8") => Self::Utf8,
            Some("utf-32") => Self::Utf32,
            _ => Self::Utf16,
        }
    }

    fn units(self, character: char) -> usize {
        match self {
            Self::Utf8 => character.len_utf8(),
            Self::Utf16 => character.len_utf16(),
            Self::Utf32 => 1,
        }
    }

    /// Convert a zero-based character index on `line` to wire code units.
    ///
    /// Indexes past the end of the line clamp to the line length.
    #[must_use]
    pub fn to_wire(self, line: &str, character_index: usize) -> u32 {
        let units: usize = line.chars().take(character_index).map(|c| self.units(c)).sum();
        u32::try_from(units).unwrap_or(u32::MAX)
    }

    /// Convert wire code units on `line` to a zero-based character index.
    ///
    /// Offsets inside a multi-unit character round down to that character, and
    /// offsets past the end clamp to the line length, as the specification asks.
    #[must_use]
    pub fn from_wire(self, line: &str, wire_units: u32) -> usize {
        let target = wire_units as usize;
        let mut consumed = 0;
        let mut index = 0;
        for character in line.chars() {
            let next = consumed + self.units(character);
            if next > target {
                break;
            }
            consumed = next;
            index += 1;
        }
        index
    }
}

/// Return line `index` (zero-based) of `text` without its line terminator.
#[must_use]
pub fn line_at(text: &str, index: usize) -> Option<&str> {
    text.split('\n').nth(index).map(|line| line.strip_suffix('\r').unwrap_or(line))
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIXED: &str = "let 名前 = \"😀\"; // é";

    #[test]
    fn negotiates_known_encodings_and_defaults_to_utf16() {
        assert_eq!(
            PositionEncoding::negotiated(Some(&PositionEncodingKind::UTF8)),
            PositionEncoding::Utf8
        );
        assert_eq!(
            PositionEncoding::negotiated(Some(&PositionEncodingKind::UTF32)),
            PositionEncoding::Utf32
        );
        assert_eq!(
            PositionEncoding::negotiated(Some(&PositionEncodingKind::UTF16)),
            PositionEncoding::Utf16
        );
        assert_eq!(PositionEncoding::negotiated(None), PositionEncoding::Utf16);
        let unknown = PositionEncodingKind::new("ebcdic");
        assert_eq!(PositionEncoding::negotiated(Some(&unknown)), PositionEncoding::Utf16);
        assert_eq!(PositionEncoding::offered()[0], PositionEncodingKind::UTF8);
    }

    #[test]
    fn ascii_columns_are_identical_in_every_encoding() {
        for encoding in [PositionEncoding::Utf8, PositionEncoding::Utf16, PositionEncoding::Utf32] {
            assert_eq!(encoding.to_wire("fn main() {}", 3), 3);
            assert_eq!(encoding.from_wire("fn main() {}", 3), 3);
        }
    }

    #[test]
    fn converts_cjk_and_emoji_columns_to_wire_units() {
        // Characters: l e t ␠ 名 前 ␠ = ␠ " 😀 " ; ...
        let after_cjk = 6; // just past 前
        assert_eq!(PositionEncoding::Utf8.to_wire(MIXED, after_cjk), 4 + 3 + 3);
        assert_eq!(PositionEncoding::Utf16.to_wire(MIXED, after_cjk), 6);
        assert_eq!(PositionEncoding::Utf32.to_wire(MIXED, after_cjk), 6);

        let after_emoji = 11; // just past 😀
        assert_eq!(PositionEncoding::Utf8.to_wire(MIXED, after_emoji), 4 + 6 + 4 + 4);
        assert_eq!(PositionEncoding::Utf16.to_wire(MIXED, after_emoji), 12);
        assert_eq!(PositionEncoding::Utf32.to_wire(MIXED, after_emoji), 11);
    }

    #[test]
    fn wire_units_round_trip_for_every_character_boundary() {
        let count = MIXED.chars().count();
        for encoding in [PositionEncoding::Utf8, PositionEncoding::Utf16, PositionEncoding::Utf32] {
            for index in 0..=count {
                let wire = encoding.to_wire(MIXED, index);
                assert_eq!(encoding.from_wire(MIXED, wire), index, "{encoding:?} at {index}");
            }
        }
    }

    #[test]
    fn offsets_inside_a_character_round_down_and_overruns_clamp() {
        let line = "a😀b";
        // UTF-16: a=1, 😀=2 units. Offset 2 is in the middle of the surrogate pair.
        assert_eq!(PositionEncoding::Utf16.from_wire(line, 2), 1);
        assert_eq!(PositionEncoding::Utf16.from_wire(line, 3), 2);
        // UTF-8: 😀 is 4 bytes; offsets 2..=4 are inside it.
        assert_eq!(PositionEncoding::Utf8.from_wire(line, 4), 1);
        assert_eq!(PositionEncoding::Utf8.from_wire(line, 5), 2);
        assert_eq!(PositionEncoding::Utf16.from_wire(line, 99), 3);
        assert_eq!(PositionEncoding::Utf16.to_wire(line, 99), 4);
        assert_eq!(PositionEncoding::Utf8.to_wire("", 5), 0);
    }

    #[test]
    fn line_lookup_strips_terminators() {
        let text = "one\r\ntwo\nthree";
        assert_eq!(line_at(text, 0), Some("one"));
        assert_eq!(line_at(text, 1), Some("two"));
        assert_eq!(line_at(text, 2), Some("three"));
        assert_eq!(line_at(text, 3), None);
        assert_eq!(line_at("", 0), Some(""));
    }
}
