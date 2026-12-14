use similar::TextDiff;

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
    use super::unified_diff;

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
}
