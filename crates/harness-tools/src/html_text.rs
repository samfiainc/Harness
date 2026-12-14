//! A small, dependency-free HTML to Markdown-ish text converter.
//!
//! This is not a browser-grade parser. It makes one linear pass over the markup, never
//! recurses, and tolerates malformed input: the goal is readable text for a language
//! model, with headings, links, lists and code blocks kept recognisable and scripts,
//! styles and navigation chrome removed.

use std::borrow::Cow;

/// Deepest list or quote nesting that still adds indentation.
const MAX_NESTING: usize = 8;

/// The readable text of an HTML document.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct HtmlText {
    /// Contents of the first `<title>` element, if any.
    pub title: Option<String>,
    pub text: String,
}

/// Convert HTML to readable text, leaving link targets exactly as written.
#[must_use]
pub fn html_to_text(html: &str) -> HtmlText {
    html_to_text_with(html, &|_| None)
}

/// Convert HTML to readable text.
///
/// `resolve_link` may rewrite a link target, typically to make it absolute; returning
/// `None` keeps the target as written.
#[must_use]
pub fn html_to_text_with(html: &str, resolve_link: &dyn Fn(&str) -> Option<String>) -> HtmlText {
    let mut renderer = Renderer::new(resolve_link);
    let bytes = html.as_bytes();
    let mut position = 0;
    while position < bytes.len() {
        let Some(offset) = bytes[position..].iter().position(|byte| *byte == b'<') else {
            renderer.text(&html[position..]);
            break;
        };
        let tag_start = position + offset;
        renderer.text(&html[position..tag_start]);
        position = match parse_markup(html, tag_start) {
            Markup::Literal => {
                renderer.text("<");
                tag_start + 1
            }
            Markup::Ignored { end } => end,
            Markup::CharacterData { start, end, resume } => {
                renderer.text_verbatim(&html[start..end]);
                resume
            }
            Markup::Close { name, end } => {
                renderer.close(&name);
                end
            }
            Markup::Open { name, attributes, end } => {
                if is_raw_text_element(&name) {
                    // The content of these elements is not markup; consume it whole.
                    let (content_end, resume) = raw_text_end(html, end, &name);
                    renderer.raw_text_element(&name, &html[end..content_end]);
                    resume
                } else {
                    renderer.open(&name, &attributes);
                    end
                }
            }
        };
    }
    renderer.finish()
}

// ---------------------------------------------------------------------------
// Tokenizing
// ---------------------------------------------------------------------------

enum Markup {
    /// A `<` that does not start a tag.
    Literal,
    /// Comment, doctype or processing instruction.
    Ignored {
        end: usize,
    },
    /// A CDATA section, whose content is literal text.
    CharacterData {
        start: usize,
        end: usize,
        resume: usize,
    },
    Open {
        name: String,
        attributes: Vec<(String, String)>,
        end: usize,
    },
    Close {
        name: String,
        end: usize,
    },
}

/// Classify the markup starting at the `<` at `start`.
fn parse_markup(html: &str, start: usize) -> Markup {
    let rest = &html[start..];
    let bytes = rest.as_bytes();
    if let Some(comment) = rest.strip_prefix("<!--") {
        let end = comment.find("-->").map_or(html.len(), |index| start + 4 + index + 3);
        return Markup::Ignored { end };
    }
    if let Some(body) = rest.strip_prefix("<![CDATA[") {
        let content_start = start + 9;
        return match body.find("]]>") {
            Some(index) => Markup::CharacterData {
                start: content_start,
                end: content_start + index,
                resume: content_start + index + 3,
            },
            None => {
                Markup::CharacterData { start: content_start, end: html.len(), resume: html.len() }
            }
        };
    }
    match bytes.get(1) {
        Some(b'!' | b'?') => {
            let end = rest.find('>').map_or(html.len(), |index| start + index + 1);
            Markup::Ignored { end }
        }
        Some(b'/') if bytes.get(2).is_some_and(u8::is_ascii_alphabetic) => {
            let name_end = tag_name_end(bytes, 2);
            let name = rest[2..name_end].to_ascii_lowercase();
            let end =
                rest[name_end..].find('>').map_or(html.len(), |index| start + name_end + index + 1);
            Markup::Close { name, end }
        }
        Some(byte) if byte.is_ascii_alphabetic() => {
            let name_end = tag_name_end(bytes, 1);
            let name = rest[1..name_end].to_ascii_lowercase();
            let (attributes, end) = parse_attributes(rest, name_end);
            Markup::Open { name, attributes, end: start + end }
        }
        _ => Markup::Literal,
    }
}

fn tag_name_end(bytes: &[u8], from: usize) -> usize {
    bytes[from..]
        .iter()
        .position(|byte| byte.is_ascii_whitespace() || matches!(byte, b'>' | b'/'))
        .map_or(bytes.len(), |index| from + index)
}

/// Parse attributes from `from` up to and including the closing `>`.
///
/// Returns lower-cased names with entity-decoded values, and the offset just past the tag.
/// A `>` inside a quoted value does not end the tag.
fn parse_attributes(tag: &str, from: usize) -> (Vec<(String, String)>, usize) {
    let bytes = tag.as_bytes();
    let mut attributes = Vec::new();
    let mut position = from;
    loop {
        while bytes.get(position).is_some_and(|byte| byte.is_ascii_whitespace() || *byte == b'/') {
            position += 1;
        }
        match bytes.get(position) {
            None => return (attributes, bytes.len()),
            Some(b'>') => return (attributes, position + 1),
            Some(_) => {}
        }
        let name_start = position;
        while bytes
            .get(position)
            .is_some_and(|byte| !byte.is_ascii_whitespace() && !matches!(byte, b'=' | b'>' | b'/'))
        {
            position += 1;
        }
        if position == name_start {
            // A stray `=`; skip it so the loop always makes progress.
            position += 1;
            continue;
        }
        let name = tag[name_start..position].to_ascii_lowercase();
        while bytes.get(position).is_some_and(u8::is_ascii_whitespace) {
            position += 1;
        }
        let mut value = String::new();
        if bytes.get(position) == Some(&b'=') {
            position += 1;
            while bytes.get(position).is_some_and(u8::is_ascii_whitespace) {
                position += 1;
            }
            let value_start;
            let value_end;
            match bytes.get(position) {
                Some(quote @ (b'"' | b'\'')) => {
                    value_start = position + 1;
                    value_end = bytes[value_start..]
                        .iter()
                        .position(|byte| byte == quote)
                        .map_or(bytes.len(), |index| value_start + index);
                    position = (value_end + 1).min(bytes.len());
                }
                _ => {
                    value_start = position;
                    while bytes
                        .get(position)
                        .is_some_and(|byte| !byte.is_ascii_whitespace() && *byte != b'>')
                    {
                        position += 1;
                    }
                    value_end = position;
                }
            }
            value = decode_entities(&tag[value_start..value_end]).into_owned();
        }
        attributes.push((name, value));
    }
}

fn attribute<'a>(attributes: &'a [(String, String)], name: &str) -> Option<&'a str> {
    attributes.iter().find(|(key, _)| key == name).map(|(_, value)| value.as_str())
}

/// Elements whose content is text, not markup.
fn is_raw_text_element(name: &str) -> bool {
    matches!(name, "script" | "style" | "title" | "textarea" | "xmp")
}

/// Find where the content of a raw-text element ends.
///
/// Returns the end of the content and the offset just past the closing tag.
fn raw_text_end(html: &str, from: usize, name: &str) -> (usize, usize) {
    let bytes = html.as_bytes();
    let name = name.as_bytes();
    let mut position = from;
    while let Some(offset) = bytes[position..].iter().position(|byte| *byte == b'<') {
        let candidate = position + offset;
        let after = candidate + 2 + name.len();
        let closes = bytes.get(candidate + 1) == Some(&b'/')
            && bytes.get(candidate + 2..after).is_some_and(|tag| tag.eq_ignore_ascii_case(name))
            && bytes
                .get(after)
                .is_none_or(|byte| byte.is_ascii_whitespace() || matches!(byte, b'>' | b'/'));
        if closes {
            let resume = bytes[after.min(bytes.len())..]
                .iter()
                .position(|byte| *byte == b'>')
                .map_or(bytes.len(), |index| after + index + 1);
            return (candidate, resume);
        }
        position = candidate + 1;
    }
    (bytes.len(), bytes.len())
}

// ---------------------------------------------------------------------------
// Entities
// ---------------------------------------------------------------------------

/// Decode numeric and common named character references. Unknown ones are left as written.
fn decode_entities(text: &str) -> Cow<'_, str> {
    if !text.contains('&') {
        return Cow::Borrowed(text);
    }
    let mut decoded = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(index) = rest.find('&') {
        decoded.push_str(&rest[..index]);
        rest = &rest[index..];
        // The longest named reference handled here is well under 12 bytes.
        let reference = rest[1..]
            .bytes()
            .take(12)
            .position(|byte| byte == b';')
            .and_then(|end| decode_reference(&rest[1..=end]).map(|character| (character, end)));
        match reference {
            Some((character, end)) => {
                decoded.push(character);
                rest = &rest[end + 2..];
            }
            None => {
                decoded.push('&');
                rest = &rest[1..];
            }
        }
    }
    decoded.push_str(rest);
    Cow::Owned(decoded)
}

fn decode_reference(name: &str) -> Option<char> {
    if let Some(number) = name.strip_prefix('#') {
        let code = match number.strip_prefix(['x', 'X']) {
            Some(hex) => u32::from_str_radix(hex, 16).ok()?,
            None => number.parse().ok()?,
        };
        return Some(
            char::from_u32(code).filter(|character| *character != '\0').unwrap_or('\u{FFFD}'),
        );
    }
    Some(match name {
        "amp" => '&',
        "lt" => '<',
        "gt" => '>',
        "quot" => '"',
        "apos" => '\'',
        "nbsp" => '\u{a0}',
        "copy" => '©',
        "reg" => '®',
        "trade" => '™',
        "mdash" => '—',
        "ndash" => '–',
        "hellip" => '…',
        "lsquo" => '‘',
        "rsquo" => '’',
        "ldquo" => '“',
        "rdquo" => '”',
        "laquo" => '«',
        "raquo" => '»',
        "bull" => '•',
        "middot" => '·',
        "times" => '×',
        "divide" => '÷',
        "deg" => '°',
        "plusmn" => '±',
        "euro" => '€',
        "pound" => '£',
        "yen" => '¥',
        "cent" => '¢',
        "sect" => '§',
        "para" => '¶',
        "larr" => '←',
        "rarr" => '→',
        "uarr" => '↑',
        "darr" => '↓',
        "le" => '≤',
        "ge" => '≥',
        "ne" => '≠',
        _ => return None,
    })
}

// ---------------------------------------------------------------------------
// Rendering
// ---------------------------------------------------------------------------

/// Elements dropped together with everything inside them.
fn is_skipped_element(name: &str) -> bool {
    matches!(
        name,
        "head" | "nav" | "noscript" | "template" | "svg" | "iframe" | "canvas" | "object" | "math"
    )
}

enum List {
    Unordered,
    Ordered(usize),
}

struct OpenLink {
    target: String,
    /// Offset in the output where the link text begins.
    start: usize,
}

struct Renderer<'a> {
    resolve_link: &'a dyn Fn(&str) -> Option<String>,
    out: String,
    title: Option<String>,
    /// Element being skipped and how many of the same name are nested inside it.
    skipping: Option<(String, usize)>,
    at_line_start: bool,
    pending_space: bool,
    /// List marker to write at the start of the next line of text.
    pending_marker: Option<String>,
    lists: Vec<List>,
    quote_depth: usize,
    pre_depth: usize,
    /// Where a language can still be attached to the open code fence.
    fence_language_at: Option<usize>,
    link: Option<OpenLink>,
    first_cell_in_row: bool,
}

impl<'a> Renderer<'a> {
    fn new(resolve_link: &'a dyn Fn(&str) -> Option<String>) -> Self {
        Self {
            resolve_link,
            out: String::new(),
            title: None,
            skipping: None,
            at_line_start: true,
            pending_space: false,
            pending_marker: None,
            lists: Vec::new(),
            quote_depth: 0,
            pre_depth: 0,
            fence_language_at: None,
            link: None,
            first_cell_in_row: true,
        }
    }

    fn finish(mut self) -> HtmlText {
        self.close_link();
        let mut text = String::with_capacity(self.out.len());
        let mut blank_lines = 0;
        for line in self.out.lines() {
            let line = line.trim_end();
            if line.is_empty() {
                blank_lines += 1;
                continue;
            }
            if !text.is_empty() {
                text.push_str(if blank_lines > 0 { "\n\n" } else { "\n" });
            }
            blank_lines = 0;
            text.push_str(line);
        }
        HtmlText { title: self.title, text }
    }

    // -- text ---------------------------------------------------------------

    fn text(&mut self, raw: &str) {
        if raw.is_empty() || self.skipping.is_some() {
            return;
        }
        let decoded = decode_entities(raw);
        if self.pre_depth > 0 {
            self.push_verbatim(&decoded);
            return;
        }
        for character in decoded.chars() {
            if character.is_whitespace() {
                self.pending_space = true;
            } else {
                self.begin_inline();
                self.out.push(character);
            }
        }
    }

    /// Text that must not be entity-decoded (CDATA).
    fn text_verbatim(&mut self, raw: &str) {
        if self.skipping.is_some() {
            return;
        }
        if self.pre_depth > 0 {
            self.push_verbatim(raw);
        } else {
            for word in raw.split_whitespace() {
                self.pending_space = !self.at_line_start;
                self.begin_inline();
                self.out.push_str(word);
            }
        }
    }

    fn push_verbatim(&mut self, text: &str) {
        self.fence_language_at = None;
        self.out.push_str(text);
        self.at_line_start = self.out.ends_with('\n');
        self.pending_space = false;
    }

    /// Get ready to write inline content: start the line or emit the collapsed space.
    fn begin_inline(&mut self) {
        if self.at_line_start {
            for _ in 0..self.quote_depth.min(MAX_NESTING) {
                self.out.push_str("> ");
            }
            let depth = self.lists.len().min(MAX_NESTING);
            match self.pending_marker.take() {
                Some(marker) => {
                    self.out.push_str(&"  ".repeat(depth.saturating_sub(1)));
                    self.out.push_str(&marker);
                }
                None => self.out.push_str(&"  ".repeat(depth)),
            }
            self.at_line_start = false;
        } else if self.pending_space {
            self.out.push(' ');
        }
        self.pending_space = false;
    }

    fn newline(&mut self) {
        if !self.at_line_start {
            self.out.push('\n');
            self.at_line_start = true;
        }
        self.pending_space = false;
    }

    fn blank_line(&mut self) {
        self.newline();
        if !self.out.is_empty() && !self.out.ends_with("\n\n") {
            self.out.push('\n');
        }
    }

    fn marker(&mut self, marker: &str, opening: bool) {
        if self.pre_depth > 0 {
            return;
        }
        if opening {
            self.begin_inline();
        }
        self.out.push_str(marker);
    }

    // -- elements -----------------------------------------------------------

    fn raw_text_element(&mut self, name: &str, content: &str) {
        match name {
            "title" => {
                if self.title.is_none() {
                    let title = decode_entities(content);
                    let title = title.split_whitespace().collect::<Vec<_>>().join(" ");
                    self.title = (!title.is_empty()).then_some(title);
                }
            }
            "textarea" | "xmp" => self.text(content),
            _ => {}
        }
    }

    fn open(&mut self, name: &str, attributes: &[(String, String)]) {
        if let Some((skipped, depth)) = &mut self.skipping {
            if skipped == name {
                *depth += 1;
            } else if skipped == "head" && name == "body" {
                // An unclosed <head> must not swallow the document.
                self.skipping = None;
            }
            return;
        }
        if is_skipped_element(name) {
            self.skipping = Some((name.to_owned(), 1));
            return;
        }
        match name {
            "br" => {
                if self.pre_depth > 0 {
                    self.push_verbatim("\n");
                } else {
                    self.out.push('\n');
                    self.at_line_start = true;
                    self.pending_space = false;
                }
            }
            "hr" => {
                self.blank_line();
                self.begin_inline();
                self.out.push_str("---");
                self.blank_line();
            }
            "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => {
                self.blank_line();
                self.begin_inline();
                let level = usize::from(name.as_bytes()[1] - b'0');
                self.out.push_str(&"#".repeat(level));
                self.out.push(' ');
            }
            "p" | "section" | "article" | "main" | "header" | "footer" | "aside" | "figure"
            | "table" | "form" | "fieldset" | "details" | "dl" => self.blank_line(),
            "div" | "dt" | "dd" | "figcaption" | "summary" | "address" | "caption" | "option" => {
                self.newline();
            }
            "blockquote" => {
                self.blank_line();
                self.quote_depth += 1;
            }
            "ul" | "menu" => self.open_list(List::Unordered),
            "ol" => {
                let start = attribute(attributes, "start").and_then(|start| start.parse().ok());
                self.open_list(List::Ordered(start.unwrap_or(1)));
            }
            "li" => {
                self.newline();
                self.pending_marker = Some(match self.lists.last_mut() {
                    Some(List::Ordered(next)) => {
                        let marker = format!("{next}. ");
                        *next += 1;
                        marker
                    }
                    _ => "- ".to_owned(),
                });
            }
            "pre" => {
                self.blank_line();
                self.pre_depth += 1;
                if self.pre_depth == 1 {
                    self.out.push_str("```");
                    self.fence_language_at = Some(self.out.len());
                    self.out.push('\n');
                    self.at_line_start = true;
                }
            }
            "code" | "kbd" | "samp" | "tt" => {
                if self.pre_depth == 0 {
                    self.marker("`", true);
                } else if let Some(position) = self.fence_language_at.take() {
                    if let Some(language) = code_language(attribute(attributes, "class")) {
                        self.out.insert_str(position, &language);
                    }
                }
            }
            "strong" | "b" => self.marker("**", true),
            "em" | "i" => self.marker("*", true),
            "a" => {
                self.close_link();
                if let Some(target) = attribute(attributes, "href").and_then(link_target) {
                    if self.pre_depth == 0 {
                        self.begin_inline();
                    }
                    let target = (self.resolve_link)(&target).unwrap_or(target);
                    self.link = Some(OpenLink { target, start: self.out.len() });
                }
            }
            "img" => {
                let alt = attribute(attributes, "alt").map(str::trim).unwrap_or_default();
                if !alt.is_empty() {
                    let alt = alt.split_whitespace().collect::<Vec<_>>().join(" ");
                    self.text_verbatim(&format!("[image: {alt}]"));
                }
            }
            "tr" => {
                self.newline();
                self.first_cell_in_row = true;
            }
            "td" | "th" => {
                if !self.first_cell_in_row {
                    self.pending_space = true;
                    self.begin_inline();
                    self.out.push('|');
                    self.pending_space = true;
                }
                self.first_cell_in_row = false;
            }
            _ => {}
        }
    }

    fn close(&mut self, name: &str) {
        if let Some((skipped, depth)) = &mut self.skipping {
            if skipped == name {
                *depth -= 1;
                if *depth == 0 {
                    self.skipping = None;
                }
            }
            return;
        }
        match name {
            "h1" | "h2" | "h3" | "h4" | "h5" | "h6" | "p" | "section" | "article" | "main"
            | "header" | "footer" | "aside" | "figure" | "table" | "form" | "fieldset"
            | "details" | "dl" => self.blank_line(),
            "div" | "li" | "dt" | "dd" | "tr" | "figcaption" | "summary" | "address"
            | "caption" | "option" => self.newline(),
            "blockquote" => {
                self.blank_line();
                self.quote_depth = self.quote_depth.saturating_sub(1);
            }
            "ul" | "ol" | "menu" => {
                self.lists.pop();
                self.pending_marker = None;
                if self.lists.is_empty() {
                    self.blank_line();
                } else {
                    self.newline();
                }
            }
            "pre" => {
                if self.pre_depth > 0 {
                    self.pre_depth -= 1;
                    if self.pre_depth == 0 {
                        self.fence_language_at = None;
                        if !self.out.ends_with('\n') {
                            self.out.push('\n');
                        }
                        self.out.push_str("```\n");
                        self.at_line_start = true;
                        self.blank_line();
                    }
                }
            }
            "code" | "kbd" | "samp" | "tt" => self.marker("`", false),
            "strong" | "b" => self.marker("**", false),
            "em" | "i" => self.marker("*", false),
            "a" => self.close_link(),
            _ => {}
        }
    }

    fn open_list(&mut self, list: List) {
        if self.lists.is_empty() {
            self.blank_line();
        } else {
            self.newline();
        }
        self.lists.push(list);
    }

    /// Turn the text written since the link opened into `[text](target)`.
    fn close_link(&mut self) {
        let Some(link) = self.link.take() else { return };
        let label = self.out[link.start..].trim().to_owned();
        if label.is_empty() {
            return;
        }
        if label.contains('\n') {
            // Block content inside a link: keep it and append the target.
            self.out.truncate(self.out.trim_end().len());
            self.out.push_str(&format!(" ({})", link.target));
            self.at_line_start = false;
            self.newline();
        } else if label == link.target {
            // Nothing to gain from repeating the URL.
        } else {
            self.out.truncate(link.start);
            self.out.push_str(&format!("[{label}]({})", link.target));
        }
    }
}

/// A link target worth showing: not empty, not an in-page anchor, not executable.
fn link_target(href: &str) -> Option<String> {
    let href = href.trim();
    let lower = href.to_ascii_lowercase();
    let unwanted = href.is_empty()
        || href.starts_with('#')
        || ["javascript:", "vbscript:", "data:"].iter().any(|scheme| lower.starts_with(scheme));
    (!unwanted).then(|| href.split_whitespace().collect::<String>())
}

/// Extract `rust` from a class such as `language-rust` or `lang-rust hljs`.
fn code_language(class: Option<&str>) -> Option<String> {
    class?.split_whitespace().find_map(|class| {
        let language = class.strip_prefix("language-").or_else(|| class.strip_prefix("lang-"))?;
        let valid = !language.is_empty()
            && language.len() <= 32
            && language
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"+-_#.".contains(&byte));
        valid.then(|| language.to_owned())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(html: &str) -> String {
        html_to_text(html).text
    }

    #[test]
    fn headings_paragraphs_and_inline_emphasis() {
        let converted = text(
            "<h1>Title</h1><p>First <b>bold</b> and <em>emphasised</em>\n   text.</p><h3>Sub  heading</h3><p>Second.</p>",
        );
        assert_eq!(
            converted,
            "# Title\n\nFirst **bold** and *emphasised* text.\n\n### Sub heading\n\nSecond."
        );
    }

    #[test]
    fn links_become_markdown_and_can_be_resolved() {
        let html = r##"<p>See <a href="/docs/intro">the intro</a>, <a href="#top">top</a>,
            <a href="javascript:alert(1)">click</a>, <a href="https://x.test/">https://x.test/</a>
            and <a href="mailto:a@b.test">mail</a>.<a href="/empty"></a></p>"##;
        assert_eq!(
            text(html),
            "See [the intro](/docs/intro), top, click, https://x.test/ and [mail](mailto:a@b.test)."
        );
        let resolved = html_to_text_with(html, &|href| {
            href.starts_with('/').then(|| format!("https://example.test{href}"))
        });
        assert!(resolved.text.starts_with("See [the intro](https://example.test/docs/intro), top"));
    }

    #[test]
    fn unclosed_and_nested_links_do_not_swallow_text() {
        assert_eq!(
            text(r#"<a href="/a">one <a href="/b">two</a> three"#),
            "[one](/a) [two](/b) three"
        );
        assert_eq!(text(r#"before <a href="/a">dangling"#), "before [dangling](/a)");
        assert_eq!(
            text(r#"<a href="/card"><div>Card title</div><div>Card body</div></a>"#),
            "Card title\nCard body (/card)"
        );
    }

    #[test]
    fn lists_are_marked_numbered_and_indented() {
        let converted = text(
            "<ul><li>one</li><li>two<ul><li>nested a</li><li>nested b</li></ul></li><li>three</li></ul>\
             <ol start=\"3\"><li>third</li><li>fourth<br>continued</li></ol>",
        );
        assert_eq!(
            converted,
            "- one\n- two\n  - nested a\n  - nested b\n- three\n\n3. third\n4. fourth\n  continued"
        );
    }

    #[test]
    fn code_blocks_keep_whitespace_and_language() {
        let converted = text(
            "<p>Run <code>cargo test</code>:</p><pre><code class=\"hljs language-rust\">fn main() {\n    let x = 1 &lt; 2;\n}\n</code></pre><p>Done</p>",
        );
        assert_eq!(
            converted,
            "Run `cargo test`:\n\n```rust\nfn main() {\n    let x = 1 < 2;\n}\n```\n\nDone"
        );
        assert_eq!(text("<pre>a\n  <b>b</b>\n\n  c</pre>"), "```\na\n  b\n\n  c\n```");
    }

    #[test]
    fn scripts_styles_navigation_and_head_are_stripped() {
        let document = r#"<!DOCTYPE html>
            <html><head><meta charset="utf-8"><title> My &amp; Page </title>
            <style>body { color: red; } p::before { content: "<p>"; }</style>
            <script>if (a < b) { document.write("<p>injected</p>"); }</script></head>
            <body><nav><ul><li><a href="/">Home</a></li><li><nav>inner</nav>More</li></ul></nav>
            <!-- a comment with <p>markup</p> -->
            <main><p>Visible</p><noscript>Enable JS</noscript><svg><text>icon</text></svg>
            <SCRIPT type="text/javascript">var s = "</scr" + "ipt>";</SCRIPT><p>After</p></main>
            <template><p>hidden</p></template><iframe src="x">frame</iframe></body></html>"#;
        let converted = html_to_text(document);
        assert_eq!(converted.title.as_deref(), Some("My & Page"));
        assert_eq!(converted.text, "Visible\n\nAfter");
    }

    #[test]
    fn script_content_is_never_emitted() {
        let converted = html_to_text(
            "<p>a</p><script>let x = '<b>bold</b>';</script><style>.a{}</style><p>b</p>",
        );
        assert_eq!(converted.text, "a\n\nb");
        // An unterminated script swallows the rest instead of leaking code as text.
        assert_eq!(text("<p>a</p><script>alert(1)"), "a");
    }

    #[test]
    fn entities_are_decoded_once() {
        assert_eq!(
            text(
                "<p>a &lt;b&gt; &amp;amp; &quot;q&quot; &#65;&#x42;&#x1F600; caf&eacute; &unknown; R&D &#0; &#xD800;</p>"
            ),
            "a <b> &amp; \"q\" AB😀 caf&eacute; &unknown; R&D \u{FFFD} \u{FFFD}"
        );
        assert_eq!(text("x&nbsp;&nbsp;y &mdash; z&hellip;"), "x y — z…");
        assert_eq!(text("trailing &"), "trailing &");
    }

    #[test]
    fn blockquotes_tables_rules_and_images() {
        assert_eq!(
            text("<blockquote><p>Quoted <i>text</i></p><p>More</p></blockquote><p>Plain</p>"),
            "> Quoted *text*\n\n> More\n\nPlain"
        );
        assert_eq!(
            text(
                "<table><tr><th>Name</th><th>Value</th></tr><tr><td>a</td><td>1</td></tr></table>"
            ),
            "Name | Value\na | 1"
        );
        assert_eq!(text("<p>a</p><hr><p>b</p>"), "a\n\n---\n\nb");
        assert_eq!(
            text(r#"<img src="a.png" alt="A  diagram"><img src="b.png"><img alt="">"#),
            "[image: A diagram]"
        );
    }

    #[test]
    fn malformed_markup_degrades_to_text() {
        assert_eq!(text("1 < 2 and 3 > 2"), "1 < 2 and 3 > 2");
        assert_eq!(text("a <b>bold"), "a **bold");
        assert_eq!(text("</p></div>stray closers"), "stray closers");
        assert_eq!(text("text <p class=\"unterminated"), "text");
        assert_eq!(text("<p title=\"a > b\">kept</p>"), "kept");
        assert_eq!(text("<p data-x=1 = hidden>kept</p>"), "kept");
        assert_eq!(text("<![CDATA[raw &amp; <b>]]> tail"), "raw &amp; <b> tail");
        assert_eq!(text("<!-- unterminated comment"), "");
        assert_eq!(text("<?xml version=\"1.0\"?><p>x</p>"), "x");
        assert_eq!(text(""), "");
        assert_eq!(text("<"), "<");
    }

    #[test]
    fn unclosed_head_does_not_swallow_the_body() {
        let converted = html_to_text("<html><head><title>T</title><body><p>Body</p></body></html>");
        assert_eq!(converted.title.as_deref(), Some("T"));
        assert_eq!(converted.text, "Body");
    }

    #[test]
    fn whitespace_is_collapsed_and_blank_lines_are_bounded() {
        assert_eq!(
            text(
                "<div>\n\n  <div> a </div>\n\n<div></div><div></div><p></p><p></p> <div>b</div>  </div>"
            ),
            "a\n\nb"
        );
        assert_eq!(text("<p>line<br><br><br><br>next</p>"), "line\n\nnext");
        assert_eq!(text("<span>a</span> <span>b</span><span>c</span>"), "a bc");
    }

    #[test]
    fn deep_nesting_is_handled_without_recursion() {
        let depth = 20_000;
        let html = format!(
            "{}deep{}",
            "<div><ul><li><blockquote>".repeat(depth),
            "</blockquote></li></ul></div>".repeat(depth)
        );
        let converted = text(&html);
        assert!(converted.ends_with("deep"));
        // Indentation stops growing at the nesting cap.
        assert!(converted.len() < 100);
    }

    #[test]
    fn non_ascii_text_survives() {
        assert_eq!(text("<p>日本語 <b>テキスト</b> — «ok»</p>"), "日本語 **テキスト** — «ok»");
        assert_eq!(text("<p title='é>'>ünïcödé</p>"), "ünïcödé");
    }

    #[test]
    fn textarea_content_is_text_not_markup() {
        assert_eq!(text("<textarea><b>not bold</b></textarea>"), "<b>not bold</b>");
    }
}
