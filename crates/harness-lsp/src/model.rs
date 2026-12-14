//! Editor-agnostic results: absolute paths and one-based, character-counted
//! positions, ready to show to a model.

use std::{
    fmt,
    path::{Path, PathBuf},
};

use lsp_types::{DiagnosticSeverity, SymbolKind};
use serde::Serialize;

const MAX_MESSAGE_CHARS: usize = 300;

/// A one-based line and column. Columns count Unicode scalar values.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize)]
pub struct FilePosition {
    pub line: u32,
    pub column: u32,
}

impl FilePosition {
    #[must_use]
    pub fn new(line: u32, column: u32) -> Self {
        Self { line, column }
    }
}

/// How serious a diagnostic is. Ordered most severe first.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Severity {
    Error,
    Warning,
    Information,
    Hint,
}

impl Severity {
    /// Map a protocol severity. Servers may omit it; the specification leaves
    /// the interpretation to the client, and treating it as an error is the
    /// choice that never hides a problem.
    #[must_use]
    pub fn from_lsp(severity: Option<DiagnosticSeverity>) -> Self {
        match severity {
            Some(DiagnosticSeverity::WARNING) => Self::Warning,
            Some(DiagnosticSeverity::INFORMATION) => Self::Information,
            Some(DiagnosticSeverity::HINT) => Self::Hint,
            _ => Self::Error,
        }
    }

    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Error => "error",
            Self::Warning => "warning",
            Self::Information => "info",
            Self::Hint => "hint",
        }
    }

    /// Parse a user-facing severity name.
    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "error" | "errors" => Some(Self::Error),
            "warning" | "warnings" | "warn" => Some(Self::Warning),
            "information" | "info" => Some(Self::Information),
            "hint" | "hints" => Some(Self::Hint),
            _ => None,
        }
    }
}

impl fmt::Display for Severity {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// One diagnostic for a file on disk.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct FileDiagnostic {
    pub path: PathBuf,
    pub start: FilePosition,
    pub end: FilePosition,
    pub severity: Severity,
    /// The tool that produced it, e.g. `rustc` or `clippy`.
    pub source: Option<String>,
    pub code: Option<String>,
    pub message: String,
    /// Id of the language server that reported it.
    pub server: String,
}

impl FileDiagnostic {
    /// `path:line:col severity [source code] message`, on a single line.
    #[must_use]
    pub fn render(&self, workspace_root: &Path) -> String {
        let origin = match (&self.source, &self.code) {
            (Some(source), Some(code)) => format!(" [{source} {code}]"),
            (Some(only), None) | (None, Some(only)) => format!(" [{only}]"),
            (None, None) => String::new(),
        };
        format!(
            "{}:{}:{} {}{origin} {}",
            display_path(&self.path, workspace_root),
            self.start.line,
            self.start.column,
            self.severity,
            single_line(&self.message, MAX_MESSAGE_CHARS),
        )
    }

    /// Identity that survives the diagnostic moving to another line, used to
    /// tell new problems from ones that were already there.
    pub(crate) fn fingerprint(&self) -> (PathBuf, Option<String>, Option<String>, String) {
        (self.path.clone(), self.source.clone(), self.code.clone(), self.message.clone())
    }
}

/// A span in a file, with the source line it starts on when available.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct FileLocation {
    pub path: PathBuf,
    pub start: FilePosition,
    pub end: FilePosition,
    /// The trimmed text of the line at `start`.
    pub text: Option<String>,
}

impl FileLocation {
    /// `path:line:col`, followed by the source line when known.
    #[must_use]
    pub fn render(&self, workspace_root: &Path) -> String {
        let place = format!(
            "{}:{}:{}",
            display_path(&self.path, workspace_root),
            self.start.line,
            self.start.column
        );
        match &self.text {
            Some(text) if !text.is_empty() => format!("{place}  {}", single_line(text, 160)),
            _ => place,
        }
    }
}

/// A symbol from a document outline or a workspace query.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct SymbolEntry {
    pub name: String,
    /// Lower-case kind such as `function` or `struct`.
    pub kind: &'static str,
    pub container: Option<String>,
    pub detail: Option<String>,
    pub location: FileLocation,
    /// Nesting depth within a document outline; `0` for top-level symbols.
    pub depth: usize,
}

/// One replacement a rename would make.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct EditPreview {
    pub start: FilePosition,
    pub end: FilePosition,
    /// The text being replaced, when it lies on a single known line.
    pub old_text: Option<String>,
    pub new_text: String,
}

/// All replacements a rename would make in one file.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct FileEdits {
    pub path: PathBuf,
    pub edits: Vec<EditPreview>,
}

/// What a rename would change. Nothing has been written to disk.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize)]
pub struct RenamePreview {
    pub files: Vec<FileEdits>,
    /// File-level operations (create, rename, delete) the server also proposed.
    pub resource_operations: Vec<String>,
    /// Whether the preview was cut short by the result limit.
    pub truncated: bool,
}

impl RenamePreview {
    #[must_use]
    pub fn edit_count(&self) -> usize {
        self.files.iter().map(|file| file.edits.len()).sum()
    }
}

/// A code action a server offers for a range.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct CodeActionSummary {
    pub title: String,
    pub kind: Option<String>,
    pub preferred: bool,
}

/// `path` relative to the workspace root when inside it, absolute otherwise.
#[must_use]
pub fn display_path(path: &Path, workspace_root: &Path) -> String {
    path.strip_prefix(workspace_root).unwrap_or(path).display().to_string()
}

/// Collapse whitespace runs (including newlines) and cap the length.
pub(crate) fn single_line(text: &str, max_chars: usize) -> String {
    let mut collapsed = String::new();
    for word in text.split_whitespace() {
        if !collapsed.is_empty() {
            collapsed.push(' ');
        }
        collapsed.push_str(word);
    }
    if collapsed.chars().count() > max_chars {
        let mut shortened: String = collapsed.chars().take(max_chars.saturating_sub(1)).collect();
        shortened.push('…');
        return shortened;
    }
    collapsed
}

/// Join `lines`, stopping before `max_lines` or `max_bytes` is exceeded.
/// Returns the text and how many lines were left out.
pub(crate) fn bounded_lines<I>(lines: I, max_lines: usize, max_bytes: usize) -> (String, usize)
where
    I: IntoIterator<Item = String>,
{
    let mut output = String::new();
    let mut written = 0;
    let mut omitted = 0;
    for line in lines {
        let needed = line.len() + usize::from(!output.is_empty());
        if omitted > 0 || written >= max_lines || output.len() + needed > max_bytes {
            omitted += 1;
            continue;
        }
        if !output.is_empty() {
            output.push('\n');
        }
        output.push_str(&line);
        written += 1;
    }
    (output, omitted)
}

pub(crate) fn symbol_kind_name(kind: SymbolKind) -> &'static str {
    match kind {
        SymbolKind::FILE => "file",
        SymbolKind::MODULE => "module",
        SymbolKind::NAMESPACE => "namespace",
        SymbolKind::PACKAGE => "package",
        SymbolKind::CLASS => "class",
        SymbolKind::METHOD => "method",
        SymbolKind::PROPERTY => "property",
        SymbolKind::FIELD => "field",
        SymbolKind::CONSTRUCTOR => "constructor",
        SymbolKind::ENUM => "enum",
        SymbolKind::INTERFACE => "interface",
        SymbolKind::FUNCTION => "function",
        SymbolKind::VARIABLE => "variable",
        SymbolKind::CONSTANT => "constant",
        SymbolKind::STRING => "string",
        SymbolKind::NUMBER => "number",
        SymbolKind::BOOLEAN => "boolean",
        SymbolKind::ARRAY => "array",
        SymbolKind::OBJECT => "object",
        SymbolKind::KEY => "key",
        SymbolKind::NULL => "null",
        SymbolKind::ENUM_MEMBER => "enum-member",
        SymbolKind::STRUCT => "struct",
        SymbolKind::EVENT => "event",
        SymbolKind::OPERATOR => "operator",
        SymbolKind::TYPE_PARAMETER => "type-parameter",
        _ => "symbol",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn diagnostic(source: Option<&str>, code: Option<&str>, message: &str) -> FileDiagnostic {
        FileDiagnostic {
            path: PathBuf::from("/ws/src/lib.rs"),
            start: FilePosition::new(3, 5),
            end: FilePosition::new(3, 9),
            severity: Severity::Error,
            source: source.map(str::to_owned),
            code: code.map(str::to_owned),
            message: message.to_owned(),
            server: "rust-analyzer".to_owned(),
        }
    }

    #[test]
    fn diagnostics_render_as_compact_single_lines() {
        let root = Path::new("/ws");
        assert_eq!(
            diagnostic(Some("rustc"), Some("E0308"), "mismatched types\n  expected `u32`")
                .render(root),
            "src/lib.rs:3:5 error [rustc E0308] mismatched types expected `u32`"
        );
        assert_eq!(
            diagnostic(Some("ruff"), None, "unused import").render(root),
            "src/lib.rs:3:5 error [ruff] unused import"
        );
        assert_eq!(
            diagnostic(None, Some("2304"), "x").render(root),
            "src/lib.rs:3:5 error [2304] x"
        );
        assert_eq!(diagnostic(None, None, "x").render(root), "src/lib.rs:3:5 error x");
        // Outside the workspace the path stays absolute.
        assert!(diagnostic(None, None, "x").render(Path::new("/other")).starts_with("/ws/src"));
    }

    #[test]
    fn long_messages_are_shortened_on_character_boundaries() {
        let rendered = diagnostic(None, None, &"é".repeat(1000)).render(Path::new("/ws"));
        let message = rendered.rsplit(' ').next().unwrap();
        assert_eq!(message.chars().count(), MAX_MESSAGE_CHARS);
        assert!(message.ends_with('…'));
        assert_eq!(single_line("  a \n\t b  ", 10), "a b");
        assert_eq!(single_line("abcdef", 3), "ab…");
    }

    #[test]
    fn severities_map_order_and_parse() {
        assert_eq!(Severity::from_lsp(Some(DiagnosticSeverity::ERROR)), Severity::Error);
        assert_eq!(Severity::from_lsp(Some(DiagnosticSeverity::WARNING)), Severity::Warning);
        assert_eq!(
            Severity::from_lsp(Some(DiagnosticSeverity::INFORMATION)),
            Severity::Information
        );
        assert_eq!(Severity::from_lsp(Some(DiagnosticSeverity::HINT)), Severity::Hint);
        assert_eq!(Severity::from_lsp(None), Severity::Error);
        assert!(Severity::Error < Severity::Warning && Severity::Warning < Severity::Hint);
        assert_eq!(Severity::parse(" Warning "), Some(Severity::Warning));
        assert_eq!(Severity::parse("info"), Some(Severity::Information));
        assert_eq!(Severity::parse("fatal"), None);
        assert_eq!(Severity::Information.to_string(), "info");
    }

    #[test]
    fn locations_render_with_their_source_line() {
        let mut location = FileLocation {
            path: PathBuf::from("/ws/a.rs"),
            start: FilePosition::new(10, 4),
            end: FilePosition::new(10, 8),
            text: Some("pub fn   main() {".to_owned()),
        };
        assert_eq!(location.render(Path::new("/ws")), "a.rs:10:4  pub fn main() {");
        location.text = None;
        assert_eq!(location.render(Path::new("/ws")), "a.rs:10:4");
    }

    #[test]
    fn bounded_lines_respects_both_limits_and_counts_omissions() {
        let lines = || (1..=5).map(|n| format!("line{n}"));
        assert_eq!(
            bounded_lines(lines(), 10, 1000),
            ("line1\nline2\nline3\nline4\nline5".into(), 0)
        );
        assert_eq!(bounded_lines(lines(), 2, 1000), ("line1\nline2".into(), 3));
        // 11 bytes fit exactly two lines and the newline between them.
        assert_eq!(bounded_lines(lines(), 10, 11), ("line1\nline2".into(), 3));
        assert_eq!(bounded_lines(lines(), 10, 10), ("line1".into(), 4));
        assert_eq!(bounded_lines(lines(), 0, 1000), (String::new(), 5));
        // Once something is omitted, later shorter lines do not sneak in.
        let mixed = vec!["aaaa".to_owned(), "bbbbbbbbbbbb".to_owned(), "c".to_owned()];
        assert_eq!(bounded_lines(mixed, 10, 6), ("aaaa".into(), 2));
    }

    #[test]
    fn symbol_kinds_have_readable_names() {
        assert_eq!(symbol_kind_name(SymbolKind::FUNCTION), "function");
        assert_eq!(symbol_kind_name(SymbolKind::STRUCT), "struct");
        assert_eq!(symbol_kind_name(SymbolKind::ENUM_MEMBER), "enum-member");
        let unknown: SymbolKind = serde_json::from_str("99").unwrap();
        assert_eq!(symbol_kind_name(unknown), "symbol");
    }

    #[test]
    fn rename_previews_count_their_edits() {
        let edit = EditPreview {
            start: FilePosition::new(1, 1),
            end: FilePosition::new(1, 2),
            old_text: None,
            new_text: "x".to_owned(),
        };
        let preview = RenamePreview {
            files: vec![
                FileEdits { path: "/a".into(), edits: vec![edit.clone(), edit.clone()] },
                FileEdits { path: "/b".into(), edits: vec![edit] },
            ],
            ..Default::default()
        };
        assert_eq!(preview.edit_count(), 3);
        assert_eq!(RenamePreview::default().edit_count(), 0);
    }
}
