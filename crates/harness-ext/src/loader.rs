//! Shared plumbing for loaders of markdown definition files.

use std::path::{Path, PathBuf};

use crate::{
    Diagnostic, Scope,
    frontmatter::{self, Document},
    fsutil::{self, read_bounded},
};

/// A directory that definitions are discovered in.
#[derive(Clone, Debug)]
pub(crate) struct SearchRoot {
    pub scope: Scope,
    /// The directory holding the definitions.
    pub directory: PathBuf,
    /// The directory every definition must canonically stay inside, when the
    /// root is confined. Project roots are confined to the workspace so that a
    /// cloned repository cannot pull outside files into a prompt via symlinks;
    /// the user's own directory may link anywhere.
    pub confine_to: Option<PathBuf>,
}

impl SearchRoot {
    pub fn project(workspace: &Path, relative: &str) -> Self {
        Self {
            scope: Scope::Project,
            directory: workspace.join(relative),
            confine_to: Some(workspace.to_path_buf()),
        }
    }

    pub fn user(user_dir: &Path, relative: &str) -> Self {
        Self { scope: Scope::User, directory: user_dir.join(relative), confine_to: None }
    }

    /// Whether `path` may be read under this root's confinement. Reports a
    /// diagnostic and returns false when it may not.
    pub fn admits(&self, path: &Path, diagnostics: &mut Vec<Diagnostic>) -> bool {
        let Some(root) = &self.confine_to else { return true };
        let inside = match (dunce::canonicalize(root), dunce::canonicalize(path)) {
            (Ok(root), Ok(path)) => path.starts_with(root),
            _ => false,
        };
        if !inside {
            diagnostics.push(Diagnostic::error(
                path,
                format!("skipped: resolves outside the workspace {}", root.display()),
            ));
        }
        inside
    }
}

/// Read and split a markdown definition, reporting problems as diagnostics.
///
/// Returns `None` when the file cannot be used at all. The boolean reports
/// whether the file was cut at `limit`.
pub(crate) fn read_document(
    path: &Path,
    limit: usize,
    diagnostics: &mut Vec<Diagnostic>,
) -> Option<(Document, bool)> {
    let read = match read_bounded(path, limit) {
        Ok(read) => read,
        Err(error) => {
            diagnostics.push(Diagnostic::error(path, format!("cannot read file: {error}")));
            return None;
        }
    };
    let document = match frontmatter::parse(path, &read.text) {
        Ok(document) => document,
        Err(error) => {
            diagnostics.push(Diagnostic::error(path, error.kind.to_string()).with_line(error.line));
            return None;
        }
    };
    for warning in &document.warnings {
        diagnostics.push(Diagnostic::warning(path, &warning.message).with_line(warning.line));
    }
    if read.truncated {
        diagnostics
            .push(Diagnostic::warning(path, format!("file truncated to the first {limit} bytes")));
    }
    Some((document, read.truncated))
}

/// Entries of `directory` in name order, reporting I/O problems and overflow.
pub(crate) fn list(
    directory: &Path,
    limit: usize,
    diagnostics: &mut Vec<Diagnostic>,
) -> Vec<PathBuf> {
    match fsutil::sorted_entries(directory, limit) {
        Ok((entries, truncated)) => {
            if truncated {
                diagnostics.push(Diagnostic::warning(
                    directory,
                    format!("directory has more than {limit} entries; the rest were ignored"),
                ));
            }
            entries
        }
        Err(error) => {
            diagnostics
                .push(Diagnostic::error(directory, format!("cannot list directory: {error}")));
            Vec::new()
        }
    }
}

/// Whether `name` is a usable identifier: lowercase ASCII letters, digits, `-`
/// and `_`, starting with a letter or digit, at most `max` bytes.
pub(crate) fn is_valid_name(name: &str, max: usize) -> bool {
    !name.is_empty()
        && name.len() <= max
        && name.starts_with(|c: char| c.is_ascii_lowercase() || c.is_ascii_digit())
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '-' | '_'))
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    #[test]
    fn names_are_lowercase_identifiers() {
        assert!(is_valid_name("code-review_2", 64));
        assert!(!is_valid_name("", 64));
        assert!(!is_valid_name("-x", 64));
        assert!(!is_valid_name("Has Space", 64));
        assert!(!is_valid_name("toolong", 3));
    }

    #[test]
    fn unreadable_and_malformed_files_become_diagnostics() {
        let temp = tempfile::tempdir().unwrap();
        let mut diagnostics = Vec::new();
        assert!(read_document(&temp.path().join("missing.md"), 64, &mut diagnostics).is_none());
        let bad = temp.path().join("bad.md");
        fs::write(&bad, "---\nname: a\n").unwrap();
        assert!(read_document(&bad, 64, &mut diagnostics).is_none());
        assert_eq!(diagnostics.len(), 2);
        assert_eq!(diagnostics[1].line, Some(1));

        let long = temp.path().join("long.md");
        fs::write(&long, "---\na: b\na: c\n---\nbody body body").unwrap();
        let (document, truncated) = read_document(&long, 20, &mut diagnostics).unwrap();
        assert!(truncated);
        assert_eq!(document.front_matter.string("a"), Some("b"));
        assert_eq!(diagnostics.len(), 4);
    }
}
