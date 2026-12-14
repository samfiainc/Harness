//! Prompt history: in-memory navigation plus a bounded, private on-disk log.

use std::{
    fs,
    io::{self, Write},
    path::Path,
};

/// Default number of prompts remembered.
pub const DEFAULT_HISTORY_LIMIT: usize = 1_000;
/// Prompts longer than this are not recorded.
pub const MAX_HISTORY_ENTRY_BYTES: usize = 64 * 1024;
/// File name of the history log inside the data directory.
pub const HISTORY_FILE_NAME: &str = "tui-history.jsonl";

/// Previously submitted prompts with shell-style Up/Down navigation.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PromptHistory {
    entries: Vec<String>,
    /// Index into `entries` while navigating; `None` when editing a fresh draft.
    position: Option<usize>,
    /// The unsent text that was in the editor when navigation began.
    draft: String,
    limit: usize,
}

/// Characters a history search query may hold.
const MAX_SEARCH_QUERY_CHARS: usize = 256;

/// An incremental reverse search through the prompt history (Ctrl+R).
///
/// The query matches as a substring, ignoring case unless it contains an upper-case
/// letter. Matches are visited from the newest prompt backwards.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct HistorySearch {
    query: String,
    /// Index of the matching entry, if the query matches anything.
    matched: Option<usize>,
    /// What was in the editor when the search began; restored on cancel.
    draft: String,
}

impl HistorySearch {
    #[must_use]
    pub fn new(draft: impl Into<String>) -> Self {
        Self { query: String::new(), matched: None, draft: draft.into() }
    }

    #[must_use]
    pub fn query(&self) -> &str {
        &self.query
    }

    #[must_use]
    pub fn draft(&self) -> &str {
        &self.draft
    }

    /// The prompt the search currently points at.
    #[must_use]
    pub fn matched<'a>(&self, history: &'a PromptHistory) -> Option<&'a str> {
        history.entries.get(self.matched?).map(String::as_str)
    }

    /// Whether something was typed and nothing matches it.
    #[must_use]
    pub fn is_failing(&self) -> bool {
        !self.query.is_empty() && self.matched.is_none()
    }

    fn matches(&self, entry: &str) -> bool {
        if self.query.chars().any(char::is_uppercase) {
            entry.contains(&self.query)
        } else {
            entry.to_lowercase().contains(&self.query)
        }
    }

    /// The newest matching entry strictly older than index `before`.
    fn find_before(&self, history: &PromptHistory, before: usize) -> Option<usize> {
        if self.query.is_empty() {
            return None;
        }
        let before = before.min(history.entries.len());
        (0..before).rev().find(|index| self.matches(&history.entries[*index]))
    }

    /// Extends the query. The search continues from the current match, so typing
    /// narrows it instead of jumping back to the newest prompt.
    pub fn push(&mut self, character: char, history: &PromptHistory) {
        if character.is_control() || self.query.chars().count() >= MAX_SEARCH_QUERY_CHARS {
            return;
        }
        self.query.push(character);
        let from = self.matched.map_or(history.entries.len(), |index| index + 1);
        self.matched = self.find_before(history, from);
    }

    /// Removes the last query character and searches again from the newest prompt.
    pub fn pop(&mut self, history: &PromptHistory) {
        self.query.pop();
        self.matched = self.find_before(history, history.entries.len());
    }

    /// Moves to the next older match. Returns `false` (and stays put) at the oldest.
    pub fn older(&mut self, history: &PromptHistory) -> bool {
        let Some(current) = self.matched else { return false };
        match self.find_before(history, current) {
            Some(index) => {
                self.matched = Some(index);
                true
            }
            None => false,
        }
    }

    /// Moves back to the next newer match. Returns `false` (and stays put) at the newest.
    pub fn newer(&mut self, history: &PromptHistory) -> bool {
        let Some(current) = self.matched else { return false };
        let newer = (current + 1..history.entries.len())
            .find(|index| self.matches(&history.entries[*index]));
        match newer {
            Some(index) => {
                self.matched = Some(index);
                true
            }
            None => false,
        }
    }
}

impl Default for PromptHistory {
    fn default() -> Self {
        Self::new(DEFAULT_HISTORY_LIMIT)
    }
}

impl PromptHistory {
    #[must_use]
    pub fn new(limit: usize) -> Self {
        Self { entries: Vec::new(), position: None, draft: String::new(), limit: limit.max(1) }
    }

    #[must_use]
    pub fn from_entries(entries: impl IntoIterator<Item = String>, limit: usize) -> Self {
        let mut history = Self::new(limit);
        for entry in entries {
            history.push(&entry);
        }
        history
    }

    #[must_use]
    pub fn entries(&self) -> &[String] {
        &self.entries
    }

    #[must_use]
    pub const fn is_navigating(&self) -> bool {
        self.position.is_some()
    }

    /// Records a submitted prompt and ends navigation. Returns whether it was stored:
    /// blank, oversized, and immediately repeated prompts are not.
    pub fn push(&mut self, entry: &str) -> bool {
        self.reset_navigation();
        let entry = entry.trim();
        if entry.is_empty()
            || entry.len() > MAX_HISTORY_ENTRY_BYTES
            || self.entries.last().is_some_and(|last| last == entry)
        {
            return false;
        }
        self.entries.push(entry.to_owned());
        if self.entries.len() > self.limit {
            let excess = self.entries.len() - self.limit;
            self.entries.drain(..excess);
        }
        true
    }

    /// Steps to the previous (older) prompt. `current` is saved as the draft on the first
    /// step. Returns `None` when there is nothing older.
    pub fn older(&mut self, current: &str) -> Option<&str> {
        let next = match self.position {
            None => self.entries.len().checked_sub(1)?,
            Some(position) => position.checked_sub(1)?,
        };
        if self.position.is_none() {
            self.draft = current.to_owned();
        }
        self.position = Some(next);
        self.entries.get(next).map(String::as_str)
    }

    /// Steps to the next (newer) prompt, ending at the saved draft. Returns `None` when
    /// not navigating.
    pub fn newer(&mut self) -> Option<String> {
        let position = self.position?;
        if position + 1 < self.entries.len() {
            self.position = Some(position + 1);
            self.entries.get(position + 1).cloned()
        } else {
            self.position = None;
            Some(std::mem::take(&mut self.draft))
        }
    }

    pub fn reset_navigation(&mut self) {
        self.position = None;
        self.draft.clear();
    }

    /// Loads history from `path`. A missing file is an empty history; unreadable lines
    /// are skipped so one corrupt record never loses the rest.
    pub fn load(path: &Path, limit: usize) -> io::Result<Self> {
        let contents = match fs::read_to_string(path) {
            Ok(contents) => contents,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Self::new(limit)),
            Err(error) => return Err(error),
        };
        Ok(Self::from_entries(parse_log(&contents), limit))
    }
}

fn parse_log(contents: &str) -> impl Iterator<Item = String> + '_ {
    contents.lines().filter_map(|line| serde_json::from_str::<String>(line).ok())
}

/// Appends one prompt to the log at `path` (one JSON string per line), creating it with
/// owner-only permissions. When the log grows past twice `limit` it is atomically
/// rewritten with only the newest `limit` entries.
pub fn append(path: &Path, entry: &str, limit: usize) -> io::Result<()> {
    let entry = entry.trim();
    if entry.is_empty() || entry.len() > MAX_HISTORY_ENTRY_BYTES {
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut line = serde_json::to_string(entry).map_err(io::Error::other)?;
    line.push('\n');
    let mut file = private_file(path, true)?;
    file.write_all(line.as_bytes())?;
    file.sync_data()?;
    drop(file);

    let limit = limit.max(1);
    let contents = fs::read_to_string(path)?;
    if contents.lines().count() > limit.saturating_mul(2) {
        let entries: Vec<String> = parse_log(&contents).collect();
        let keep = &entries[entries.len().saturating_sub(limit)..];
        let mut compacted = String::new();
        for entry in keep {
            compacted.push_str(&serde_json::to_string(entry).map_err(io::Error::other)?);
            compacted.push('\n');
        }
        let temporary = path.with_extension("jsonl.tmp");
        let mut file = private_file(&temporary, false)?;
        file.write_all(compacted.as_bytes())?;
        file.sync_data()?;
        drop(file);
        if let Err(error) = harness_core::replace_file(&temporary, path) {
            let _ = fs::remove_file(&temporary);
            return Err(error);
        }
    }
    Ok(())
}

fn private_file(path: &Path, append: bool) -> io::Result<fs::File> {
    let mut options = fs::OpenOptions::new();
    options.create(true);
    if append {
        options.append(true);
    } else {
        options.write(true).truncate(true);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // Prompts can contain secrets pasted by the user.
        options.mode(0o600);
    }
    options.open(path)
}

#[cfg(test)]
mod search_tests {
    use super::*;

    fn history() -> PromptHistory {
        PromptHistory::from_entries(
            ["fix the Parser", "run cargo test", "explain the parser error", "cargo fmt"]
                .map(str::to_owned),
            10,
        )
    }

    fn typed(search: &mut HistorySearch, history: &PromptHistory, text: &str) {
        for character in text.chars() {
            search.push(character, history);
        }
    }

    #[test]
    fn typing_narrows_from_the_newest_match_backwards() {
        let history = history();
        let mut search = HistorySearch::new("my draft");
        assert_eq!((search.matched(&history), search.is_failing()), (None, false));
        assert_eq!(search.draft(), "my draft");

        typed(&mut search, &history, "cargo");
        assert_eq!(search.matched(&history), Some("cargo fmt"));
        assert!(search.older(&history));
        assert_eq!(search.matched(&history), Some("run cargo test"));
        assert!(!search.older(&history), "nothing older matches");
        assert_eq!(search.matched(&history), Some("run cargo test"), "it stays on the oldest");

        // More typing keeps the current match when it still fits.
        typed(&mut search, &history, " t");
        assert_eq!((search.query(), search.matched(&history)), ("cargo t", Some("run cargo test")));
        assert!(!search.newer(&history) && !search.older(&history));
        search.pop(&history);
        search.pop(&history);
        assert_eq!(search.matched(&history), Some("cargo fmt"), "deleting searches afresh");
        assert!(search.older(&history) && search.newer(&history));
        assert_eq!(search.matched(&history), Some("cargo fmt"));
    }

    #[test]
    fn case_is_ignored_unless_the_query_has_capitals() {
        let history = history();
        let mut search = HistorySearch::new("");
        typed(&mut search, &history, "parser");
        assert_eq!(search.matched(&history), Some("explain the parser error"));
        assert!(search.older(&history));
        assert_eq!(search.matched(&history), Some("fix the Parser"));

        let mut exact = HistorySearch::new("");
        typed(&mut exact, &history, "Parser");
        assert_eq!(exact.matched(&history), Some("fix the Parser"));
        assert!(!exact.older(&history));
    }

    #[test]
    fn a_query_with_no_match_fails_without_losing_the_draft() {
        let history = history();
        let mut search = HistorySearch::new("draft");
        typed(&mut search, &history, "zzz");
        assert!(search.is_failing());
        assert_eq!(search.matched(&history), None);
        assert!(!search.older(&history) && !search.newer(&history));
        search.pop(&history);
        search.pop(&history);
        search.pop(&history);
        assert!(!search.is_failing(), "an empty query is not a failure");
        search.pop(&history);

        search.push('\u{1b}', &history);
        assert_eq!(search.query(), "", "control characters are not searched for");
        typed(&mut search, &history, &"x".repeat(MAX_SEARCH_QUERY_CHARS + 20));
        assert_eq!(search.query().chars().count(), MAX_SEARCH_QUERY_CHARS);
        let empty = PromptHistory::new(5);
        let mut nothing = HistorySearch::new("");
        nothing.push('a', &empty);
        assert!(nothing.is_failing());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> std::path::PathBuf {
        let directory = std::env::temp_dir().join(format!(
            "harness-tui-history-{name}-{}-{:x}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |elapsed| elapsed.as_nanos())
        ));
        fs::create_dir_all(&directory).unwrap();
        directory
    }

    #[test]
    fn navigation_walks_back_and_returns_to_the_draft() {
        let mut history = PromptHistory::from_entries(["one".to_owned(), "two".to_owned()], 10);
        assert_eq!(history.newer(), None);
        assert_eq!(history.older("draft"), Some("two"));
        assert!(history.is_navigating());
        assert_eq!(history.older("two"), Some("one"));
        assert_eq!(history.older("one"), None);
        assert_eq!(history.newer().as_deref(), Some("two"));
        assert_eq!(history.newer().as_deref(), Some("draft"));
        assert!(!history.is_navigating());
        assert_eq!(history.newer(), None);
    }

    #[test]
    fn empty_history_has_nothing_to_navigate() {
        let mut history = PromptHistory::default();
        assert_eq!(history.older("draft"), None);
        assert!(!history.is_navigating());
    }

    #[test]
    fn push_trims_deduplicates_bounds_and_resets_navigation() {
        let mut history = PromptHistory::new(2);
        assert!(history.push("  a  "));
        assert!(!history.push("a"));
        assert!(!history.push("   "));
        assert!(!history.push(&"x".repeat(MAX_HISTORY_ENTRY_BYTES + 1)));
        assert!(history.push("b"));
        history.older("");
        assert!(history.push("c"));
        assert!(!history.is_navigating());
        assert_eq!(history.entries(), ["b", "c"]);
        assert!(history.push("b"), "only consecutive duplicates are dropped");
    }

    #[test]
    fn persistence_round_trips_multiline_prompts() {
        let directory = temp_dir("roundtrip");
        let path = directory.join("nested").join(HISTORY_FILE_NAME);
        assert!(PromptHistory::load(&path, 10).unwrap().entries().is_empty());
        append(&path, "first", 10).unwrap();
        append(&path, "multi\nline \"quoted\" 界", 10).unwrap();
        append(&path, "   ", 10).unwrap();
        let history = PromptHistory::load(&path, 10).unwrap();
        assert_eq!(history.entries(), ["first", "multi\nline \"quoted\" 界"]);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        }
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn the_log_is_compacted_and_corrupt_lines_are_skipped() {
        let directory = temp_dir("compact");
        let path = directory.join(HISTORY_FILE_NAME);
        fs::write(&path, "not json\n\"kept\"\n{\"wrong\": 1}\n").unwrap();
        for index in 0..7 {
            append(&path, &format!("prompt {index}"), 3).unwrap();
        }
        let contents = fs::read_to_string(&path).unwrap();
        assert!(contents.lines().count() <= 6, "{contents}");
        assert!(!contents.contains("not json"));
        let history = PromptHistory::load(&path, 3).unwrap();
        assert_eq!(history.entries(), ["prompt 4", "prompt 5", "prompt 6"]);
        assert!(!path.with_extension("jsonl.tmp").exists());
        fs::remove_dir_all(directory).unwrap();
    }
}
