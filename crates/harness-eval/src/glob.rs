//! A minimal path glob for changed-file allow-lists.
//!
//! Patterns and paths use `/` separators. `*` matches within one path
//! component, `?` matches one character within a component, and `**` matches
//! any number of whole components (including none). Everything else is
//! literal. This is deliberately smaller than a shell glob: a verifier's
//! allow-list should be easy to read and impossible to misjudge.

use crate::EvalError;

/// Reject patterns that could never match a workspace-relative path.
pub(crate) fn validate(pattern: &str) -> Result<(), EvalError> {
    let invalid =
        |message: &str| Err(EvalError::invalid("glob pattern", format!("{pattern:?} {message}")));
    if pattern.is_empty() {
        return invalid("must not be empty");
    }
    if pattern.starts_with('/') || pattern.contains('\\') || pattern.contains('\0') {
        return invalid("must be a relative path with '/' separators");
    }
    for component in pattern.split('/') {
        if component.is_empty() || component == "." || component == ".." {
            return invalid("must not contain empty, '.' or '..' components");
        }
        if component.contains("**") && component != "**" {
            return invalid("may use '**' only as a whole path component");
        }
    }
    Ok(())
}

/// Whether the `/`-separated relative `path` matches `pattern`.
#[must_use]
pub(crate) fn matches(pattern: &str, path: &str) -> bool {
    let pattern: Vec<&str> = pattern.split('/').collect();
    let path: Vec<&str> = path.split('/').collect();
    match_components(&pattern, &path)
}

fn match_components(pattern: &[&str], path: &[&str]) -> bool {
    match pattern.split_first() {
        None => path.is_empty(),
        Some((&"**", rest)) => (0..=path.len()).any(|skip| match_components(rest, &path[skip..])),
        Some((first, rest)) => path.split_first().is_some_and(|(component, remaining)| {
            match_component(first.as_bytes(), component.as_bytes())
                && match_components(rest, remaining)
        }),
    }
}

/// Iterative wildcard match of one component with backtracking on `*`.
fn match_component(pattern: &[u8], text: &[u8]) -> bool {
    let (mut p, mut t) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    while t < text.len() {
        if p < pattern.len() && (pattern[p] == b'?' || pattern[p] == text[t]) {
            p += 1;
            t += 1;
        } else if p < pattern.len() && pattern[p] == b'*' {
            star = Some((p, t));
            p += 1;
        } else if let Some((star_p, star_t)) = star {
            p = star_p + 1;
            t = star_t + 1;
            star = Some((star_p, star_t + 1));
        } else {
            return false;
        }
    }
    pattern[p..].iter().all(|byte| *byte == b'*')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn literals_and_single_component_wildcards() {
        assert!(matches("src/lib.rs", "src/lib.rs"));
        assert!(!matches("src/lib.rs", "src/main.rs"));
        assert!(matches("src/*.rs", "src/lib.rs"));
        assert!(!matches("src/*.rs", "src/nested/lib.rs"));
        assert!(matches("*.md", "README.md"));
        assert!(!matches("*.md", "docs/README.md"));
        assert!(matches("file?.txt", "file1.txt"));
        assert!(!matches("file?.txt", "file12.txt"));
        assert!(matches("a*b*c", "aXXbYYc"));
        assert!(!matches("a*b*c", "aXXbYY"));
        assert!(matches("*", "anything"));
    }

    #[test]
    fn double_star_spans_whole_components() {
        assert!(matches("**", "a/b/c.txt"));
        assert!(matches("src/**", "src/a/b.rs"));
        assert!(matches("src/**", "src"));
        assert!(matches("**/*.rs", "lib.rs"));
        assert!(matches("**/*.rs", "a/b/lib.rs"));
        assert!(matches("src/**/mod.rs", "src/mod.rs"));
        assert!(matches("src/**/mod.rs", "src/a/b/mod.rs"));
        assert!(!matches("src/**/mod.rs", "lib/a/mod.rs"));
        assert!(!matches("src/**", "srcs/a.rs"));
    }

    #[test]
    fn invalid_patterns_are_rejected() {
        for pattern in ["", "/abs", "a//b", "../up", "a/./b", "a\\b", "a/**b"] {
            assert!(validate(pattern).is_err(), "{pattern:?} should be invalid");
        }
        for pattern in ["a", "a/b", "**", "**/a", "a/**/b", "*.rs", ".hidden/*"] {
            assert!(validate(pattern).is_ok(), "{pattern:?} should be valid");
        }
    }
}
