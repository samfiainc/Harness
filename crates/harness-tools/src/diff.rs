use std::time::Duration;

use similar::{ChangeTag, TextDiff};

use crate::truncate::truncate_middle;

/// Longest time spent searching for a minimal diff before settling for a coarser one.
const DIFF_DEADLINE: Duration = Duration::from_millis(750);

/// Line counts of a change, as shown in `(+added -removed)` summaries.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct DiffStats {
    /// Lines present only in the new text.
    pub added: usize,
    /// Lines present only in the old text.
    pub removed: usize,
}

impl std::fmt::Display for DiffStats {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "+{} -{}", self.added, self.removed)
    }
}

/// Count the lines added and removed between two texts.
#[must_use]
pub fn diff_stats(old: &str, new: &str) -> DiffStats {
    compact_diff(old, new, 0, 0).1
}

/// Render a model-facing diff: hunks only (no file headers), `\r` stripped, and middle-elided
/// to `max_bytes`. Returns the rendered hunks together with the change's line counts.
///
/// The diff search is deadline-bounded, so pathological inputs degrade to a coarser diff rather
/// than stalling the tool.
#[must_use]
pub fn compact_diff(
    old: &str,
    new: &str,
    context_lines: usize,
    max_bytes: usize,
) -> (String, DiffStats) {
    if old == new {
        return (String::new(), DiffStats::default());
    }
    let diff = TextDiff::configure().timeout(DIFF_DEADLINE).diff_lines(old, new);
    let mut stats = DiffStats::default();
    for change in diff.iter_all_changes() {
        match change.tag() {
            ChangeTag::Insert => stats.added += 1,
            ChangeTag::Delete => stats.removed += 1,
            ChangeTag::Equal => {}
        }
    }
    if max_bytes == 0 {
        return (String::new(), stats);
    }
    let rendered = diff
        .unified_diff()
        .context_radius(context_lines)
        .to_string()
        .replace("\r\n", "\n")
        .replace('\r', "");
    (truncate_middle(rendered.trim_end_matches('\n'), max_bytes).text, stats)
}

/// Render a unified diff between two versions of a file.
///
/// `context_lines` controls how many unchanged lines surround each change. Returns `None` when
/// the inputs are identical. Inputs containing NUL bytes or invalid UTF-8 are treated as binary
/// and produce a notice rather than a lossy text diff.
#[must_use]
pub fn unified_diff(
    old: &[u8],
    new: &[u8],
    old_label: &str,
    new_label: &str,
    context_lines: usize,
) -> Option<String> {
    if old == new {
        return None;
    }

    let (Ok(old), Ok(new)) = (std::str::from_utf8(old), std::str::from_utf8(new)) else {
        return Some(binary_notice(old_label, new_label));
    };
    if old.contains('\0') || new.contains('\0') {
        return Some(binary_notice(old_label, new_label));
    }

    let diff = TextDiff::from_lines(old, new);
    let patch =
        diff.unified_diff().context_radius(context_lines).header(old_label, new_label).to_string();
    (!patch.is_empty()).then_some(patch)
}

fn binary_notice(old_label: &str, new_label: &str) -> String {
    format!("Binary files {old_label} and {new_label} differ\n")
}

#[cfg(test)]
mod tests {
    use super::{DiffStats, compact_diff, diff_stats, unified_diff};

    #[test]
    fn identical_inputs_have_no_diff() {
        assert_eq!(unified_diff(b"same\n", b"same\n", "a/file", "b/file", 3), None);
        assert_eq!(unified_diff(b"\0\xff", b"\0\xff", "a/file", "b/file", 3), None);
    }

    #[test]
    fn renders_labels_and_bounded_context() {
        let old = b"one\ntwo\nthree\nfour\nfive\nsix\nseven\neight\nnine\n";
        let new = b"one\ntwo\nthree\nfour\nfive\nsix\nSEVEN\neight\nnine\n";

        let patch = unified_diff(old, new, "a/numbers.txt", "b/numbers.txt", 2).unwrap();

        assert_eq!(
            patch,
            concat!(
                "--- a/numbers.txt\n",
                "+++ b/numbers.txt\n",
                "@@ -5,5 +5,5 @@\n",
                " five\n",
                " six\n",
                "-seven\n",
                "+SEVEN\n",
                " eight\n",
                " nine\n",
            )
        );
        assert!(!patch.contains("one\n"));
        assert!(!patch.contains("four\n"));
    }

    #[test]
    fn separate_changes_have_separate_hunks() {
        let old = b"one\ntwo\nthree\nfour\nfive\nsix\nseven\neight\nnine\nten\n";
        let new = b"one\nTWO\nthree\nfour\nfive\nsix\nseven\neight\nNINE\nten\n";

        let patch = unified_diff(old, new, "old", "new", 1).unwrap();

        assert_eq!(patch.matches("@@ -").count(), 2);
        assert!(patch.contains("@@ -1,3 +1,3 @@\n"));
        assert!(patch.contains("@@ -8,3 +8,3 @@\n"));
        assert!(!patch.contains(" four\n"));
        assert!(!patch.contains(" seven\n"));
    }

    #[test]
    fn zero_context_omits_unchanged_lines() {
        let patch = unified_diff(b"one\ntwo\nthree\n", b"one\nTWO\nthree\n", "a", "b", 0).unwrap();

        assert_eq!(patch, "--- a\n+++ b\n@@ -2 +2 @@\n-two\n+TWO\n");
    }

    #[test]
    fn supports_file_creation_and_deletion() {
        let created = unified_diff(b"", b"first\nsecond\n", "/dev/null", "b/new.txt", 3).unwrap();
        assert_eq!(created, "--- /dev/null\n+++ b/new.txt\n@@ -0,0 +1,2 @@\n+first\n+second\n");

        let deleted = unified_diff(b"first\nsecond\n", b"", "a/old.txt", "/dev/null", 3).unwrap();
        assert_eq!(deleted, "--- a/old.txt\n+++ /dev/null\n@@ -1,2 +0,0 @@\n-first\n-second\n");
    }

    #[test]
    fn marks_missing_final_newlines() {
        let patch = unified_diff(b"one\ntwo", b"one\nthree", "a/file", "b/file", 3).unwrap();

        assert_eq!(
            patch,
            concat!(
                "--- a/file\n",
                "+++ b/file\n",
                "@@ -1,2 +1,2 @@\n",
                " one\n",
                "-two\n",
                "\\ No newline at end of file\n",
                "+three\n",
                "\\ No newline at end of file\n",
            )
        );
    }

    #[test]
    fn invalid_utf8_is_not_lossily_rendered() {
        let patch = unified_diff(b"valid\n", b"invalid\xff\n", "a/file", "b/file", 3).unwrap();

        assert_eq!(patch, "Binary files a/file and b/file differ\n");
    }

    #[test]
    fn nul_bytes_are_treated_as_binary() {
        let patch = unified_diff(b"before\0", b"after\0", "a/file", "b/file", 3).unwrap();

        assert_eq!(patch, "Binary files a/file and b/file differ\n");
    }

    #[test]
    fn preserves_unicode_text() {
        let patch =
            unified_diff("hello 🦀\n".as_bytes(), "hello 🌍\n".as_bytes(), "旧", "新", 3).unwrap();

        assert_eq!(patch, "--- 旧\n+++ 新\n@@ -1 +1 @@\n-hello 🦀\n+hello 🌍\n");
    }

    #[test]
    fn compact_diff_omits_headers_and_counts_lines() {
        let old = "one\ntwo\nthree\nfour\nfive\n";
        let new = "one\nTWO\nthree\nfour\nfive\nsix\n";
        let (rendered, stats) = compact_diff(old, new, 1, 4096);
        assert_eq!(stats, DiffStats { added: 2, removed: 1 });
        assert_eq!(stats.to_string(), "+2 -1");
        assert_eq!(
            rendered,
            "@@ -1,3 +1,3 @@\n one\n-two\n+TWO\n three\n@@ -5 +5,2 @@\n five\n+six"
        );
        assert_eq!(diff_stats(old, new), stats);
    }

    #[test]
    fn compact_diff_of_identical_text_is_empty() {
        assert_eq!(
            compact_diff("same\n", "same\n", 3, 4096),
            (String::new(), DiffStats::default())
        );
    }

    #[test]
    fn compact_diff_hides_carriage_returns_and_respects_the_budget() {
        let (rendered, stats) = compact_diff("a\r\nb\r\n", "a\r\nc\r\n", 1, 4096);
        assert_eq!(rendered, "@@ -1,2 +1,2 @@\n a\n-b\n+c");
        assert_eq!(stats, DiffStats { added: 1, removed: 1 });

        let old = (0..5000).map(|line| format!("old {line}\n")).collect::<String>();
        let new = (0..5000).map(|line| format!("new {line}\n")).collect::<String>();
        let (rendered, stats) = compact_diff(&old, &new, 2, 512);
        assert!(rendered.len() <= 512);
        assert!(rendered.contains("elided] …"), "{rendered}");
        assert_eq!(stats, DiffStats { added: 5000, removed: 5000 });
    }
}
