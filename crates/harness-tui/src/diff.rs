//! Line diffs for file-editing tool calls, and classification of unified diff text.

use serde_json::Value;

/// Lines of unchanged context kept around each change.
const CONTEXT: usize = 3;
/// The LCS table is skipped (falling back to "all removed, all added") past this many
/// cells, which bounds both time and memory for pathological inputs.
const MAX_LCS_CELLS: usize = 1_000_000;
/// Inputs are cut to this many lines per side before diffing.
const MAX_DIFF_LINES: usize = 5_000;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum DiffKind {
    Context,
    Added,
    Removed,
    /// A gap between hunks, or a hunk header.
    Hunk,
    /// File headers and other metadata.
    Meta,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct DiffLine {
    pub kind: DiffKind,
    /// The line without its `+`/`-`/space marker.
    pub text: String,
}

impl DiffLine {
    fn new(kind: DiffKind, text: impl Into<String>) -> Self {
        Self { kind, text: text.into() }
    }

    /// The gutter character drawn before the line.
    #[must_use]
    pub(crate) const fn marker(&self) -> &'static str {
        match self.kind {
            DiffKind::Added => "+",
            DiffKind::Removed => "-",
            DiffKind::Context => " ",
            DiffKind::Hunk | DiffKind::Meta => "",
        }
    }
}

/// The change one tool call makes to one file.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct FileDiff {
    pub path: String,
    pub lines: Vec<DiffLine>,
    pub added: usize,
    pub removed: usize,
}

impl FileDiff {
    fn from_lines(path: impl Into<String>, lines: Vec<DiffLine>) -> Self {
        let added = lines.iter().filter(|line| line.kind == DiffKind::Added).count();
        let removed = lines.iter().filter(|line| line.kind == DiffKind::Removed).count();
        Self { path: path.into(), lines, added, removed }
    }
}

/// Builds the diff a file-editing tool call describes from its arguments alone, so it can
/// be shown before the call runs (in an approval prompt) as well as after.
#[must_use]
pub(crate) fn for_tool(name: &str, arguments: &Value) -> Option<Vec<FileDiff>> {
    let text = |key: &str| arguments.get(key).and_then(Value::as_str);
    match name {
        "edit_file" => {
            let lines = line_diff(text("old_string")?, text("new_string")?);
            Some(vec![FileDiff::from_lines(text("path").unwrap_or("?"), lines)])
        }
        "write_file" => {
            let lines = text("content")?
                .lines()
                .take(MAX_DIFF_LINES)
                .map(|line| DiffLine::new(DiffKind::Added, line))
                .collect();
            Some(vec![FileDiff::from_lines(text("path").unwrap_or("?"), lines)])
        }
        "apply_patch" => Some(parse_patch(text("patch")?)).filter(|files| !files.is_empty()),
        _ => None,
    }
}

/// Parses a `*** Begin Patch` envelope into per-file diffs.
#[must_use]
pub(crate) fn parse_patch(patch: &str) -> Vec<FileDiff> {
    let mut files: Vec<(String, Vec<DiffLine>)> = Vec::new();
    for line in patch.lines() {
        if let Some(header) = line.strip_prefix("*** ") {
            let operation = ["Add File: ", "Update File: ", "Delete File: "]
                .iter()
                .find_map(|prefix| header.strip_prefix(prefix).map(|path| (*prefix, path)));
            match operation {
                Some((prefix, path)) => {
                    let mut lines = Vec::new();
                    if prefix.starts_with("Delete") {
                        lines.push(DiffLine::new(DiffKind::Meta, "file deleted"));
                    }
                    files.push((path.trim().to_owned(), lines));
                }
                None if header.starts_with("Move to: ") => {
                    if let Some((_, lines)) = files.last_mut() {
                        lines.push(DiffLine::new(DiffKind::Meta, header));
                    }
                }
                // Begin Patch, End Patch, End of File.
                None => {}
            }
            continue;
        }
        let Some((_, lines)) = files.last_mut() else { continue };
        if lines.len() >= MAX_DIFF_LINES {
            continue;
        }
        lines.push(classify(line));
    }
    files.into_iter().map(|(path, lines)| FileDiff::from_lines(path, lines)).collect()
}

fn classify(line: &str) -> DiffLine {
    if let Some(rest) = line.strip_prefix("@@") {
        DiffLine::new(DiffKind::Hunk, format!("@@{rest}"))
    } else if let Some(rest) = line.strip_prefix('+') {
        DiffLine::new(DiffKind::Added, rest)
    } else if let Some(rest) = line.strip_prefix('-') {
        DiffLine::new(DiffKind::Removed, rest)
    } else {
        DiffLine::new(DiffKind::Context, line.strip_prefix(' ').unwrap_or(line))
    }
}

/// Classifies `git diff` style unified diff text line by line.
#[must_use]
pub(crate) fn parse_unified(diff: &str) -> Vec<DiffLine> {
    diff.lines()
        .map(|line| {
            let is_meta = [
                "diff ",
                "index ",
                "--- ",
                "+++ ",
                "new file",
                "deleted file",
                "similarity ",
                "rename ",
                "Binary files",
                "old mode",
                "new mode",
            ]
            .iter()
            .any(|prefix| line.starts_with(prefix));
            if is_meta { DiffLine::new(DiffKind::Meta, line) } else { classify(line) }
        })
        .collect()
}

/// Counts added and removed lines in classified diff lines.
#[must_use]
pub(crate) fn counts(lines: &[DiffLine]) -> (usize, usize) {
    lines.iter().fold((0, 0), |(added, removed), line| match line.kind {
        DiffKind::Added => (added + 1, removed),
        DiffKind::Removed => (added, removed + 1),
        _ => (added, removed),
    })
}

/// Computes a line diff between two texts with [`CONTEXT`] lines around each change.
#[must_use]
pub(crate) fn line_diff(old: &str, new: &str) -> Vec<DiffLine> {
    let old: Vec<&str> = old.lines().take(MAX_DIFF_LINES).collect();
    let new: Vec<&str> = new.lines().take(MAX_DIFF_LINES).collect();
    let prefix = old.iter().zip(&new).take_while(|(left, right)| left == right).count();
    let suffix = old[prefix..]
        .iter()
        .rev()
        .zip(new[prefix..].iter().rev())
        .take_while(|(left, right)| left == right)
        .count();
    let old_middle = &old[prefix..old.len() - suffix];
    let new_middle = &new[prefix..new.len() - suffix];

    let mut lines: Vec<DiffLine> =
        old[..prefix].iter().map(|line| DiffLine::new(DiffKind::Context, *line)).collect();
    lines.extend(diff_middle(old_middle, new_middle));
    lines.extend(
        old[old.len() - suffix..].iter().map(|line| DiffLine::new(DiffKind::Context, *line)),
    );
    collapse_context(lines)
}

fn diff_middle(old: &[&str], new: &[&str]) -> Vec<DiffLine> {
    fn of(kind: DiffKind, lines: &[&str]) -> Vec<DiffLine> {
        lines.iter().map(|line| DiffLine::new(kind, *line)).collect()
    }
    let removed = |lines| of(DiffKind::Removed, lines);
    let added = |lines| of(DiffKind::Added, lines);
    if old.is_empty() || new.is_empty() || old.len().saturating_mul(new.len()) > MAX_LCS_CELLS {
        return removed(old).into_iter().chain(added(new)).collect();
    }
    // Classic longest-common-subsequence table, filled from the end so the walk below
    // can run forwards.
    let columns = new.len() + 1;
    let mut table = vec![0u32; (old.len() + 1) * columns];
    for row in (0..old.len()).rev() {
        for column in (0..new.len()).rev() {
            table[row * columns + column] = if old[row] == new[column] {
                table[(row + 1) * columns + column + 1] + 1
            } else {
                table[(row + 1) * columns + column].max(table[row * columns + column + 1])
            };
        }
    }
    let mut lines = Vec::with_capacity(old.len() + new.len());
    let (mut row, mut column) = (0, 0);
    while row < old.len() && column < new.len() {
        if old[row] == new[column] {
            lines.push(DiffLine::new(DiffKind::Context, old[row]));
            row += 1;
            column += 1;
        } else if table[(row + 1) * columns + column] >= table[row * columns + column + 1] {
            lines.push(DiffLine::new(DiffKind::Removed, old[row]));
            row += 1;
        } else {
            lines.push(DiffLine::new(DiffKind::Added, new[column]));
            column += 1;
        }
    }
    lines.extend(removed(&old[row..]));
    lines.extend(added(&new[column..]));
    lines
}

/// Drops context lines farther than [`CONTEXT`] from any change, marking each gap.
fn collapse_context(lines: Vec<DiffLine>) -> Vec<DiffLine> {
    let changed: Vec<usize> = lines
        .iter()
        .enumerate()
        .filter(|(_, line)| line.kind != DiffKind::Context)
        .map(|(index, _)| index)
        .collect();
    if changed.is_empty() {
        return Vec::new();
    }
    let mut keep = vec![false; lines.len()];
    for index in changed {
        let start = index.saturating_sub(CONTEXT);
        let end = (index + CONTEXT + 1).min(lines.len());
        keep[start..end].fill(true);
    }
    let mut output = Vec::new();
    let mut skipped = 0;
    for (line, keep) in lines.into_iter().zip(keep) {
        if keep {
            if skipped > 0 && !output.is_empty() {
                output.push(DiffLine::new(DiffKind::Hunk, format!("⋯ {skipped} unchanged lines")));
            }
            skipped = 0;
            output.push(line);
        } else {
            skipped += 1;
        }
    }
    output
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn compact(lines: &[DiffLine]) -> Vec<String> {
        lines.iter().map(|line| format!("{}{}", line.marker(), line.text)).collect()
    }

    #[test]
    fn replaces_changed_lines_and_keeps_nearby_context() {
        let diff = line_diff("a\nb\nc\nd", "a\nB\nc\nd");
        assert_eq!(compact(&diff), [" a", "-b", "+B", " c", " d"]);
        assert_eq!(counts(&diff), (1, 1));
    }

    #[test]
    fn distant_context_is_collapsed_into_gap_markers() {
        let old: Vec<String> = (0..30).map(|n| format!("line {n}")).collect();
        let mut new = old.clone();
        new[2] = "changed early".into();
        new[27] = "changed late".into();
        let diff = line_diff(&old.join("\n"), &new.join("\n"));
        let text = compact(&diff);
        assert!(text.contains(&"-line 2".to_owned()) && text.contains(&"+changed late".to_owned()));
        assert!(text.contains(&"⋯ 18 unchanged lines".to_owned()), "{text:#?}");
        assert!(!text.contains(&" line 15".to_owned()));
        assert_eq!(counts(&diff), (2, 2));
    }

    #[test]
    fn insertions_deletions_and_identical_inputs() {
        assert_eq!(compact(&line_diff("", "x\ny")), ["+x", "+y"]);
        assert_eq!(compact(&line_diff("x\ny", "")), ["-x", "-y"]);
        assert!(line_diff("same\ntext", "same\ntext").is_empty());
        assert_eq!(compact(&line_diff("a\nc", "a\nb\nc")), [" a", "+b", " c"]);
    }

    #[test]
    fn interleaved_changes_follow_the_longest_common_subsequence() {
        let diff = line_diff("a\nb\nc\nd\ne", "a\nx\nc\ny\ne");
        assert_eq!(compact(&diff), [" a", "-b", "+x", " c", "-d", "+y", " e"]);
    }

    #[test]
    fn oversized_inputs_fall_back_without_building_a_table() {
        let old: String = (0..2_000).map(|n| format!("old {n}\n")).collect();
        let new: String = (0..2_000).map(|n| format!("new {n}\n")).collect();
        let diff = line_diff(&old, &new);
        assert_eq!(counts(&diff), (2_000, 2_000));
        let huge: String = "x\n".repeat(MAX_DIFF_LINES * 2);
        assert_eq!(counts(&line_diff("", &huge)).0, MAX_DIFF_LINES);
    }

    #[test]
    fn tool_arguments_produce_per_file_diffs() {
        let edit = for_tool(
            "edit_file",
            &json!({"path": "src/a.rs", "old_string": "let a = 1;", "new_string": "let a = 2;"}),
        )
        .unwrap();
        assert_eq!((edit[0].path.as_str(), edit[0].added, edit[0].removed), ("src/a.rs", 1, 1));

        let write =
            for_tool("write_file", &json!({"path": "n.txt", "content": "one\ntwo\n"})).unwrap();
        assert_eq!((write[0].added, write[0].removed), (2, 0));

        assert!(for_tool("read_file", &json!({"path": "x"})).is_none());
        assert!(for_tool("edit_file", &json!({"path": "x"})).is_none());
        assert!(for_tool("apply_patch", &json!({"patch": "garbage"})).is_none());
    }

    #[test]
    fn patch_envelopes_split_into_files() {
        let patch = "*** Begin Patch\n*** Add File: new.txt\n+hello\n+world\n*** Update File: src/lib.rs\n@@ fn main\n context\n-old\n+new\n*** End of File\n*** Delete File: gone.txt\n*** End Patch";
        let files = parse_patch(patch);
        assert_eq!(files.len(), 3);
        assert_eq!((files[0].path.as_str(), files[0].added), ("new.txt", 2));
        assert_eq!(compact(&files[1].lines), ["@@ fn main", " context", "-old", "+new"]);
        assert_eq!((files[1].added, files[1].removed), (1, 1));
        assert_eq!(files[2].lines[0].kind, DiffKind::Meta);
    }

    #[test]
    fn unified_diffs_classify_headers_hunks_and_changes() {
        let lines = parse_unified(
            "diff --git a/x b/x\nindex 1..2 100644\n--- a/x\n+++ b/x\n@@ -1,2 +1,2 @@\n keep\n-drop\n+add",
        );
        let kinds: Vec<DiffKind> = lines.iter().map(|line| line.kind).collect();
        use DiffKind::{Added, Context, Hunk, Meta, Removed};
        assert_eq!(kinds, [Meta, Meta, Meta, Meta, Hunk, Context, Removed, Added]);
        assert_eq!(counts(&lines), (1, 1));
    }
}
