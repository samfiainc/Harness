//! Tolerant front-matter parser for markdown extension files.
//!
//! Skills, commands, and agents are markdown files that may begin with a block
//! of `key: value` metadata between two `---` lines. Real-world files are not
//! strict YAML (unquoted values routinely contain `: `), so this is a small
//! purpose-built parser for the YAML subset those files use rather than a YAML
//! implementation. It accepts:
//!
//! - plain, single-quoted, and double-quoted scalars, with `# comments`;
//! - plain scalars continued on indented lines;
//! - inline lists (`[a, "b c"]`) and block lists (`- a`);
//! - literal (`|`) and folded (`>`) block scalars;
//! - nested mappings, kept as raw text for callers that understand them.
//!
//! Every error carries the file and the one-based line it was found on.

use std::path::{Path, PathBuf};

use thiserror::Error;

/// Largest front-matter block accepted, in bytes.
pub const MAX_FRONT_MATTER_BYTES: usize = 16 * 1024;
/// Largest front-matter block accepted, in lines.
pub const MAX_FRONT_MATTER_LINES: usize = 256;

/// A markdown file split into metadata and body.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Document {
    pub front_matter: FrontMatter,
    /// Everything after the closing delimiter, with leading blank lines removed.
    pub body: String,
    /// One-based line of the file on which `body` starts.
    pub body_line: usize,
    /// Recoverable oddities, such as a repeated key.
    pub warnings: Vec<FrontMatterWarning>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FrontMatterWarning {
    pub line: usize,
    pub message: String,
}

/// One front-matter value.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Value {
    Scalar(String),
    List(Vec<String>),
    /// A nested mapping, preserved as dedented source text.
    Nested(String),
}

/// Ordered front-matter entries.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct FrontMatter {
    entries: Vec<Entry>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct Entry {
    key: String,
    line: usize,
    value: Value,
}

impl FrontMatter {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Keys in file order.
    pub fn keys(&self) -> impl Iterator<Item = &str> {
        self.entries.iter().map(|entry| entry.key.as_str())
    }

    #[must_use]
    pub fn get(&self, key: &str) -> Option<&Value> {
        self.entries.iter().find(|entry| entry.key == key).map(|entry| &entry.value)
    }

    /// One-based line a key was defined on.
    #[must_use]
    pub fn line(&self, key: &str) -> Option<usize> {
        self.entries.iter().find(|entry| entry.key == key).map(|entry| entry.line)
    }

    /// A non-empty scalar value.
    #[must_use]
    pub fn string(&self, key: &str) -> Option<&str> {
        match self.get(key)? {
            Value::Scalar(value) if !value.trim().is_empty() => Some(value.trim()),
            _ => None,
        }
    }

    /// A list value. A scalar is split on commas that are not inside
    /// parentheses, so `Read, Bash(git add:*, git commit:*)` yields two items.
    #[must_use]
    pub fn list(&self, key: &str) -> Option<Vec<String>> {
        match self.get(key)? {
            Value::List(items) => Some(items.clone()),
            Value::Scalar(value) => Some(split_list(value)),
            Value::Nested(_) => None,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Error)]
#[error("{}:{line}: {kind}", path.display())]
pub struct FrontMatterError {
    pub path: PathBuf,
    /// One-based line number.
    pub line: usize,
    pub kind: FrontMatterErrorKind,
}

#[derive(Clone, Debug, Eq, PartialEq, Error)]
pub enum FrontMatterErrorKind {
    #[error("front matter opened with `---` is never closed")]
    Unterminated,
    #[error(
        "front matter exceeds {MAX_FRONT_MATTER_BYTES} bytes or {MAX_FRONT_MATTER_LINES} lines"
    )]
    TooLarge,
    #[error("expected `key: value`, found `{0}`")]
    ExpectedKey(String),
    #[error("unexpected indentation; this line does not continue any key")]
    UnexpectedIndent,
    #[error("quoted value is missing its closing {0}")]
    UnterminatedQuote(char),
    #[error("inline list is missing its closing `]`")]
    UnterminatedList,
    #[error("unexpected text after the closing quote: `{0}`")]
    TrailingText(String),
}

/// Split `source` into front matter and body. `path` is used only in errors.
///
/// A file that does not start with a `---` line has no front matter and is all
/// body.
pub fn parse(path: impl AsRef<Path>, source: &str) -> Result<Document, FrontMatterError> {
    let path = path.as_ref();
    let source = source.strip_prefix('\u{feff}').unwrap_or(source);
    let lines: Vec<&str> = source.lines().collect();
    if lines.first().map(|line| line.trim_end()) != Some("---") {
        return Ok(body_document(FrontMatter::default(), &lines, 0, Vec::new()));
    }
    let fail = |line: usize, kind| FrontMatterError { path: path.to_path_buf(), line, kind };

    let mut close = None;
    let mut bytes = 0_usize;
    for (index, line) in lines.iter().enumerate().skip(1) {
        if matches!(line.trim_end(), "---" | "...") {
            close = Some(index);
            break;
        }
        bytes += line.len() + 1;
        if index > MAX_FRONT_MATTER_LINES || bytes > MAX_FRONT_MATTER_BYTES {
            return Err(fail(index + 1, FrontMatterErrorKind::TooLarge));
        }
    }
    let close = close.ok_or_else(|| fail(1, FrontMatterErrorKind::Unterminated))?;

    let mut parser = Parser { lines: &lines[..close], position: 1, warnings: Vec::new() };
    let front_matter = parser.parse().map_err(|(line, kind)| fail(line, kind))?;
    Ok(body_document(front_matter, &lines, close + 1, parser.warnings))
}

fn body_document(
    front_matter: FrontMatter,
    lines: &[&str],
    mut start: usize,
    warnings: Vec<FrontMatterWarning>,
) -> Document {
    while lines.get(start).is_some_and(|line| line.trim().is_empty()) {
        start += 1;
    }
    let mut body = lines.get(start..).unwrap_or_default().join("\n");
    if !body.is_empty() {
        body.push('\n');
    }
    Document { front_matter, body, body_line: start + 1, warnings }
}

type ParseFailure = (usize, FrontMatterErrorKind);

struct Parser<'a> {
    lines: &'a [&'a str],
    /// Index into `lines` of the next unread line.
    position: usize,
    warnings: Vec<FrontMatterWarning>,
}

impl Parser<'_> {
    fn parse(&mut self) -> Result<FrontMatter, ParseFailure> {
        let mut front_matter = FrontMatter::default();
        while let Some(raw) = self.lines.get(self.position).copied() {
            let number = self.position + 1;
            self.position += 1;
            if is_skippable(raw) {
                continue;
            }
            if indent_of(raw) > 0 {
                return Err((number, FrontMatterErrorKind::UnexpectedIndent));
            }
            let line = raw.trim_end();
            let Some((key, rest)) = split_key(line) else {
                return Err((number, FrontMatterErrorKind::ExpectedKey(line.to_owned())));
            };
            let value = self.value(rest.trim(), number)?;
            if front_matter.get(key).is_some() {
                self.warnings.push(FrontMatterWarning {
                    line: number,
                    message: format!("duplicate key `{key}` ignored; the first definition wins"),
                });
            } else {
                front_matter.entries.push(Entry { key: key.to_owned(), line: number, value });
            }
        }
        Ok(front_matter)
    }

    fn value(&mut self, rest: &str, number: usize) -> Result<Value, ParseFailure> {
        let uncommented = strip_comment(rest);
        if uncommented.is_empty() {
            return Ok(self.block_value());
        }
        if let Some(style) = block_scalar_style(uncommented) {
            return Ok(Value::Scalar(self.block_scalar(style)));
        }
        if rest.starts_with('[') {
            let inner = uncommented
                .strip_prefix('[')
                .and_then(|inner| inner.strip_suffix(']'))
                .ok_or((number, FrontMatterErrorKind::UnterminatedList))?;
            return split_inline_list(inner, number).map(Value::List);
        }
        if rest.starts_with(['"', '\'']) {
            return quoted(rest, number).map(Value::Scalar);
        }
        // A plain scalar may continue on following, more-indented lines.
        let mut scalar = uncommented.to_owned();
        while let Some(next) = self.lines.get(self.position).copied() {
            if next.trim().is_empty() || indent_of(next) == 0 {
                break;
            }
            self.position += 1;
            let continuation = strip_comment(next.trim());
            if !continuation.is_empty() {
                scalar.push(' ');
                scalar.push_str(continuation);
            }
        }
        Ok(Value::Scalar(scalar))
    }

    /// The value of a key with nothing after its colon: a block list, a nested
    /// mapping, or the empty scalar.
    fn block_value(&mut self) -> Value {
        let mut block = Vec::new();
        let mut lookahead = self.position;
        while let Some(next) = self.lines.get(lookahead).copied() {
            let is_item = next.starts_with("- ") || next.trim_end() == "-";
            if !(next.trim().is_empty() || indent_of(next) > 0 || is_item) {
                break;
            }
            block.push(next);
            lookahead += 1;
        }
        while block.last().is_some_and(|line| line.trim().is_empty()) {
            block.pop();
            lookahead -= 1;
        }
        let content: Vec<&str> = block.iter().copied().filter(|line| !is_skippable(line)).collect();
        if content.is_empty() {
            return Value::Scalar(String::new());
        }
        self.position = lookahead;
        if content.iter().all(|line| line.trim_start().starts_with('-')) {
            let items = content
                .iter()
                .map(|line| {
                    let item = line.trim_start().trim_start_matches('-').trim();
                    unquote_lenient(strip_comment(item))
                })
                .filter(|item| !item.is_empty())
                .collect();
            return Value::List(items);
        }
        Value::Nested(dedent(&block))
    }

    fn block_scalar(&mut self, style: BlockStyle) -> String {
        let mut block = Vec::new();
        while let Some(next) = self.lines.get(self.position).copied() {
            if !(next.trim().is_empty() || indent_of(next) > 0) {
                break;
            }
            block.push(next);
            self.position += 1;
        }
        while block.last().is_some_and(|line| line.trim().is_empty()) {
            block.pop();
        }
        let dedented = dedent(&block);
        match style {
            BlockStyle::Literal => dedented,
            BlockStyle::Folded => {
                let mut folded = String::new();
                for paragraph in dedented.split("\n\n") {
                    if !folded.is_empty() {
                        folded.push('\n');
                    }
                    folded.push_str(&paragraph.split_whitespace().collect::<Vec<_>>().join(" "));
                }
                folded
            }
        }
    }
}

#[derive(Clone, Copy)]
enum BlockStyle {
    Literal,
    Folded,
}

fn block_scalar_style(value: &str) -> Option<BlockStyle> {
    match value {
        "|" | "|-" | "|+" => Some(BlockStyle::Literal),
        ">" | ">-" | ">+" => Some(BlockStyle::Folded),
        _ => None,
    }
}

fn is_skippable(line: &str) -> bool {
    let trimmed = line.trim();
    trimmed.is_empty() || trimmed.starts_with('#')
}

fn indent_of(line: &str) -> usize {
    line.len() - line.trim_start_matches([' ', '\t']).len()
}

fn dedent(lines: &[&str]) -> String {
    let indent = lines
        .iter()
        .filter(|line| !line.trim().is_empty())
        .map(|line| indent_of(line))
        .min()
        .unwrap_or(0);
    lines
        .iter()
        .map(|line| line.get(indent..).unwrap_or("").trim_end())
        .collect::<Vec<_>>()
        .join("\n")
}

/// Split `key: rest` at the first colon that ends the key.
fn split_key(line: &str) -> Option<(&str, &str)> {
    let colon = line.find(':')?;
    let (key, rest) = (line[..colon].trim(), &line[colon + 1..]);
    let valid_key = !key.is_empty()
        && !key.starts_with('-')
        && key.chars().all(|c| c.is_alphanumeric() || matches!(c, '_' | '-' | '.' | ' '));
    (valid_key && (rest.is_empty() || rest.starts_with([' ', '\t']))).then_some((key, rest))
}

/// Remove a trailing ` # comment` from an unquoted value.
fn strip_comment(value: &str) -> &str {
    if value.starts_with('#') {
        return "";
    }
    match value.find(" #") {
        Some(index) => value[..index].trim_end(),
        None => value.trim_end(),
    }
}

fn quoted(rest: &str, number: usize) -> Result<String, ParseFailure> {
    let (value, tail) = read_quoted(rest)
        .ok_or_else(|| (number, FrontMatterErrorKind::UnterminatedQuote(first_char(rest))))?;
    let tail = tail.trim();
    if !(tail.is_empty() || tail.starts_with('#')) {
        return Err((number, FrontMatterErrorKind::TrailingText(tail.to_owned())));
    }
    Ok(value)
}

fn first_char(value: &str) -> char {
    value.chars().next().unwrap_or('"')
}

/// Read one quoted scalar from the start of `input`, returning it unescaped
/// together with the text that follows the closing quote.
fn read_quoted(input: &str) -> Option<(String, &str)> {
    let quote = input.chars().next().filter(|c| matches!(c, '"' | '\''))?;
    let mut value = String::new();
    let mut chars = input.char_indices().skip(1).peekable();
    while let Some((index, c)) = chars.next() {
        if quote == '\'' && c == '\'' {
            if chars.peek().is_some_and(|(_, next)| *next == '\'') {
                chars.next();
                value.push('\'');
                continue;
            }
            return Some((value, &input[index + 1..]));
        }
        if quote == '"' && c == '"' {
            return Some((value, &input[index + 1..]));
        }
        if quote == '"' && c == '\\' {
            match chars.next()?.1 {
                'n' => value.push('\n'),
                't' => value.push('\t'),
                'r' => value.push('\r'),
                '0' => value.push('\0'),
                other => value.push(other),
            }
            continue;
        }
        value.push(c);
    }
    None
}

/// Strip matching quotes when the whole value is one quoted scalar; otherwise
/// return the value unchanged.
fn unquote_lenient(value: &str) -> String {
    match read_quoted(value) {
        Some((unquoted, tail)) if tail.trim().is_empty() => unquoted,
        _ => value.trim().to_owned(),
    }
}

fn split_inline_list(inner: &str, number: usize) -> Result<Vec<String>, ParseFailure> {
    let mut items = Vec::new();
    let mut rest = inner.trim();
    while !rest.is_empty() {
        if rest.starts_with(['"', '\'']) {
            let (value, tail) = read_quoted(rest).ok_or_else(|| {
                (number, FrontMatterErrorKind::UnterminatedQuote(first_char(rest)))
            })?;
            items.push(value);
            let tail = tail.trim_start();
            rest = match tail.strip_prefix(',') {
                Some(after) => after.trim_start(),
                None if tail.is_empty() => tail,
                None => return Err((number, FrontMatterErrorKind::TrailingText(tail.to_owned()))),
            };
        } else {
            let end = top_level_comma(rest).unwrap_or(rest.len());
            let item = rest[..end].trim();
            if !item.is_empty() {
                items.push(item.to_owned());
            }
            rest = rest.get(end + 1..).unwrap_or("").trim_start();
        }
    }
    Ok(items)
}

/// Byte index of the first comma that is not nested in parentheses.
fn top_level_comma(value: &str) -> Option<usize> {
    let mut depth = 0_usize;
    for (index, c) in value.char_indices() {
        match c {
            '(' => depth += 1,
            ')' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => return Some(index),
            _ => {}
        }
    }
    None
}

fn split_list(value: &str) -> Vec<String> {
    let mut items = Vec::new();
    let mut rest = value;
    loop {
        let end = top_level_comma(rest).unwrap_or(rest.len());
        let item = rest[..end].trim();
        if !item.is_empty() {
            items.push(item.to_owned());
        }
        match rest.get(end + 1..) {
            Some(after) => rest = after,
            None => return items,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn doc(source: &str) -> Document {
        parse("test.md", source).unwrap()
    }

    fn error(source: &str) -> FrontMatterError {
        parse("dir/test.md", source).unwrap_err()
    }

    #[test]
    fn file_without_front_matter_is_all_body() {
        let document = doc("# Title\n\ntext\n");
        assert!(document.front_matter.is_empty());
        assert_eq!(document.body, "# Title\n\ntext\n");
        assert_eq!(document.body_line, 1);
        assert_eq!(doc(""), Document { body_line: 1, ..Document::default() });
    }

    #[test]
    fn parses_scalars_and_reports_lines() {
        let document =
            doc("---\nname: review\n# comment\ndescription: Use when: reviewing code # trailing\n\
             model: \"opus\" # why\nhint: 'it''s'\n---\n\n\nBody\n");
        let front = &document.front_matter;
        assert_eq!(front.string("name"), Some("review"));
        assert_eq!(front.string("description"), Some("Use when: reviewing code"));
        assert_eq!(front.string("model"), Some("opus"));
        assert_eq!(front.string("hint"), Some("it's"));
        assert_eq!(front.line("description"), Some(4));
        assert_eq!(front.keys().collect::<Vec<_>>(), ["name", "description", "model", "hint"]);
        assert_eq!(document.body, "Body\n");
        assert_eq!(document.body_line, 10);
    }

    #[test]
    fn tolerates_bom_crlf_and_dot_terminator() {
        let document = doc("\u{feff}---\r\nname: a\r\n...\r\nBody\r\n");
        assert_eq!(document.front_matter.string("name"), Some("a"));
        assert_eq!(document.body, "Body\n");
    }

    #[test]
    fn double_quoted_escapes_are_decoded() {
        let document = doc("---\na: \"x\\ny \\\"q\\\" # not a comment\"\n---\n");
        assert_eq!(document.front_matter.string("a"), Some("x\ny \"q\" # not a comment"));
    }

    #[test]
    fn parses_inline_and_block_lists() {
        let document = doc(
            "---\ninline: [read_file, \"a, b\", Bash(git add:*, git commit:*)]\nblock:\n  - one\n  \
             - 'two'\n  # skipped\n  - three # c\nflush:\n- x\n- y\nempty: []\n---\n",
        );
        let front = &document.front_matter;
        assert_eq!(
            front.list("inline").unwrap(),
            ["read_file", "a, b", "Bash(git add:*, git commit:*)"]
        );
        assert_eq!(front.list("block").unwrap(), ["one", "two", "three"]);
        assert_eq!(front.list("flush").unwrap(), ["x", "y"]);
        assert_eq!(front.list("empty").unwrap(), Vec::<String>::new());
        assert_eq!(front.string("block"), None);
    }

    #[test]
    fn scalar_lists_split_on_top_level_commas() {
        let document = doc("---\ntools: Read, Bash(git add:*, git commit:*),, Grep\n---\n");
        assert_eq!(
            document.front_matter.list("tools").unwrap(),
            ["Read", "Bash(git add:*, git commit:*)", "Grep"]
        );
        assert_eq!(document.front_matter.list("missing"), None);
    }

    #[test]
    fn parses_block_scalars_and_continuations() {
        let document = doc(
            "---\nliteral: |\n  line one\n    indented\n\n  line three\nfolded: >-\n  wraps\n  \
             around\n\n  next\nplain: starts here\n  and continues\nlast: z\n---\n",
        );
        let front = &document.front_matter;
        assert_eq!(front.string("literal"), Some("line one\n  indented\n\nline three"));
        assert_eq!(front.string("folded"), Some("wraps around\nnext"));
        assert_eq!(front.string("plain"), Some("starts here and continues"));
        assert_eq!(front.string("last"), Some("z"));
    }

    #[test]
    fn nested_mappings_are_kept_raw_and_empty_values_are_absent() {
        let document =
            doc("---\nmetadata:\n  author: me\n  tags:\n    - a\nempty:\nname: n\n---\n");
        let front = &document.front_matter;
        assert_eq!(front.get("metadata"), Some(&Value::Nested("author: me\ntags:\n  - a".into())));
        assert_eq!(front.list("metadata"), None);
        assert_eq!(front.get("empty"), Some(&Value::Scalar(String::new())));
        assert_eq!(front.string("empty"), None);
        assert_eq!(front.string("name"), Some("n"));
    }

    #[test]
    fn duplicate_keys_warn_and_keep_the_first() {
        let document = doc("---\nname: a\nname: b\n---\n");
        assert_eq!(document.front_matter.string("name"), Some("a"));
        assert_eq!(document.warnings.len(), 1);
        assert_eq!(document.warnings[0].line, 3);
    }

    #[test]
    fn errors_name_the_file_and_line() {
        let unterminated = error("---\nname: a\nbody without close\n");
        assert_eq!(unterminated.kind, FrontMatterErrorKind::Unterminated);
        assert_eq!(unterminated.line, 1);
        assert!(unterminated.to_string().starts_with("dir/test.md:1: "));

        let bad = error("---\nname: a\nthis is not a pair\n---\n");
        assert_eq!(
            (bad.line, &bad.kind),
            (3, &FrontMatterErrorKind::ExpectedKey("this is not a pair".into()))
        );

        assert_eq!(error("---\n  floating: x\n---\n").kind, FrontMatterErrorKind::UnexpectedIndent);
        let quote = error("---\na: ok\nb: \"open\n---\n");
        assert_eq!((quote.line, quote.kind), (3, FrontMatterErrorKind::UnterminatedQuote('"')));
        assert_eq!(error("---\na: [x, y\n---\n").kind, FrontMatterErrorKind::UnterminatedList);
        assert_eq!(
            error("---\na: 'x' y\n---\n").kind,
            FrontMatterErrorKind::TrailingText("y".into())
        );
        assert_eq!(
            error("---\na: ['x' y]\n---\n").kind,
            FrontMatterErrorKind::TrailingText("y".into())
        );
    }

    #[test]
    fn oversized_front_matter_is_rejected() {
        let many = format!("---\n{}---\n", "k: v\n".repeat(MAX_FRONT_MATTER_LINES + 1));
        assert_eq!(error(&many).kind, FrontMatterErrorKind::TooLarge);
        let wide = format!("---\nk: {}\n---\n", "x".repeat(MAX_FRONT_MATTER_BYTES));
        assert_eq!(error(&wide).kind, FrontMatterErrorKind::TooLarge);
    }

    #[test]
    fn urls_and_times_in_values_are_not_keys() {
        let document = doc("---\nurl: https://example.com/a#frag\n---\n");
        assert_eq!(document.front_matter.string("url"), Some("https://example.com/a#frag"));
        assert_eq!(
            error("---\nhttps://example.com\n---\n").kind,
            FrontMatterErrorKind::ExpectedKey("https://example.com".into())
        );
    }
}
