use std::{
    fmt,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};

/// Where an extension file came from. Later variants take precedence over
/// earlier ones when two definitions share a name.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Scope {
    /// Compiled into Harness.
    Builtin,
    /// The user's personal directory (usually `~/.harness`).
    User,
    /// The workspace being worked on.
    Project,
}

impl fmt::Display for Scope {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Builtin => "builtin",
            Self::User => "user",
            Self::Project => "project",
        })
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    /// Worth knowing, nothing was lost (for example a shadowed definition).
    Info,
    /// Something was skipped, truncated, or defaulted.
    Warning,
    /// A file could not be used at all.
    Error,
}

impl fmt::Display for Severity {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Info => "info",
            Self::Warning => "warning",
            Self::Error => "error",
        })
    }
}

/// A non-fatal problem found while loading extensions.
///
/// Loading never fails because of one bad file; the file is skipped (or partly
/// used) and a diagnostic says what happened and where.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Diagnostic {
    pub severity: Severity,
    /// The file the problem is in, when there is one.
    pub path: Option<PathBuf>,
    /// One-based line number inside `path`, when known.
    pub line: Option<usize>,
    pub message: String,
}

impl Diagnostic {
    #[must_use]
    pub fn new(severity: Severity, message: impl Into<String>) -> Self {
        Self { severity, path: None, line: None, message: message.into() }
    }

    #[must_use]
    pub fn info(path: impl AsRef<Path>, message: impl Into<String>) -> Self {
        Self::new(Severity::Info, message).with_path(path)
    }

    #[must_use]
    pub fn warning(path: impl AsRef<Path>, message: impl Into<String>) -> Self {
        Self::new(Severity::Warning, message).with_path(path)
    }

    #[must_use]
    pub fn error(path: impl AsRef<Path>, message: impl Into<String>) -> Self {
        Self::new(Severity::Error, message).with_path(path)
    }

    #[must_use]
    pub fn with_path(mut self, path: impl AsRef<Path>) -> Self {
        self.path = Some(path.as_ref().to_path_buf());
        self
    }

    #[must_use]
    pub fn with_line(mut self, line: usize) -> Self {
        self.line = Some(line);
        self
    }
}

impl fmt::Display for Diagnostic {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}: ", self.severity)?;
        if let Some(path) = &self.path {
            write!(formatter, "{}", path.display())?;
            if let Some(line) = self.line {
                write!(formatter, ":{line}")?;
            }
            formatter.write_str(": ")?;
        }
        formatter.write_str(&self.message)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn displays_location_when_known() {
        let diagnostic = Diagnostic::error("a/SKILL.md", "missing name").with_line(3);
        assert_eq!(diagnostic.to_string(), "error: a/SKILL.md:3: missing name");
        assert_eq!(
            Diagnostic::new(Severity::Info, "nothing to load").to_string(),
            "info: nothing to load"
        );
    }

    #[test]
    fn project_scope_outranks_user_and_builtin() {
        assert!(Scope::Project > Scope::User);
        assert!(Scope::User > Scope::Builtin);
    }
}
