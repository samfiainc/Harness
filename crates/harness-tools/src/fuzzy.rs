//! Tolerant text matching shared by the editing tools.
//!
//! Models reproduce file text imperfectly: line endings change, trailing whitespace disappears,
//! and typographic quotes become ASCII. This module provides the building blocks that let
//! `edit_file`, `multi_edit` and `apply_patch` recover from those slips *safely* (a normalised
//! view of the text that maps every match back to exact original byte offsets) and, when no safe
//! match exists, explain the failure by locating the closest region of the file.

// Consumers land in the following commits.
#![allow(dead_code)]

use std::{borrow::Cow, collections::HashMap, ops::Range, path::Path};

use ignore::WalkBuilder;

use crate::{ToolError, Workspace, truncate::truncate_line};

/// Lines longer than this are compared by prefix only when scoring similarity.
const MAX_SIMILARITY_CHARS: usize = 240;
/// Haystacks larger than this are not scanned for a closest region.
const MAX_REGION_HAYSTACK_LINES: usize = 100_000;
/// Needles longer than this are scored by their first lines only.
const MAX_REGION_NEEDLE_LINES: usize = 400;
/// Regions scoring below this are too dissimilar to be a useful hint.
const MIN_REGION_SCORE: f32 = 0.35;
/// Upper bound on directory entries inspected when suggesting similarly named files.
const MAX_SUGGESTION_ENTRIES: usize = 20_000;
/// Longest line shown in a failure excerpt.
const MAX_EXCERPT_CHARS: usize = 200;

/// Which normalisations a [`Normalized`] view applies. Line endings are always unified.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct NormalizeOptions {
    /// Drop spaces and tabs that precede a line break or the end of the text.
    pub trailing_whitespace: bool,
    /// Map typographic quotes, dashes and spaces to their ASCII equivalents.
    pub punctuation: bool,
}

/// A normalised copy of some text that remembers where every byte came from.
#[derive(Debug)]
pub(crate) struct Normalized {
    text: String,
    /// `origins[i]` is the original byte offset that produced normalised byte `i`; the final
    /// entry is the original length.
    origins: Vec<usize>,
}

impl Normalized {
    pub(crate) fn new(input: &str, options: NormalizeOptions) -> Self {
        let mut text = String::with_capacity(input.len());
        let mut origins = Vec::with_capacity(input.len() + 1);
        let mut line_start = 0;
        for line in input.split_inclusive('\n') {
            let (body, terminator) = match line.strip_suffix('\n') {
                Some(body) => match body.strip_suffix('\r') {
                    Some(body) => (body, 2),
                    None => (body, 1),
                },
                None => (line, 0),
            };
            let kept =
                if options.trailing_whitespace { body.trim_end_matches([' ', '\t']) } else { body };
            for (offset, character) in kept.char_indices() {
                let origin = line_start + offset;
                match options.punctuation.then(|| ascii_punctuation(character)).flatten() {
                    Some(replacement) => {
                        text.push(replacement);
                        origins.push(origin);
                    }
                    None => {
                        text.push(character);
                        origins.extend((0..character.len_utf8()).map(|byte| origin + byte));
                    }
                }
            }
            if terminator > 0 {
                // The line break maps to the start of the original terminator so that a match
                // ending before it swallows dropped trailing whitespace but keeps the `\r\n`.
                text.push('\n');
                origins.push(line_start + body.len());
            }
            line_start += line.len();
        }
        origins.push(input.len());
        Self { text, origins }
    }

    pub(crate) fn text(&self) -> &str {
        &self.text
    }

    /// Byte ranges in the *original* text of every non-overlapping occurrence of `needle`,
    /// where `needle` has already been normalised with the same options.
    ///
    /// With `at_line_end`, only matches that stop at a line break or the end of the text count.
    pub(crate) fn find_all(&self, needle: &str, at_line_end: bool) -> Vec<Range<usize>> {
        if needle.is_empty() {
            return Vec::new();
        }
        self.text
            .match_indices(needle)
            .map(|(start, matched)| (start, start + matched.len()))
            .filter(|(_, end)| {
                !at_line_end || self.text.as_bytes().get(*end).is_none_or(|byte| *byte == b'\n')
            })
            .map(|(start, end)| self.origins[start]..self.origins[end])
            .collect()
    }
}

/// ASCII equivalent of a typographic quote, dash or space, if `character` is one.
pub(crate) fn ascii_punctuation(character: char) -> Option<char> {
    Some(match character {
        '\u{2010}'..='\u{2015}' | '\u{2212}' => '-',
        '\u{2018}'..='\u{201B}' | '\u{2032}' => '\'',
        '\u{201C}'..='\u{201F}' | '\u{2033}' => '"',
        '\u{00A0}' | '\u{2002}'..='\u{200A}' | '\u{202F}' | '\u{205F}' | '\u{3000}' => ' ',
        _ => return None,
    })
}

/// Replace typographic punctuation in `text` with ASCII equivalents.
pub(crate) fn normalize_punctuation(text: &str) -> Cow<'_, str> {
    if text.is_ascii() || !text.chars().any(|character| ascii_punctuation(character).is_some()) {
        return Cow::Borrowed(text);
    }
    Cow::Owned(
        text.chars().map(|character| ascii_punctuation(character).unwrap_or(character)).collect(),
    )
}

/// Split text into lines without their terminators (`\n` or `\r\n`).
pub(crate) fn split_lines(text: &str) -> Vec<&str> {
    text.lines().collect()
}

/// One-based line number containing byte `offset` of `text`.
pub(crate) fn line_number_at(text: &str, offset: usize) -> usize {
    let offset = offset.min(text.len());
    text.as_bytes()[..offset].iter().filter(|byte| **byte == b'\n').count() + 1
}

/// The region of a file that most resembles some text which failed to match.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ClosestRegion {
    /// Zero-based index of the first line of the region.
    pub start: usize,
    /// Number of lines in the region.
    pub len: usize,
    /// Mean line similarity in `0.0..=1.0`.
    pub score: f32,
    /// First line pair that differs: `(haystack line index, needle line index)`.
    pub first_difference: Option<(usize, usize)>,
}

/// Find the window of `haystack` most similar to `needle`, both given as lines.
///
/// Candidate windows are seeded cheaply by voting with lines that are equal after trimming, so
/// the cost stays near-linear in the file size; only a handful of windows are scored in full.
pub(crate) fn closest_region(haystack: &[&str], needle: &[&str]) -> Option<ClosestRegion> {
    let first = needle.iter().position(|line| !line.trim().is_empty())?;
    let last = needle.iter().rposition(|line| !line.trim().is_empty())?;
    let needle = &needle[first..=last.min(first + MAX_REGION_NEEDLE_LINES - 1)];
    if haystack.is_empty() || haystack.len() > MAX_REGION_HAYSTACK_LINES {
        return None;
    }

    let mut needle_index: HashMap<&str, Vec<usize>> = HashMap::new();
    for (index, line) in needle.iter().enumerate() {
        let trimmed = line.trim();
        if !trimmed.is_empty() {
            needle_index.entry(trimmed).or_default().push(index);
        }
    }
    let mut votes: HashMap<usize, usize> = HashMap::new();
    for (index, line) in haystack.iter().enumerate() {
        let trimmed = line.trim();
        let Some(positions) = needle_index.get(trimmed) else { continue };
        // Distinctive (long) lines carry more weight than braces and other boilerplate.
        let weight = 1 + trimmed.len().min(60);
        for position in positions {
            *votes.entry(index.saturating_sub(*position)).or_default() += weight;
        }
    }

    let mut candidates: Vec<usize> = if votes.is_empty() {
        seed_by_most_distinctive_line(haystack, needle)
    } else {
        let mut ranked: Vec<(usize, usize)> = votes.into_iter().collect();
        ranked.sort_unstable_by(|left, right| right.1.cmp(&left.1).then(left.0.cmp(&right.0)));
        ranked.into_iter().take(8).map(|(start, _)| start).collect()
    };
    candidates.sort_unstable();
    candidates.dedup();

    let mut best: Option<ClosestRegion> = None;
    for start in candidates {
        let len = needle.len().min(haystack.len().saturating_sub(start));
        if len == 0 {
            continue;
        }
        let total: f32 =
            (0..len).map(|offset| line_similarity(haystack[start + offset], needle[offset])).sum();
        let score = total / needle.len() as f32;
        if best.as_ref().is_none_or(|current| score > current.score) {
            let first_difference = (0..len)
                .find(|offset| haystack[start + offset] != needle[*offset])
                .map(|offset| (start + offset, first + offset));
            best = Some(ClosestRegion { start, len, score, first_difference });
        }
    }
    best.filter(|region| region.score >= MIN_REGION_SCORE)
}

/// With no equal lines to vote with, compare the needle's longest line against every line.
fn seed_by_most_distinctive_line(haystack: &[&str], needle: &[&str]) -> Vec<usize> {
    let Some((needle_position, probe)) =
        needle.iter().enumerate().max_by_key(|(_, line)| line.trim().len())
    else {
        return Vec::new();
    };
    let mut scored: Vec<(f32, usize)> = haystack
        .iter()
        .enumerate()
        .map(|(index, line)| (line_similarity(line, probe), index))
        .filter(|(score, _)| *score >= MIN_REGION_SCORE)
        .collect();
    scored.sort_unstable_by(|left, right| right.0.total_cmp(&left.0).then(left.1.cmp(&right.1)));
    scored.into_iter().take(4).map(|(_, index)| index.saturating_sub(needle_position)).collect()
}

/// Similarity of two lines in `0.0..=1.0`, ignoring surrounding whitespace.
///
/// Uses the Sørensen–Dice coefficient over character bigrams: cheap, order-sensitive enough for
/// code, and tolerant of small edits anywhere in the line.
pub(crate) fn line_similarity(left: &str, right: &str) -> f32 {
    let left = left.trim();
    let right = right.trim();
    if left == right {
        return 1.0;
    }
    let left: Vec<char> = left.chars().take(MAX_SIMILARITY_CHARS).collect();
    let right: Vec<char> = right.chars().take(MAX_SIMILARITY_CHARS).collect();
    if left.len() < 2 || right.len() < 2 {
        return 0.0;
    }
    let mut bigrams: HashMap<(char, char), i32> = HashMap::with_capacity(left.len());
    for pair in left.windows(2) {
        *bigrams.entry((pair[0], pair[1])).or_default() += 1;
    }
    let mut shared = 0;
    for pair in right.windows(2) {
        if let Some(count) = bigrams.get_mut(&(pair[0], pair[1])) {
            if *count > 0 {
                *count -= 1;
                shared += 1;
            }
        }
    }
    (2 * shared) as f32 / (left.len() - 1 + right.len() - 1) as f32
}

/// Describe the closest region of `haystack` to `needle` for an error message: a numbered
/// excerpt plus the first differing line with whitespace made visible.
pub(crate) fn describe_closest(
    haystack: &[&str],
    needle: &[&str],
    max_lines: usize,
) -> Option<String> {
    let region = closest_region(haystack, needle)?;
    let end = region.start + region.len;
    let mut shown_start = region.start;
    if region.len > max_lines {
        if let Some((line, _)) = region.first_difference {
            shown_start = line.saturating_sub(2).clamp(region.start, end - max_lines);
        }
    }
    let shown_end = (shown_start + max_lines).min(end);
    let mut message = format!(
        "Closest match is lines {}-{} ({:.0}% similar)",
        region.start + 1,
        end,
        region.score * 100.0
    );
    if shown_end - shown_start < region.len {
        message.push_str(&format!(", showing {}-{}", shown_start + 1, shown_end));
    }
    message.push_str(":\n");
    message.push_str(&numbered_excerpt(haystack, shown_start..shown_end));
    if let Some((line, expected)) = region.first_difference {
        message.push_str(&format!(
            "\nFirst difference at line {}:\n  you sent: {:?}\n  file has: {:?}",
            line + 1,
            truncate_line(needle[expected], MAX_EXCERPT_CHARS),
            truncate_line(haystack[line], MAX_EXCERPT_CHARS),
        ));
    } else if region.len < needle.len() {
        message.push_str("\nThe file ends before the text you sent does.");
    }
    Some(message)
}

/// Render `lines[range]` with `cat -n` style one-based line numbers.
pub(crate) fn numbered_excerpt(lines: &[&str], range: Range<usize>) -> String {
    let end = range.end.min(lines.len());
    let start = range.start.min(end);
    lines[start..end]
        .iter()
        .enumerate()
        .map(|(offset, line)| {
            format!("{:>6}\t{}", start + offset + 1, truncate_line(line, MAX_EXCERPT_CHARS))
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Levenshtein distance between two strings, counted in characters.
pub(crate) fn edit_distance(left: &str, right: &str) -> usize {
    let left: Vec<char> = left.chars().collect();
    let right: Vec<char> = right.chars().collect();
    let mut previous: Vec<usize> = (0..=right.len()).collect();
    let mut current = vec![0; right.len() + 1];
    for (row, left_char) in left.iter().enumerate() {
        current[0] = row + 1;
        for (column, right_char) in right.iter().enumerate() {
            let substitution = previous[column] + usize::from(left_char != right_char);
            current[column + 1] =
                substitution.min(previous[column + 1] + 1).min(current[column] + 1);
        }
        std::mem::swap(&mut previous, &mut current);
    }
    previous[right.len()]
}

/// Workspace-relative paths of existing files whose names resemble `requested`.
///
/// Used to turn "file not found" into an actionable error. The walk respects ignore files and
/// inspects a bounded number of entries, so it stays fast in very large repositories.
pub(crate) fn suggest_paths(workspace: &Workspace, requested: &str, limit: usize) -> Vec<String> {
    let requested_path = Path::new(requested);
    let Some(name) = requested_path.file_name().and_then(|name| name.to_str()) else {
        return Vec::new();
    };
    if name.chars().count() > 128 {
        return Vec::new();
    }
    let lower_name = name.to_lowercase();
    let stem = requested_path.file_stem().and_then(|stem| stem.to_str()).unwrap_or(name);
    let lower_stem = stem.to_lowercase();
    let requested_parent = requested_path.parent().unwrap_or(Path::new(""));
    let tolerance = (name.chars().count() / 3).clamp(1, 3);

    let mut scored: Vec<(usize, usize, String)> = Vec::new();
    let walker = WalkBuilder::new(workspace.root())
        .hidden(false)
        .follow_links(false)
        .filter_entry(|entry| entry.file_name() != ".git")
        .build();
    for entry in walker.filter_map(Result::ok).take(MAX_SUGGESTION_ENTRIES) {
        if !entry.file_type().is_some_and(|kind| kind.is_file()) {
            continue;
        }
        let Some(candidate) = entry.file_name().to_str() else { continue };
        let lower_candidate = candidate.to_lowercase();
        // Lower is better: same name elsewhere, then case slips, then same stem, then typos.
        let rank = if candidate == name {
            0
        } else if lower_candidate == lower_name {
            1
        } else if Path::new(&lower_candidate).file_stem().and_then(|stem| stem.to_str())
            == Some(lower_stem.as_str())
        {
            2
        } else if lower_candidate.len().abs_diff(lower_name.len()) <= tolerance {
            let distance = edit_distance(&lower_candidate, &lower_name);
            if distance > tolerance {
                continue;
            }
            2 + distance
        } else {
            continue;
        };
        let Ok(relative) = entry.path().strip_prefix(workspace.root()) else { continue };
        let parent = relative.parent().unwrap_or(Path::new(""));
        let shared = parent
            .components()
            .zip(requested_parent.components())
            .take_while(|(left, right)| left == right)
            .count();
        let directory_penalty =
            parent.components().count() + requested_parent.components().count() - 2 * shared;
        scored.push((rank, directory_penalty, relative.display().to_string()));
    }
    scored.sort_unstable();
    scored.dedup();
    scored.into_iter().take(limit).map(|(_, _, path)| path).collect()
}

/// Build the error for a path that does not exist, suggesting similarly named files.
pub(crate) async fn missing_file_error(workspace: &Workspace, requested: &str) -> ToolError {
    let suggestions = {
        let workspace = workspace.clone();
        let requested = requested.to_owned();
        tokio::task::spawn_blocking(move || suggest_paths(&workspace, &requested, 3))
            .await
            .unwrap_or_default()
    };
    let message = if suggestions.is_empty() {
        "file not found; use glob or list_files to locate it".to_owned()
    } else {
        format!("file not found. Did you mean: {}?", suggestions.join(", "))
    };
    ToolError::io(requested, std::io::Error::new(std::io::ErrorKind::NotFound, message))
}

#[cfg(test)]
mod tests {
    use tempfile::tempdir;

    use super::*;

    const ALL: NormalizeOptions = NormalizeOptions { trailing_whitespace: true, punctuation: true };

    fn only(needle: &str, haystack: &str, options: NormalizeOptions) -> Range<usize> {
        let normalized = Normalized::new(haystack, options);
        let needle = Normalized::new(needle, options);
        let mut matches = normalized.find_all(needle.text(), false);
        assert_eq!(matches.len(), 1, "expected one match in {:?}", normalized.text());
        matches.remove(0)
    }

    #[test]
    fn line_ending_normalisation_maps_back_to_crlf_offsets() {
        let haystack = "one\r\ntwo\r\nthree\r\n";
        let range = only("two\nthree", haystack, NormalizeOptions::default());
        assert_eq!(&haystack[range], "two\r\nthree");

        let with_break = only("two\n", haystack, NormalizeOptions::default());
        assert_eq!(&haystack[with_break], "two\r\n");
    }

    #[test]
    fn trailing_whitespace_is_swallowed_but_terminators_are_kept() {
        let haystack = "fn a() {  \r\n    body();\t\r\n}\r\n";
        let range = only(
            "fn a() {\n    body();",
            haystack,
            NormalizeOptions { trailing_whitespace: true, punctuation: false },
        );
        assert_eq!(&haystack[range.clone()], "fn a() {  \r\n    body();\t");
        assert_eq!(&haystack[range.end..], "\r\n}\r\n");
    }

    #[test]
    fn trailing_whitespace_at_end_of_text_is_swallowed() {
        let haystack = "alpha\nbeta   ";
        let range = only("beta", haystack, ALL);
        assert_eq!(&haystack[range], "beta   ");
    }

    #[test]
    fn punctuation_maps_multibyte_characters_to_exact_ranges() {
        let haystack = "let s = “héllo” — it’s fine;\n";
        let range = only("\"héllo\" - it's", haystack, ALL);
        assert_eq!(&haystack[range], "“héllo” — it’s");
        assert_eq!(normalize_punctuation("a\u{a0}b‑c"), "a b-c");
        assert!(matches!(normalize_punctuation("plain"), Cow::Borrowed(_)));
    }

    #[test]
    fn normalised_text_round_trips_arbitrary_input() {
        // Property: with no normalisation beyond line endings, every origin is a valid
        // character boundary and reconstructing by origins yields the text minus `\r`.
        let samples = ["", "\n", "\r\n", "a\r\nb", "🦀\r\n界\n", " \t\r\n\r\n x ", "\r\r\n", "é\r"];
        for sample in samples {
            let normalized = Normalized::new(sample, NormalizeOptions::default());
            assert_eq!(normalized.text(), sample.replace("\r\n", "\n"), "{sample:?}");
            assert_eq!(normalized.origins.len(), normalized.text().len() + 1);
            assert_eq!(*normalized.origins.last().unwrap(), sample.len());
            assert!(normalized.origins.windows(2).all(|pair| pair[0] <= pair[1]));
            for (index, _) in normalized.text().char_indices() {
                assert!(sample.is_char_boundary(normalized.origins[index]), "{sample:?}");
            }
        }
    }

    #[test]
    fn line_numbers_are_one_based() {
        let text = "a\nb\nc";
        assert_eq!(line_number_at(text, 0), 1);
        assert_eq!(line_number_at(text, 2), 2);
        assert_eq!(line_number_at(text, 4), 3);
        assert_eq!(line_number_at(text, 99), 3);
    }

    #[test]
    fn closest_region_finds_a_near_miss_and_its_first_difference() {
        let haystack = split_lines(
            "fn main() {\n    setup();\n}\n\nfn compute(value: u32) -> u32 {\n    let doubled = value * 2;\n    doubled + 1\n}\n",
        );
        let needle = split_lines(
            "fn compute(value: u32) -> u32 {\n    let doubled = value * 3;\n    doubled + 1\n}",
        );
        let region = closest_region(&haystack, &needle).unwrap();
        assert_eq!((region.start, region.len), (4, 4));
        assert!(region.score > 0.9, "{}", region.score);
        assert_eq!(region.first_difference, Some((5, 1)));

        let description = describe_closest(&haystack, &needle, 10).unwrap();
        assert!(description.starts_with("Closest match is lines 5-8 ("), "{description}");
        assert!(description.contains("     6\t    let doubled = value * 2;"), "{description}");
        assert!(description.contains("First difference at line 6:"), "{description}");
        assert!(description.contains("you sent: \"    let doubled = value * 3;\""));
        assert!(description.contains("file has: \"    let doubled = value * 2;\""));
    }

    #[test]
    fn closest_region_works_without_any_equal_line() {
        let haystack = split_lines("alpha\nlet total_count = items.len();\nomega\n");
        let needle = split_lines("let total_count = item.len()");
        let region = closest_region(&haystack, &needle).unwrap();
        assert_eq!((region.start, region.len), (1, 1));
        assert_eq!(region.first_difference, Some((1, 0)));
    }

    #[test]
    fn whitespace_only_differences_are_reported_visibly() {
        let haystack = split_lines("a\n\tindented();\nb\n");
        let needle = split_lines("    indented();");
        let description = describe_closest(&haystack, &needle, 5).unwrap();
        assert!(description.contains("(100% similar)"), "{description}");
        assert!(description.contains(r#"you sent: "    indented();""#), "{description}");
        assert!(description.contains(r#"file has: "\tindented();""#), "{description}");
    }

    #[test]
    fn unrelated_text_has_no_closest_region() {
        let haystack = split_lines("alpha\nbeta\ngamma\n");
        assert_eq!(closest_region(&haystack, &split_lines("zzzz qqqq 12345")), None);
        assert_eq!(closest_region(&haystack, &split_lines("  \n\n")), None);
        assert_eq!(closest_region(&[], &split_lines("alpha")), None);
    }

    #[test]
    fn long_regions_show_a_window_around_the_difference() {
        let text = (1..=60).map(|line| format!("statement_{line}();\n")).collect::<String>();
        let haystack = split_lines(&text);
        let needle_text = text.replace("statement_40();", "statement_forty();");
        let needle = split_lines(&needle_text);
        let description = describe_closest(&haystack, &needle, 6).unwrap();
        assert!(description.contains("lines 1-60"), "{description}");
        assert!(description.contains("showing 38-43"), "{description}");
        assert!(description.contains("    40\tstatement_40();"), "{description}");
        assert!(!description.contains("statement_1();"), "{description}");
    }

    #[test]
    fn similarity_is_symmetric_and_bounded() {
        let samples = ["", "a", "let x = 1;", "let y = 1;", "🦀🦀🦀", "completely different"];
        for left in samples {
            for right in samples {
                let score = line_similarity(left, right);
                assert!((0.0..=1.0).contains(&score), "{left:?} {right:?} {score}");
                assert!((score - line_similarity(right, left)).abs() < f32::EPSILON);
            }
        }
        assert!(line_similarity("let x = 1;", "let y = 1;") > 0.7);
        assert!(line_similarity("let x = 1;", "completely different") < 0.2);
        assert_eq!(line_similarity("  same  ", "same"), 1.0);
    }

    #[test]
    fn edit_distance_counts_characters() {
        assert_eq!(edit_distance("", "abc"), 3);
        assert_eq!(edit_distance("kitten", "sitting"), 3);
        assert_eq!(edit_distance("界a", "界b"), 1);
        assert_eq!(edit_distance("same", "same"), 0);
    }

    #[test]
    fn suggests_similarly_named_files_nearest_first() {
        let temp = tempdir().unwrap();
        std::fs::create_dir_all(temp.path().join("src/util")).unwrap();
        std::fs::create_dir_all(temp.path().join("tests")).unwrap();
        for file in ["src/main.rs", "src/util/main.rs", "src/Config.toml", "tests/mian.rs"] {
            std::fs::write(temp.path().join(file), "").unwrap();
        }
        let workspace = Workspace::new(temp.path()).unwrap();
        assert_eq!(
            suggest_paths(&workspace, "src/mian.rs", 3),
            ["tests/mian.rs", "src/main.rs", "src/util/main.rs"]
        );
        assert_eq!(suggest_paths(&workspace, "main.rs", 1), ["src/main.rs"]);
        assert_eq!(suggest_paths(&workspace, "src/config.toml", 3), ["src/Config.toml"]);
        assert_eq!(suggest_paths(&workspace, "src/main.py", 1), ["src/main.rs"]);
        assert!(suggest_paths(&workspace, "nothing_like_it.xyz", 3).is_empty());
    }

    #[tokio::test]
    async fn missing_file_errors_name_the_relative_path_and_suggestions() {
        let temp = tempdir().unwrap();
        std::fs::write(temp.path().join("README.md"), "").unwrap();
        let workspace = Workspace::new(temp.path()).unwrap();
        let error = missing_file_error(&workspace, "readme.md").await.to_string();
        assert_eq!(error, "I/O failed for readme.md: file not found. Did you mean: README.md?");
        let error = missing_file_error(&workspace, "absent.rs").await.to_string();
        assert!(error.contains("use glob or list_files"), "{error}");
    }
}
