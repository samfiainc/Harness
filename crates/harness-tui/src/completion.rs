//! Completion popups for slash commands and `@` file references.

use std::{ops::Range, path::Path};

use crate::{InputState, commands};

/// The workspace index stops after this many files.
pub const MAX_INDEXED_FILES: usize = 20_000;
/// Directory depth limit for the workspace walk.
const MAX_WALK_DEPTH: usize = 24;
/// Candidates offered in one popup.
const MAX_ITEMS: usize = 50;

/// Lists workspace files as `/`-separated relative paths, sorted, honouring `.gitignore`,
/// `.ignore`, and global git excludes, and skipping hidden files. Unreadable entries are
/// skipped. At most `limit` paths are returned, so huge trees stay cheap.
///
/// This walks the file system and should be called from a blocking task.
#[must_use]
pub fn index_workspace(root: &Path, limit: usize) -> Vec<String> {
    let walker = ignore::WalkBuilder::new(root)
        .require_git(false)
        .follow_links(false)
        .max_depth(Some(MAX_WALK_DEPTH))
        .sort_by_file_name(std::cmp::Ord::cmp)
        .build();
    let mut files = Vec::new();
    for entry in walker.flatten() {
        if files.len() >= limit {
            break;
        }
        if !entry.file_type().is_some_and(|kind| kind.is_file()) {
            continue;
        }
        let Ok(relative) = entry.path().strip_prefix(root) else { continue };
        let parts: Vec<&str> =
            relative.components().filter_map(|part| part.as_os_str().to_str()).collect();
        if parts.len() == relative.components().count() && !parts.is_empty() {
            files.push(parts.join("/"));
        }
    }
    files
}

/// Scores `candidate` against a fuzzy `query` (a case-insensitive subsequence match).
/// Higher is better; `None` means no match. Matches at the start of a path segment or
/// word, in the file name, and in consecutive runs score higher, and shorter candidates
/// win ties.
#[must_use]
pub(crate) fn fuzzy_score(query: &str, candidate: &str) -> Option<i64> {
    if query.is_empty() {
        return Some(0);
    }
    let needle: Vec<char> = query.chars().flat_map(char::to_lowercase).collect();
    let haystack: Vec<char> = candidate.chars().collect();
    let basename_start =
        haystack.iter().rposition(|character| *character == '/').map_or(0, |index| index + 1);
    let mut score = 0i64;
    let mut needle_index = 0;
    let mut previous_match: Option<usize> = None;
    for (index, character) in haystack.iter().enumerate() {
        if needle_index == needle.len() {
            break;
        }
        if !character.to_lowercase().eq(std::iter::once(needle[needle_index])) {
            continue;
        }
        score += 10;
        if previous_match.is_some_and(|previous| previous + 1 == index) {
            score += 15;
        }
        let at_boundary = index == 0
            || matches!(haystack[index - 1], '/' | '_' | '-' | '.' | ' ')
            || (character.is_uppercase() && haystack[index - 1].is_lowercase());
        if at_boundary {
            score += 12;
        }
        if index >= basename_start {
            score += 6;
        }
        if index == basename_start {
            score += 10;
        }
        previous_match = Some(index);
        needle_index += 1;
    }
    (needle_index == needle.len())
        .then(|| score - i64::try_from(haystack.len()).unwrap_or(i64::MAX) / 4)
}

/// The best `limit` candidates for `query`, best first; ties keep their original order.
#[must_use]
pub(crate) fn fuzzy_filter<'a>(
    query: &str,
    candidates: &'a [String],
    limit: usize,
) -> Vec<&'a str> {
    if query.is_empty() {
        return candidates.iter().take(limit).map(String::as_str).collect();
    }
    let mut scored: Vec<(i64, usize, &str)> = candidates
        .iter()
        .enumerate()
        .filter_map(|(index, candidate)| {
            fuzzy_score(query, candidate).map(|score| (score, index, candidate.as_str()))
        })
        .collect();
    scored.sort_by(|left, right| right.0.cmp(&left.0).then(left.1.cmp(&right.1)));
    scored.into_iter().take(limit).map(|(_, _, candidate)| candidate).collect()
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CompletionKind {
    Command,
    File,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CompletionItem {
    /// Text shown in the popup.
    pub label: String,
    /// Dimmed explanatory text next to the label.
    pub detail: String,
    /// Text that replaces the completed range when accepted.
    pub replacement: String,
    /// For commands: accepting it completes the whole command, so Enter may run it.
    pub runnable: bool,
}

/// An open completion popup.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Completion {
    pub kind: CompletionKind,
    /// Byte range of the input that an accepted item replaces.
    pub range: Range<usize>,
    pub items: Vec<CompletionItem>,
    pub selected: usize,
}

impl Completion {
    pub fn select_next(&mut self) {
        self.selected = (self.selected + 1) % self.items.len().max(1);
    }

    pub fn select_previous(&mut self) {
        self.selected = self.selected.checked_sub(1).unwrap_or(self.items.len().saturating_sub(1));
    }

    #[must_use]
    pub fn selected_item(&self) -> Option<&CompletionItem> {
        self.items.get(self.selected)
    }
}

/// Computes the popup for the text around the cursor, if any applies: a slash command
/// being typed as the first word, or an `@`-prefixed word anywhere.
#[must_use]
pub(crate) fn compute(
    input: &InputState,
    files: &[String],
    custom: &[(String, String)],
) -> Option<Completion> {
    let value = input.value();
    let cursor = input.cursor();
    let before = &value[..cursor];
    let word_start = before
        .rfind(char::is_whitespace)
        .map_or(0, |index| index + before[index..].chars().next().map_or(1, char::len_utf8));
    let word = &before[word_start..];

    if word_start == 0 && word.starts_with('/') && !word[1..].contains('/') {
        let word_end =
            value[cursor..].find(char::is_whitespace).map_or(value.len(), |index| cursor + index);
        let prefix = word[1..].to_lowercase();
        let mut items: Vec<CompletionItem> = commands::matching(&word[1..])
            .into_iter()
            .map(|spec| CompletionItem {
                label: spec.usage(),
                detail: spec.summary.to_owned(),
                replacement: if spec.argument.is_empty() {
                    format!("/{}", spec.name)
                } else {
                    format!("/{} ", spec.name)
                },
                runnable: spec.argument.is_empty(),
            })
            .collect();
        // Host-supplied commands follow the built-ins, which win a name clash.
        items.extend(
            custom
                .iter()
                .filter(|(name, _)| {
                    name.to_lowercase().starts_with(&prefix) && !commands::is_builtin(name)
                })
                .take(MAX_ITEMS)
                .map(|(name, description)| CompletionItem {
                    label: format!("/{name}"),
                    detail: description.clone(),
                    // A custom command may take arguments: leave room to type them.
                    replacement: format!("/{name} "),
                    runnable: false,
                }),
        );
        // A name typed in full is what the user means, even when it is also the prefix
        // of an earlier command (`/mode` and `/model`).
        let typed = format!("/{prefix}");
        items.sort_by_key(|item| !item.replacement.trim_end().eq_ignore_ascii_case(&typed));
        return (!items.is_empty()).then_some(Completion {
            kind: CompletionKind::Command,
            range: 0..word_end,
            items,
            selected: 0,
        });
    }

    let query = word.strip_prefix('@')?;
    let items: Vec<CompletionItem> = fuzzy_filter(query, files, MAX_ITEMS)
        .into_iter()
        .map(|path| CompletionItem {
            label: path.to_owned(),
            detail: String::new(),
            replacement: format!("@{path} "),
            runnable: false,
        })
        .collect();
    (!items.is_empty()).then_some(Completion {
        kind: CompletionKind::File,
        range: word_start..cursor,
        items,
        selected: 0,
    })
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    fn files() -> Vec<String> {
        [
            "Cargo.toml",
            "README.md",
            "src/app.rs",
            "src/main.rs",
            "src/markdown.rs",
            "tests/main_flow.rs",
        ]
        .map(str::to_owned)
        .to_vec()
    }

    fn input(text: &str) -> InputState {
        let mut input = InputState::default();
        input.insert_str(text);
        input
    }

    #[test]
    fn a_command_typed_in_full_is_offered_first() {
        let labels = |text: &str| -> Vec<String> {
            compute(&input(text), &[], &[])
                .unwrap()
                .items
                .into_iter()
                .map(|item| item.label)
                .collect()
        };
        assert_eq!(labels("/mode")[0], "/mode [plan|ask|accept-edits|auto]");
        assert_eq!(labels("/mod")[0], "/model [name]", "a prefix keeps registry order");
        assert_eq!(labels("/MODE")[0], "/mode [plan|ask|accept-edits|auto]");
        assert_eq!(labels("/co"), ["/compact [focus]", "/cost", "/copy [code]"]);
        let custom = vec![("rev".to_owned(), String::new()), ("review".to_owned(), String::new())];
        let completion = compute(&input("/review"), &[], &custom).unwrap();
        assert_eq!(completion.items[0].label, "/review");
    }

    #[test]
    fn custom_commands_complete_after_the_built_ins() {
        let custom = vec![
            ("review".to_owned(), "Review the current diff".to_owned()),
            ("Release-notes".to_owned(), "Draft release notes".to_owned()),
            ("help".to_owned(), "shadowed by the built-in".to_owned()),
        ];
        let completion = compute(&input("/re"), &[], &custom).unwrap();
        let labels: Vec<&str> = completion.items.iter().map(|item| item.label.as_str()).collect();
        assert_eq!(labels, ["/sessions", "/undo", "/review", "/Release-notes"]);
        let review = &completion.items[2];
        assert_eq!(review.detail, "Review the current diff");
        assert_eq!(review.replacement, "/review ");
        assert!(!review.runnable, "it may need arguments");
        let help = compute(&input("/he"), &[], &custom).unwrap();
        assert_eq!(help.items.len(), 1, "a built-in name is not offered twice");
        assert!(compute(&input("/rev"), &[], &[]).is_none());
        assert!(compute(&input("/rev"), &[], &custom).is_some());
    }

    #[test]
    fn fuzzy_matching_is_a_case_insensitive_subsequence() {
        assert!(fuzzy_score("smr", "src/main.rs").is_some());
        assert!(fuzzy_score("SMR", "src/main.rs").is_some());
        assert!(fuzzy_score("xyz", "src/main.rs").is_none());
        assert!(fuzzy_score("mainn", "src/main.rs").is_none());
        assert_eq!(fuzzy_score("", "anything"), Some(0));
    }

    #[test]
    fn ranking_prefers_file_names_boundaries_and_contiguous_runs() {
        let files = files();
        assert_eq!(fuzzy_filter("main", &files, 10), ["src/main.rs", "tests/main_flow.rs"]);
        assert_eq!(fuzzy_filter("readme", &files, 1), ["README.md"]);
        assert_eq!(fuzzy_filter("mflow", &files, 1), ["tests/main_flow.rs"]);
        assert_eq!(fuzzy_filter("sa", &files, 1), ["src/app.rs"], "segment initials");
        assert_eq!(fuzzy_filter("cargo", &files, 10), ["Cargo.toml"]);
        assert_eq!(fuzzy_filter("", &files, 2), ["Cargo.toml", "README.md"]);
        assert!(fuzzy_filter("zzz", &files, 10).is_empty());
    }

    #[test]
    fn slash_completion_applies_to_the_first_word_only() {
        let completion = compute(&input("/c"), &[], &[]).unwrap();
        assert_eq!(completion.kind, CompletionKind::Command);
        assert_eq!(completion.range, 0..2);
        let labels: Vec<&str> = completion.items.iter().map(|item| item.label.as_str()).collect();
        assert_eq!(labels, ["/clear", "/compact [focus]", "/cost", "/copy [code]"]);
        assert!(completion.items[0].runnable);
        assert_eq!(completion.items[1].replacement, "/compact ");
        assert!(!completion.items[1].runnable);

        assert!(compute(&input("/"), &[], &[]).is_some());
        assert!(compute(&input("/zz"), &[], &[]).is_none());
        assert!(compute(&input("/model x"), &[], &[]).is_none());
        assert!(compute(&input("say /c"), &[], &[]).is_none());
        assert!(compute(&input("/usr/b"), &[], &[]).is_none());
    }

    #[test]
    fn at_completion_replaces_the_word_under_the_cursor() {
        let files = files();
        let mut editor = input("look at @mark and fix");
        for _ in 0.." and fix".len() {
            editor.left();
        }
        let completion = compute(&editor, &files, &[]).unwrap();
        assert_eq!(completion.kind, CompletionKind::File);
        assert_eq!(&editor.value()[completion.range.clone()], "@mark");
        assert_eq!(completion.items[0].replacement, "@src/markdown.rs ");

        assert_eq!(compute(&input("@"), &files, &[]).unwrap().items.len(), files.len());
        assert!(compute(&input("email@example"), &files, &[]).is_none());
        assert!(compute(&input("@nomatchatall"), &files, &[]).is_none());
        assert!(
            compute(&input("界 @src"), &files, &[]).is_some(),
            "multi-byte text before the word"
        );
        assert!(
            compute(&input("@src "), &files, &[]).is_none(),
            "a finished word closes the popup"
        );
    }

    #[test]
    fn selection_wraps_in_both_directions() {
        let mut completion = compute(&input("/c"), &[], &[]).unwrap();
        completion.select_previous();
        assert_eq!(completion.selected_item().unwrap().label, "/copy [code]");
        completion.select_next();
        assert_eq!(completion.selected, 0);
    }

    #[test]
    fn the_workspace_index_respects_gitignore_and_the_limit() {
        let root = std::env::temp_dir().join(format!(
            "harness-tui-index-{}-{:x}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |elapsed| elapsed.as_nanos())
        ));
        fs::create_dir_all(root.join("src/nested")).unwrap();
        fs::create_dir_all(root.join("target/debug")).unwrap();
        fs::create_dir_all(root.join(".git")).unwrap();
        fs::write(root.join(".gitignore"), "target/\n*.log\n").unwrap();
        fs::write(root.join(".git/config"), "").unwrap();
        fs::write(root.join("src/lib.rs"), "").unwrap();
        fs::write(root.join("src/nested/deep.rs"), "").unwrap();
        fs::write(root.join("target/debug/app"), "").unwrap();
        fs::write(root.join("build.log"), "").unwrap();
        fs::write(root.join("README.md"), "").unwrap();

        let files = index_workspace(&root, MAX_INDEXED_FILES);
        assert_eq!(files, ["README.md", "src/lib.rs", "src/nested/deep.rs"]);
        assert_eq!(index_workspace(&root, 2).len(), 2);
        assert!(index_workspace(&root.join("missing"), 10).is_empty());
        fs::remove_dir_all(root).unwrap();
    }
}
