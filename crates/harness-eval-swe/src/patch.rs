use crate::EvalError;

/// Extract the last complete unified diff from raw or Markdown-fenced output.
///
/// Both `diff` and `patch` fences are recognized, as are unlabeled fences that
/// contain a git diff. Prose around a raw diff is discarded. Incomplete hunks
/// and isolated `diff --git` headers are rejected instead of being persisted as
/// apparently valid patches.
pub fn extract_patch(output: &str) -> Result<String, EvalError> {
    let fenced = fenced_blocks(output);
    for candidate in fenced.iter().rev() {
        if let Some(patch) = parse_patch(candidate) {
            return Ok(patch);
        }
    }
    parse_patch(output).ok_or(EvalError::PatchNotFound)
}

#[derive(Debug, Default)]
struct FileState {
    old_path: bool,
    new_path: bool,
    has_hunk: bool,
    has_metadata_change: bool,
    hunk: Option<HunkState>,
}

impl FileState {
    fn complete(&self) -> bool {
        self.hunk.is_none()
            && (self.has_metadata_change || self.has_hunk)
            && (!self.has_hunk || (self.old_path && self.new_path))
    }
}

#[derive(Clone, Copy, Debug)]
struct HunkState {
    old_remaining: u64,
    new_remaining: u64,
}

fn parse_patch(candidate: &str) -> Option<String> {
    let mut retained = Vec::new();
    let mut file: Option<FileState> = None;

    for line in candidate.lines() {
        if line.starts_with("diff --git ") {
            if file.as_ref().is_some_and(|state| !state.complete()) {
                return None;
            }
            if !valid_diff_header(line) {
                return None;
            }
            retained.push(line);
            file = Some(FileState::default());
            continue;
        }

        let Some(state) = file.as_mut() else {
            continue;
        };

        if let Some(hunk) = &mut state.hunk {
            retained.push(line);
            if line.starts_with("\\ ") {
                continue;
            }
            let (old, new) = match line.as_bytes().first() {
                Some(b' ') => (1, 1),
                Some(b'-') => (1, 0),
                Some(b'+') => (0, 1),
                // Some producers omit the leading space on empty context
                // lines. Accept that common representation while keeping
                // strict counts for every nonempty line.
                None => (1, 1),
                _ => return None,
            };
            if hunk.old_remaining < old || hunk.new_remaining < new {
                return None;
            }
            hunk.old_remaining -= old;
            hunk.new_remaining -= new;
            if hunk.old_remaining == 0 && hunk.new_remaining == 0 {
                state.hunk = None;
            }
            continue;
        }

        match line {
            _ if line.starts_with("@@ ") => {
                state.hunk = Some(parse_hunk_header(line)?);
                state.has_hunk = true;
                retained.push(line);
            }
            _ if line.starts_with("--- ") => {
                state.old_path = true;
                retained.push(line);
            }
            _ if line.starts_with("+++ ") => {
                state.new_path = true;
                retained.push(line);
            }
            _ if is_file_metadata(line) => {
                state.has_metadata_change |= is_standalone_change(line);
                retained.push(line);
            }
            _ if line.is_empty() => retained.push(line),
            _ => break,
        }
    }

    if !file.as_ref()?.complete() {
        return None;
    }
    while retained.last().is_some_and(|line| line.is_empty()) {
        retained.pop();
    }
    let mut patch = retained.join("\n");
    patch.push('\n');
    Some(patch)
}

fn valid_diff_header(line: &str) -> bool {
    let paths = line.strip_prefix("diff --git ").unwrap_or_default();
    let mut parts = paths.split(' ');
    matches!((parts.next(), parts.next(), parts.next()),
        (Some(old), Some(new), None) if old.starts_with("a/") && old.len() > 2 && new.starts_with("b/") && new.len() > 2)
}

fn parse_hunk_header(line: &str) -> Option<HunkState> {
    let body = line.strip_prefix("@@ ")?;
    let (ranges, _) = body.split_once(" @@")?;
    let mut ranges = ranges.split_whitespace();
    let old = parse_range(ranges.next()?, '-')?;
    let new = parse_range(ranges.next()?, '+')?;
    if ranges.next().is_some() {
        return None;
    }
    Some(HunkState { old_remaining: old, new_remaining: new })
}

fn parse_range(range: &str, prefix: char) -> Option<u64> {
    let range = range.strip_prefix(prefix)?;
    let (_, count) = range.split_once(',').unwrap_or((range, "1"));
    count.parse().ok()
}

fn is_file_metadata(line: &str) -> bool {
    [
        "index ",
        "old mode ",
        "new mode ",
        "new file mode ",
        "deleted file mode ",
        "similarity index ",
        "dissimilarity index ",
        "rename from ",
        "rename to ",
        "copy from ",
        "copy to ",
    ]
    .iter()
    .any(|prefix| line.starts_with(prefix))
}

fn is_standalone_change(line: &str) -> bool {
    [
        "old mode ",
        "new mode ",
        "new file mode ",
        "deleted file mode ",
        "rename from ",
        "rename to ",
        "copy from ",
        "copy to ",
    ]
    .iter()
    .any(|prefix| line.starts_with(prefix))
}

fn fenced_blocks(input: &str) -> Vec<String> {
    let mut blocks = Vec::new();
    let mut lines = input.lines();
    while let Some(line) = lines.next() {
        let trimmed = line.trim_start();
        let Some((marker, marker_len, language)) = opening_fence(trimmed) else {
            continue;
        };
        let mut body = Vec::new();
        for line in lines.by_ref() {
            if is_closing_fence(line.trim_start(), marker, marker_len) {
                break;
            }
            body.push(line);
        }
        if language.is_empty()
            || language.eq_ignore_ascii_case("diff")
            || language.eq_ignore_ascii_case("patch")
        {
            blocks.push(body.join("\n"));
        }
    }
    blocks
}

fn opening_fence(line: &str) -> Option<(char, usize, &str)> {
    let marker = match line.as_bytes().first() {
        Some(b'`') => '`',
        Some(b'~') => '~',
        _ => return None,
    };
    let marker_len = line.chars().take_while(|character| *character == marker).count();
    if marker_len < 3 {
        return None;
    }
    let language = line[marker_len..].split_whitespace().next().unwrap_or_default();
    Some((marker, marker_len, language))
}

fn is_closing_fence(line: &str, marker: char, opening_len: usize) -> bool {
    let marker_len = line.chars().take_while(|character| *character == marker).count();
    marker_len >= opening_len && line[marker_len..].trim().is_empty()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_local_markdown_fixture_exactly() {
        let output = include_str!("../tests/fixtures/model_output.md");
        let expected = include_str!("../tests/fixtures/expected.patch");
        assert_eq!(extract_patch(output).unwrap(), expected);
    }

    #[test]
    fn accepts_raw_multifile_patch_and_discards_prose() {
        let output = "Before\n\
                      diff --git a/a.txt b/a.txt\n\
                      --- a/a.txt\n\
                      +++ b/a.txt\n\
                      @@ -1 +1 @@\n\
                      -old\n\
                      +new\n\
                      diff --git a/b.txt b/b.txt\n\
                      --- a/b.txt\n\
                      +++ b/b.txt\n\
                      @@ -1 +1 @@\n\
                      -one\n\
                      +two\n\
                      After\n";
        let patch = extract_patch(output).unwrap();
        assert_eq!(patch.matches("diff --git").count(), 2);
        assert!(!patch.contains("Before"));
        assert!(!patch.ends_with("After\n"));
    }

    #[test]
    fn last_complete_fenced_patch_wins() {
        let output = "```diff\n\
                      diff --git a/old.txt b/old.txt\n\
                      --- a/old.txt\n\
                      +++ b/old.txt\n\
                      @@ -1 +1 @@\n\
                      -old\n\
                      +first\n\
                      ```\n\
                      ```patch\n\
                      diff --git a/new.txt b/new.txt\n\
                      --- a/new.txt\n\
                      +++ b/new.txt\n\
                      @@ -1 +1 @@\n\
                      -old\n\
                      +second\n\
                      ```\n";
        assert!(extract_patch(output).unwrap().contains("+second"));
    }

    #[test]
    fn rejects_prose_and_truncated_hunks() {
        assert!(matches!(extract_patch("I cannot fix this"), Err(EvalError::PatchNotFound)));
        let truncated = "diff --git a/a.txt b/a.txt\n\
                         --- a/a.txt\n\
                         +++ b/a.txt\n\
                         @@ -1,2 +1,2 @@\n\
                         -one\n\
                         +two\n";
        assert!(extract_patch(truncated).is_err());
    }

    #[test]
    fn accepts_rename_only_patch() {
        let output = "diff --git a/old.txt b/new.txt\n\
                      similarity index 100%\n\
                      rename from old.txt\n\
                      rename to new.txt\n";
        assert_eq!(extract_patch(output).unwrap(), output);
    }
}
