//! A small, dependency-free syntax highlighter for fenced code blocks.
//!
//! It is a line-oriented lexer with just enough state to carry block comments and
//! multi-line strings across lines. It never fails: unknown input degrades to plain text.

use crate::Theme;

/// Semantic classes the lexer assigns; the theme maps each one to a style.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum TokenKind {
    Plain,
    Keyword,
    String,
    Comment,
    Number,
    Type,
    Function,
    Key,
    Punctuation,
    Added,
    Removed,
    Hunk,
    Meta,
}

impl TokenKind {
    /// The style for this token, layered over the code block's base style.
    #[must_use]
    pub(crate) fn style(self, theme: &Theme) -> ratatui::style::Style {
        let base = theme.code_block;
        match self {
            Self::Plain => base,
            Self::Keyword => base.patch(theme.syntax_keyword),
            Self::String => base.patch(theme.syntax_string),
            Self::Comment => base.patch(theme.syntax_comment),
            Self::Number => base.patch(theme.syntax_number),
            Self::Type => base.patch(theme.syntax_type),
            Self::Function => base.patch(theme.syntax_function),
            Self::Key => base.patch(theme.syntax_key),
            Self::Punctuation => base.patch(theme.syntax_punctuation),
            Self::Added => theme.diff_added,
            Self::Removed => theme.diff_removed,
            Self::Hunk => base.patch(theme.diff_hunk),
            Self::Meta => base.patch(theme.diff_meta),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Language {
    Rust,
    Python,
    JavaScript,
    Go,
    Json,
    Toml,
    Yaml,
    Bash,
    Diff,
}

impl Language {
    /// Maps a fence info string (`rust`, `ts`, `sh`, …) to a supported language.
    #[must_use]
    pub(crate) fn from_label(label: &str) -> Option<Self> {
        let label = label.trim().to_ascii_lowercase();
        // Info strings may carry attributes: "rust,ignore", "js title=x", "{.python}".
        let name = label
            .trim_start_matches(['{', '.'])
            .split(|character: char| {
                !(character.is_ascii_alphanumeric() || "+#-_".contains(character))
            })
            .next()
            .unwrap_or("");
        Some(match name {
            "rust" | "rs" => Self::Rust,
            "python" | "py" | "python3" => Self::Python,
            "javascript" | "js" | "jsx" | "mjs" | "cjs" | "typescript" | "ts" | "tsx" => {
                Self::JavaScript
            }
            "go" | "golang" => Self::Go,
            "json" | "jsonc" | "json5" => Self::Json,
            "toml" => Self::Toml,
            "yaml" | "yml" => Self::Yaml,
            "bash" | "sh" | "shell" | "zsh" | "console" | "fish" => Self::Bash,
            "diff" | "patch" => Self::Diff,
            _ => return None,
        })
    }

    /// Guesses a language from a file name, for tool output and diffs.
    #[must_use]
    pub(crate) fn from_path(path: &str) -> Option<Self> {
        let name = path.rsplit(['/', '\\']).next().unwrap_or(path);
        match name {
            "Cargo.lock" => return Some(Self::Toml),
            "Dockerfile" | "Makefile" => return Some(Self::Bash),
            _ => {}
        }
        Self::from_label(name.rsplit_once('.')?.1)
    }

    fn spec(self) -> &'static Spec {
        match self {
            Self::Rust => &RUST,
            Self::Python => &PYTHON,
            Self::JavaScript => &JAVASCRIPT,
            Self::Go => &GO,
            Self::Json => &JSON,
            Self::Toml => &TOML,
            Self::Yaml => &YAML,
            Self::Bash => &BASH,
            Self::Diff => &DIFF,
        }
    }
}

struct Spec {
    keywords: &'static [&'static str],
    types: &'static [&'static str],
    line_comments: &'static [&'static str],
    block_comment: Option<(&'static str, &'static str)>,
    nested_comments: bool,
    /// String delimiters, longest first.
    strings: &'static [&'static str],
    /// Delimiters whose strings may continue on following lines.
    multiline_strings: &'static [&'static str],
    /// `'a` is a lifetime rather than an unterminated character literal.
    lifetimes: bool,
    capitalized_types: bool,
    /// An identifier or string directly before this character is a key (`"a": 1`, `a = 1`).
    key_before: Option<char>,
    /// Extra characters allowed inside identifiers.
    ident_extra: &'static str,
    dollar_variables: bool,
    calls: bool,
}

const BASE: Spec = Spec {
    keywords: &[],
    types: &[],
    line_comments: &[],
    block_comment: None,
    nested_comments: false,
    strings: &["\"", "'"],
    multiline_strings: &[],
    lifetimes: false,
    capitalized_types: false,
    key_before: None,
    ident_extra: "",
    dollar_variables: false,
    calls: true,
};

const RUST: Spec = Spec {
    keywords: &[
        "as", "async", "await", "break", "const", "continue", "crate", "dyn", "else", "enum",
        "extern", "false", "fn", "for", "if", "impl", "in", "let", "loop", "match", "mod", "move",
        "mut", "pub", "ref", "return", "self", "Self", "static", "struct", "super", "trait",
        "true", "type", "unsafe", "use", "where", "while",
    ],
    types: &[
        "bool", "char", "f32", "f64", "i8", "i16", "i32", "i64", "i128", "isize", "str", "u8",
        "u16", "u32", "u64", "u128", "usize",
    ],
    line_comments: &["//"],
    block_comment: Some(("/*", "*/")),
    nested_comments: true,
    strings: &["\""],
    multiline_strings: &["\""],
    lifetimes: true,
    capitalized_types: true,
    ..BASE
};

const PYTHON: Spec = Spec {
    keywords: &[
        "False", "None", "True", "and", "as", "assert", "async", "await", "break", "class",
        "continue", "def", "del", "elif", "else", "except", "finally", "for", "from", "global",
        "if", "import", "in", "is", "lambda", "match", "case", "nonlocal", "not", "or", "pass",
        "raise", "return", "try", "while", "with", "yield",
    ],
    types: &["bool", "bytes", "dict", "float", "int", "list", "object", "set", "str", "tuple"],
    line_comments: &["#"],
    strings: &["\"\"\"", "'''", "\"", "'"],
    multiline_strings: &["\"\"\"", "'''"],
    capitalized_types: true,
    ..BASE
};

const JAVASCRIPT: Spec = Spec {
    keywords: &[
        "abstract",
        "as",
        "async",
        "await",
        "break",
        "case",
        "catch",
        "class",
        "const",
        "continue",
        "debugger",
        "default",
        "delete",
        "do",
        "else",
        "enum",
        "export",
        "extends",
        "false",
        "finally",
        "for",
        "from",
        "function",
        "if",
        "implements",
        "import",
        "in",
        "instanceof",
        "interface",
        "let",
        "new",
        "null",
        "of",
        "private",
        "protected",
        "public",
        "readonly",
        "return",
        "static",
        "super",
        "switch",
        "this",
        "throw",
        "true",
        "try",
        "type",
        "typeof",
        "undefined",
        "var",
        "void",
        "while",
        "yield",
    ],
    types: &[
        "any", "bigint", "boolean", "never", "number", "object", "string", "symbol", "unknown",
    ],
    line_comments: &["//"],
    block_comment: Some(("/*", "*/")),
    strings: &["\"", "'", "`"],
    multiline_strings: &["`"],
    capitalized_types: true,
    ident_extra: "$",
    ..BASE
};

const GO: Spec = Spec {
    keywords: &[
        "break",
        "case",
        "chan",
        "const",
        "continue",
        "default",
        "defer",
        "else",
        "fallthrough",
        "false",
        "for",
        "func",
        "go",
        "goto",
        "if",
        "import",
        "interface",
        "iota",
        "map",
        "nil",
        "package",
        "range",
        "return",
        "select",
        "struct",
        "switch",
        "true",
        "type",
        "var",
    ],
    types: &[
        "any",
        "bool",
        "byte",
        "complex64",
        "complex128",
        "error",
        "float32",
        "float64",
        "int",
        "int8",
        "int16",
        "int32",
        "int64",
        "rune",
        "string",
        "uint",
        "uint8",
        "uint16",
        "uint32",
        "uint64",
        "uintptr",
    ],
    line_comments: &["//"],
    block_comment: Some(("/*", "*/")),
    strings: &["\"", "'", "`"],
    multiline_strings: &["`"],
    ..BASE
};

const JSON: Spec = Spec {
    keywords: &["true", "false", "null"],
    line_comments: &["//"],
    block_comment: Some(("/*", "*/")),
    strings: &["\""],
    key_before: Some(':'),
    calls: false,
    ..BASE
};

const TOML: Spec = Spec {
    keywords: &["true", "false", "inf", "nan"],
    line_comments: &["#"],
    strings: &["\"\"\"", "'''", "\"", "'"],
    multiline_strings: &["\"\"\"", "'''"],
    key_before: Some('='),
    ident_extra: "-.",
    calls: false,
    ..BASE
};

const YAML: Spec = Spec {
    keywords: &["true", "false", "null", "yes", "no", "on", "off"],
    line_comments: &["#"],
    key_before: Some(':'),
    ident_extra: "-./",
    calls: false,
    ..BASE
};

const BASH: Spec = Spec {
    keywords: &[
        "case", "do", "done", "elif", "else", "esac", "exit", "export", "fi", "for", "function",
        "if", "in", "local", "readonly", "return", "set", "then", "unset", "until", "while",
    ],
    line_comments: &["#"],
    strings: &["\"", "'"],
    multiline_strings: &["\"", "'"],
    ident_extra: "-",
    dollar_variables: true,
    calls: false,
    ..BASE
};

const DIFF: Spec = Spec { strings: &[], calls: false, ..BASE };

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
enum LexState {
    #[default]
    Normal,
    BlockComment(u32),
    String(&'static str),
}

/// Stateful per-block highlighter. Feed it the block's lines in order.
#[derive(Clone, Debug)]
pub(crate) struct Highlighter {
    language: Language,
    state: LexState,
}

impl Highlighter {
    #[must_use]
    pub(crate) fn new(language: Language) -> Self {
        Self { language, state: LexState::Normal }
    }

    /// Splits one line (without its newline) into classified tokens that concatenate back
    /// to exactly the input.
    pub(crate) fn line<'a>(&mut self, line: &'a str) -> Vec<(TokenKind, &'a str)> {
        if self.language == Language::Diff {
            return vec![(diff_kind(line), line)];
        }
        let spec = self.language.spec();
        let mut tokens: Vec<(TokenKind, &'a str)> = Vec::new();
        let mut position = 0;
        if self.language == Language::Toml && line.trim_start().starts_with('[') {
            return vec![(TokenKind::Type, line)];
        }
        while position < line.len() {
            let rest = &line[position..];
            let (kind, length) = match self.state {
                LexState::BlockComment(depth) => self.block_comment(spec, rest, depth),
                LexState::String(delimiter) => self.string_body(rest, delimiter, 0),
                LexState::Normal => self.normal(spec, line, position),
            };
            // Guard against zero-length tokens so malformed input can never stall the lexer.
            let length = length.max(rest.chars().next().map_or(1, char::len_utf8)).min(rest.len());
            push_token(&mut tokens, line, position, length, kind);
            position += length;
        }
        if let Some(key_marker) = spec.key_before {
            mark_keys(&mut tokens, key_marker);
        }
        tokens
    }

    fn block_comment(&mut self, spec: &Spec, rest: &str, depth: u32) -> (TokenKind, usize) {
        let Some((open, close)) = spec.block_comment else {
            self.state = LexState::Normal;
            return (TokenKind::Comment, rest.len());
        };
        let mut depth = depth;
        let mut index = 0;
        while index < rest.len() {
            if rest[index..].starts_with(close) {
                index += close.len();
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    self.state = LexState::Normal;
                    return (TokenKind::Comment, index);
                }
            } else if spec.nested_comments && rest[index..].starts_with(open) {
                index += open.len();
                depth = depth.saturating_add(1);
            } else {
                index += rest[index..].chars().next().map_or(1, char::len_utf8);
            }
        }
        self.state = LexState::BlockComment(depth);
        (TokenKind::Comment, rest.len())
    }

    /// Scans a string body starting `skip` bytes in (past an opening delimiter).
    fn string_body(
        &mut self,
        rest: &str,
        delimiter: &'static str,
        skip: usize,
    ) -> (TokenKind, usize) {
        let spec = self.language.spec();
        let mut index = skip;
        while index < rest.len() {
            let tail = &rest[index..];
            if tail.starts_with('\\') && delimiter != "'''" {
                index += 1 + tail[1..].chars().next().map_or(0, char::len_utf8);
            } else if tail.starts_with(delimiter) {
                self.state = LexState::Normal;
                return (TokenKind::String, index + delimiter.len());
            } else {
                index += tail.chars().next().map_or(1, char::len_utf8);
            }
        }
        self.state = if spec.multiline_strings.contains(&delimiter) {
            LexState::String(delimiter)
        } else {
            LexState::Normal
        };
        (TokenKind::String, rest.len())
    }

    fn normal(&mut self, spec: &Spec, line: &str, position: usize) -> (TokenKind, usize) {
        let rest = &line[position..];
        let previous = line[..position].chars().next_back();
        let first = rest.chars().next().unwrap_or(' ');
        let is_ident = |character: char| {
            character.is_alphanumeric() || character == '_' || spec.ident_extra.contains(character)
        };

        if first.is_whitespace() {
            let length = rest.len() - rest.trim_start().len();
            return (TokenKind::Plain, length);
        }
        for prefix in spec.line_comments {
            // `#` only starts a comment at a word boundary (`$#`, `a#b`, and URLs do not).
            let at_boundary = *prefix != "#" || previous.is_none_or(char::is_whitespace);
            if rest.starts_with(prefix) && at_boundary {
                return (TokenKind::Comment, rest.len());
            }
        }
        if let Some((open, _)) = spec.block_comment {
            if let Some(body) = rest.strip_prefix(open) {
                self.state = LexState::BlockComment(1);
                let (kind, length) = self.block_comment(spec, body, 1);
                return (kind, open.len() + length);
            }
        }
        if spec.lifetimes && first == '\'' {
            return rust_quote(rest);
        }
        for delimiter in spec.strings {
            if rest.starts_with(delimiter) {
                return self.string_body(rest, delimiter, delimiter.len());
            }
        }
        if spec.dollar_variables && first == '$' {
            let body = &rest[1..];
            let length = if body.starts_with('{') {
                body.find('}').map_or(body.len(), |end| end + 1)
            } else {
                body.find(|character: char| !(character.is_alphanumeric() || character == '_'))
                    .unwrap_or(body.len())
                    .max(body.chars().next().map_or(0, char::len_utf8).min(1))
            };
            return (TokenKind::Type, 1 + length);
        }
        if first.is_ascii_digit() && !previous.is_some_and(is_ident) {
            return (TokenKind::Number, number_length(rest));
        }
        if first.is_alphabetic() || first == '_' {
            let length = rest.find(|character: char| !is_ident(character)).unwrap_or(rest.len());
            let word = &rest[..length];
            let after = rest[length..].trim_start().chars().next();
            let kind = if spec.keywords.contains(&word) {
                TokenKind::Keyword
            } else if spec.types.contains(&word)
                || (spec.capitalized_types
                    && first.is_uppercase()
                    && word.chars().any(char::is_lowercase))
            {
                TokenKind::Type
            } else if spec.calls
                && (rest[length..].starts_with('(')
                    || (spec.lifetimes && rest[length..].starts_with('!') && after == Some('!')))
            {
                TokenKind::Function
            } else {
                TokenKind::Plain
            };
            return (kind, length);
        }
        (TokenKind::Punctuation, first.len_utf8())
    }
}

/// Distinguishes Rust character literals (`'a'`, `'\n'`) from lifetimes (`'a`).
fn rust_quote(rest: &str) -> (TokenKind, usize) {
    let mut characters = rest.char_indices().skip(1);
    match characters.next() {
        Some((_, '\\')) => {
            let end = rest[2..].find('\'').map_or(rest.len(), |index| index + 3);
            (TokenKind::String, end.min(rest.len()))
        }
        Some((_, character)) => match characters.next() {
            Some((index, '\'')) => (TokenKind::String, index + 1),
            _ if character.is_alphabetic() || character == '_' => {
                let length = rest[1..]
                    .find(|character: char| !(character.is_alphanumeric() || character == '_'))
                    .map_or(rest.len(), |index| index + 1);
                (TokenKind::Type, length)
            }
            _ => (TokenKind::Punctuation, 1),
        },
        None => (TokenKind::Punctuation, 1),
    }
}

fn number_length(rest: &str) -> usize {
    let bytes = rest.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        let byte = bytes[index];
        let continues = byte.is_ascii_alphanumeric()
            || byte == b'_'
            // A dot belongs to the number only when a digit follows (`1.5`, not `1..2`).
            || (byte == b'.' && bytes.get(index + 1).is_some_and(u8::is_ascii_digit));
        if !continues {
            break;
        }
        index += 1;
    }
    index
}

fn diff_kind(line: &str) -> TokenKind {
    if line.starts_with("+++")
        || line.starts_with("---")
        || line.starts_with("diff ")
        || line.starts_with("index ")
        || line.starts_with("*** ")
    {
        TokenKind::Meta
    } else if line.starts_with("@@") {
        TokenKind::Hunk
    } else if line.starts_with('+') {
        TokenKind::Added
    } else if line.starts_with('-') {
        TokenKind::Removed
    } else {
        TokenKind::Plain
    }
}

fn push_token<'a>(
    tokens: &mut Vec<(TokenKind, &'a str)>,
    line: &'a str,
    position: usize,
    length: usize,
    kind: TokenKind,
) {
    if let Some((last_kind, last_text)) = tokens.last_mut() {
        if *last_kind == kind {
            let start = position - last_text.len();
            *last_text = &line[start..position + length];
            return;
        }
    }
    tokens.push((kind, &line[position..position + length]));
}

/// Reclassifies a string or bare word as a key when `marker` follows it.
fn mark_keys(tokens: &mut [(TokenKind, &str)], marker: char) {
    for index in 0..tokens.len() {
        if !matches!(tokens[index].0, TokenKind::String | TokenKind::Plain)
            || tokens[index].1.trim().is_empty()
        {
            continue;
        }
        let next = tokens[index + 1..].iter().find(|(_, text)| !text.trim().is_empty());
        let is_key = next.is_some_and(|(kind, text)| {
            *kind == TokenKind::Punctuation && text.starts_with(marker)
        });
        // Only the first key-like token on a line is a key; later `a: b` pairs inside
        // values (flow mappings aside) are far more often plain text such as URLs.
        let earlier_content = tokens[..index].iter().any(|(kind, text)| {
            !text.trim().is_empty()
                && !(*kind == TokenKind::Punctuation && text.chars().all(|c| "-{[,".contains(c)))
        });
        if is_key && (marker == ':' && tokens[index].0 == TokenKind::String || !earlier_content) {
            tokens[index].0 = TokenKind::Key;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lex(language: Language, source: &str) -> Vec<Vec<(TokenKind, String)>> {
        let mut highlighter = Highlighter::new(language);
        source
            .lines()
            .map(|line| {
                let tokens = highlighter.line(line);
                let joined: String = tokens.iter().map(|(_, text)| *text).collect();
                assert_eq!(joined, line, "tokens must reconstruct the line");
                tokens.into_iter().map(|(kind, text)| (kind, text.to_owned())).collect()
            })
            .collect()
    }

    fn kind_of(tokens: &[(TokenKind, String)], needle: &str) -> TokenKind {
        tokens
            .iter()
            .find(|(_, text)| text.trim() == needle)
            .map(|(kind, _)| *kind)
            .unwrap_or_else(|| panic!("no token {needle:?} in {tokens:?}"))
    }

    #[test]
    fn rust_keywords_strings_comments_numbers_types_and_calls() {
        let lines = lex(
            Language::Rust,
            "pub fn main() { let x: u32 = 0x2a; // answer\n    println!(\"hi {}\", Vec::new()); }",
        );
        assert_eq!(kind_of(&lines[0], "pub"), TokenKind::Keyword);
        assert_eq!(kind_of(&lines[0], "main"), TokenKind::Function);
        assert_eq!(kind_of(&lines[0], "u32"), TokenKind::Type);
        assert_eq!(kind_of(&lines[0], "0x2a"), TokenKind::Number);
        assert_eq!(kind_of(&lines[0], "// answer"), TokenKind::Comment);
        assert_eq!(kind_of(&lines[1], "\"hi {}\""), TokenKind::String);
        assert_eq!(kind_of(&lines[1], "Vec"), TokenKind::Type);
        assert_eq!(kind_of(&lines[1], "new"), TokenKind::Function);
    }

    #[test]
    fn rust_lifetimes_chars_ranges_and_nested_comments() {
        let lines = lex(
            Language::Rust,
            "fn f<'a>(x: &'a str) -> char { 'x' }\nfor i in 1..20 {}\n/* a /* b */ still */ let\nlet c = '\\n';",
        );
        assert_eq!(kind_of(&lines[0], "'a"), TokenKind::Type);
        assert_eq!(kind_of(&lines[0], "'x'"), TokenKind::String);
        assert_eq!(kind_of(&lines[1], "1"), TokenKind::Number);
        assert_eq!(kind_of(&lines[1], "20"), TokenKind::Number);
        assert_eq!(kind_of(&lines[2], "/* a /* b */ still */"), TokenKind::Comment);
        assert_eq!(kind_of(&lines[2], "let"), TokenKind::Keyword);
        assert_eq!(kind_of(&lines[3], "'\\n'"), TokenKind::String);
    }

    #[test]
    fn multi_line_constructs_carry_state_across_lines() {
        let python =
            lex(Language::Python, "x = \"\"\"doc\nstill doc\nend\"\"\" + 1\ndef f(): pass");
        assert_eq!(python[1], [(TokenKind::String, "still doc".to_owned())]);
        assert_eq!(kind_of(&python[2], "1"), TokenKind::Number);
        assert_eq!(kind_of(&python[3], "def"), TokenKind::Keyword);

        let go = lex(Language::Go, "/* start\nmiddle\nend */ func main() {}");
        assert_eq!(go[1], [(TokenKind::Comment, "middle".to_owned())]);
        assert_eq!(kind_of(&go[2], "func"), TokenKind::Keyword);
    }

    #[test]
    fn single_line_strings_do_not_leak_into_the_next_line() {
        let lines =
            lex(Language::JavaScript, "const a = 'unterminated\nconst b = `tpl\n${x}` + 1;");
        assert_eq!(kind_of(&lines[1], "const"), TokenKind::Keyword);
        assert_eq!(lines[2][0].0, TokenKind::String);
        assert_eq!(kind_of(&lines[2], "1"), TokenKind::Number);
    }

    #[test]
    fn data_languages_distinguish_keys_from_values() {
        let json = lex(Language::Json, "{\"name\": \"value\", \"n\": 1.5, \"ok\": true}");
        assert_eq!(kind_of(&json[0], "\"name\""), TokenKind::Key);
        assert_eq!(kind_of(&json[0], "\"value\""), TokenKind::String);
        assert_eq!(kind_of(&json[0], "1.5"), TokenKind::Number);
        assert_eq!(kind_of(&json[0], "true"), TokenKind::Keyword);

        let toml = lex(Language::Toml, "[package]\nname = \"harness\" # comment\nedition = 2024");
        assert_eq!(toml[0], [(TokenKind::Type, "[package]".to_owned())]);
        assert_eq!(kind_of(&toml[1], "name"), TokenKind::Key);
        assert_eq!(kind_of(&toml[1], "# comment"), TokenKind::Comment);
        assert_eq!(kind_of(&toml[2], "2024"), TokenKind::Number);

        let yaml = lex(Language::Yaml, "- name: build # c\n  url: http://x.test/a#frag");
        assert_eq!(kind_of(&yaml[0], "name"), TokenKind::Key);
        assert_eq!(kind_of(&yaml[0], "# c"), TokenKind::Comment);
        assert_eq!(kind_of(&yaml[1], "url"), TokenKind::Key);
        assert!(yaml[1].iter().all(|(kind, _)| *kind != TokenKind::Comment));
    }

    #[test]
    fn bash_variables_keywords_and_comments() {
        let lines = lex(Language::Bash, "if [ \"$HOME\" = ${X:-y} ]; then echo $1 # note\nfi");
        assert_eq!(kind_of(&lines[0], "if"), TokenKind::Keyword);
        assert_eq!(kind_of(&lines[0], "${X:-y}"), TokenKind::Type);
        assert_eq!(kind_of(&lines[0], "$1"), TokenKind::Type);
        assert_eq!(kind_of(&lines[0], "# note"), TokenKind::Comment);
        assert_eq!(kind_of(&lines[1], "fi"), TokenKind::Keyword);
    }

    #[test]
    fn diff_lines_are_classified_whole() {
        let lines = lex(Language::Diff, "--- a/x\n+++ b/x\n@@ -1 +1 @@\n-old\n+new\n same");
        let kinds: Vec<TokenKind> = lines.iter().map(|line| line[0].0).collect();
        assert_eq!(
            kinds,
            [
                TokenKind::Meta,
                TokenKind::Meta,
                TokenKind::Hunk,
                TokenKind::Removed,
                TokenKind::Added,
                TokenKind::Plain
            ]
        );
    }

    #[test]
    fn labels_and_paths_resolve_to_languages() {
        assert_eq!(Language::from_label("Rust,ignore"), Some(Language::Rust));
        assert_eq!(Language::from_label("tsx title=\"a\""), Some(Language::JavaScript));
        assert_eq!(Language::from_label("{.python}"), Some(Language::Python));
        assert_eq!(Language::from_label("brainfuck"), None);
        assert_eq!(Language::from_label(""), None);
        assert_eq!(Language::from_path("src/main.rs"), Some(Language::Rust));
        assert_eq!(Language::from_path("a/b/Cargo.lock"), Some(Language::Toml));
        assert_eq!(Language::from_path("README"), None);
    }

    #[test]
    fn arbitrary_unicode_and_garbage_never_panic_or_lose_text() {
        let garbage = "界'\"\\`$${/*#!é\u{301}👨\u{200d}👩 0x 1.. ''' \"\"\" ${ 'a \\";
        for language in [
            Language::Rust,
            Language::Python,
            Language::JavaScript,
            Language::Go,
            Language::Json,
            Language::Toml,
            Language::Yaml,
            Language::Bash,
            Language::Diff,
        ] {
            for start in garbage.char_indices().map(|(index, _)| index) {
                lex(language, &format!("{}\n{}", &garbage[start..], garbage));
            }
        }
    }
}
