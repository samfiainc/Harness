//! Symbol navigation in workspace coordinates.

use std::{path::Path, sync::Arc};

use lsp_types::{
    CodeActionOrCommand, DocumentChangeOperation, DocumentChanges, DocumentSymbol,
    DocumentSymbolResponse, HoverContents, Location, MarkedString, OneOf, Range, ResourceOp,
    SymbolKind, TextEdit, Url, WorkspaceEdit, WorkspaceSymbolResponse,
};
use tokio_util::sync::CancellationToken;
use tracing::debug;

use super::{
    LspManager, Running,
    files::{Document, Texts, from_wire, to_wire},
};
use crate::{
    CodeActionSummary, EditPreview, FileEdits, FileLocation, FilePosition, LspClient, LspError,
    RenamePreview, SymbolEntry, line_at, model::symbol_kind_name,
};

/// A bounded list plus how many items the server returned.
///
/// `total` can exceed `items.len()` for two reasons: the result limit cut the
/// list (`limited`), or entries were dropped because they were duplicates or
/// did not refer to files.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Listing<T> {
    pub items: Vec<T>,
    pub total: usize,
    /// Whether [`ManagerOptions::max_results`] cut the list short.
    ///
    /// [`ManagerOptions::max_results`]: super::ManagerOptions::max_results
    pub limited: bool,
}

impl<T> Listing<T> {
    /// Whether there were more results than are in `items`.
    #[must_use]
    pub fn is_truncated(&self) -> bool {
        self.limited
    }

    fn bounded(mut items: Vec<T>, limit: usize) -> Self {
        let total = items.len();
        items.truncate(limit);
        Self { limited: total > items.len(), items, total }
    }
}

impl LspManager {
    /// Where the symbol at `position` is defined.
    pub async fn definition(
        &self,
        path: &Path,
        position: FilePosition,
    ) -> Result<Listing<FileLocation>, LspError> {
        let (running, document) =
            self.target(path, "definitionProvider", "go to definition").await?;
        let wire = to_wire(position, &document.text, running.client.position_encoding())?;
        let locations = running.client.definition(&document.uri, wire, token()).await?;
        Ok(self.locations(&running.client, locations).await)
    }

    /// Where the type of the symbol at `position` is defined.
    pub async fn type_definition(
        &self,
        path: &Path,
        position: FilePosition,
    ) -> Result<Listing<FileLocation>, LspError> {
        let (running, document) =
            self.target(path, "typeDefinitionProvider", "go to type definition").await?;
        let wire = to_wire(position, &document.text, running.client.position_encoding())?;
        let locations = running.client.type_definition(&document.uri, wire, token()).await?;
        Ok(self.locations(&running.client, locations).await)
    }

    /// Implementations of the trait, interface, or method at `position`.
    pub async fn implementation(
        &self,
        path: &Path,
        position: FilePosition,
    ) -> Result<Listing<FileLocation>, LspError> {
        let (running, document) =
            self.target(path, "implementationProvider", "go to implementation").await?;
        let wire = to_wire(position, &document.text, running.client.position_encoding())?;
        let locations = running.client.implementation(&document.uri, wire, token()).await?;
        Ok(self.locations(&running.client, locations).await)
    }

    /// Every reference to the symbol at `position`.
    pub async fn references(
        &self,
        path: &Path,
        position: FilePosition,
        include_declaration: bool,
    ) -> Result<Listing<FileLocation>, LspError> {
        let (running, document) =
            self.target(path, "referencesProvider", "find references").await?;
        let wire = to_wire(position, &document.text, running.client.position_encoding())?;
        let locations =
            running.client.references(&document.uri, wire, include_declaration, token()).await?;
        Ok(self.locations(&running.client, locations).await)
    }

    /// Type and documentation for the symbol at `position`, as Markdown.
    pub async fn hover(
        &self,
        path: &Path,
        position: FilePosition,
    ) -> Result<Option<String>, LspError> {
        let (running, document) = self.target(path, "hoverProvider", "hover").await?;
        let wire = to_wire(position, &document.text, running.client.position_encoding())?;
        let hover = running.client.hover(&document.uri, wire, token()).await?;
        Ok(hover.map(|hover| hover_text(hover.contents)).filter(|text| !text.trim().is_empty()))
    }

    /// The outline of a file, parents before their children.
    pub async fn document_symbols(&self, path: &Path) -> Result<Listing<SymbolEntry>, LspError> {
        let (running, document) =
            self.target(path, "documentSymbolProvider", "document symbols").await?;
        let encoding = running.client.position_encoding();
        let text = Some(&*document.text);
        let span = |range: Range| FileLocation {
            path: document.path.clone(),
            start: from_wire(range.start, text, encoding),
            end: from_wire(range.end, text, encoding),
            text: source_line(text, range.start.line),
        };
        let mut entries = Vec::new();
        match running.client.document_symbols(&document.uri, token()).await? {
            None => {}
            Some(DocumentSymbolResponse::Nested(symbols)) => {
                flatten_outline(&symbols, 0, &span, &mut entries);
            }
            Some(DocumentSymbolResponse::Flat(symbols)) => {
                entries.extend(symbols.into_iter().map(|symbol| SymbolEntry {
                    name: symbol.name,
                    kind: symbol_kind_name(symbol.kind),
                    container: symbol.container_name.filter(|name| !name.is_empty()),
                    detail: None,
                    location: span(symbol.location.range),
                    depth: 0,
                }));
            }
        }
        Ok(Listing::bounded(entries, self.inner.options.max_results))
    }

    /// Symbols matching `query` across the workspace.
    ///
    /// Only running servers are asked. Pass a `hint` file to start the server
    /// for its language first; without any running server the call fails.
    pub async fn workspace_symbols(
        &self,
        query: &str,
        hint: Option<&Path>,
    ) -> Result<Listing<SymbolEntry>, LspError> {
        let mut problems = Vec::new();
        if let Some(hint) = hint {
            let path = self.resolve_path(hint)?;
            match self.read_document(&path).await? {
                Some(document) => {
                    for definition in self.definitions_for(&path) {
                        if let Err(error) = self.sync(&definition, &document).await {
                            problems.push(error.to_string());
                        }
                    }
                }
                None => problems.push(format!("{} does not exist", hint.display())),
            }
        }
        let servers: Vec<Arc<Running>> = self
            .running()
            .into_iter()
            .filter(|running| running.client.supports("workspaceSymbolProvider"))
            .collect();
        if servers.is_empty() {
            problems.insert(
                0,
                "no running language server supports workspace symbols; pass the path of a \
                 source file so the server for its language can be started"
                    .to_owned(),
            );
            return Err(LspError::Unavailable(problems.join("; ")));
        }

        let mut entries = Vec::new();
        let mut failure = None;
        let mut texts = Texts::new(self);
        for running in &servers {
            let response = match running.client.workspace_symbols(query, token()).await {
                Ok(response) => response,
                Err(error) => {
                    debug!(server = %running.id, %error, "workspace symbol query failed");
                    failure = Some(error);
                    continue;
                }
            };
            let raw: Vec<RawSymbol> = match response {
                None => Vec::new(),
                Some(WorkspaceSymbolResponse::Flat(symbols)) => symbols
                    .into_iter()
                    .map(|symbol| RawSymbol {
                        name: symbol.name,
                        kind: symbol.kind,
                        container: symbol.container_name,
                        uri: symbol.location.uri,
                        range: Some(symbol.location.range),
                    })
                    .collect(),
                Some(WorkspaceSymbolResponse::Nested(symbols)) => symbols
                    .into_iter()
                    .map(|symbol| {
                        let (uri, range) = match symbol.location {
                            OneOf::Left(location) => (location.uri, Some(location.range)),
                            OneOf::Right(location) => (location.uri, None),
                        };
                        RawSymbol {
                            name: symbol.name,
                            kind: symbol.kind,
                            container: symbol.container_name,
                            uri,
                            range,
                        }
                    })
                    .collect(),
            };
            for RawSymbol { name, kind, container, uri, range } in raw {
                let location = Location { uri, range: range.unwrap_or_default() };
                let Some(location) = self.location(&mut texts, &running.client, &location).await
                else {
                    continue;
                };
                entries.push(SymbolEntry {
                    name,
                    kind: symbol_kind_name(kind),
                    container: container.filter(|name| !name.is_empty()),
                    detail: None,
                    location,
                    depth: 0,
                });
            }
        }
        if entries.is_empty() {
            if let Some(error) = failure {
                return Err(error);
            }
        }
        Ok(Listing::bounded(entries, self.inner.options.max_results))
    }

    /// What renaming the symbol at `position` to `new_name` would change.
    /// Nothing is written; the server's edit is only described.
    pub async fn rename(
        &self,
        path: &Path,
        position: FilePosition,
        new_name: &str,
    ) -> Result<RenamePreview, LspError> {
        if new_name.trim().is_empty() {
            return Err(LspError::InvalidPosition("the new name must not be empty".to_owned()));
        }
        let (running, document) = self.target(path, "renameProvider", "rename").await?;
        let wire = to_wire(position, &document.text, running.client.position_encoding())?;
        let edit = running.client.rename(&document.uri, wire, new_name, token()).await?;
        Ok(match edit {
            Some(edit) => self.preview(&running.client, edit).await,
            None => RenamePreview::default(),
        })
    }

    /// Code actions (quick fixes, refactorings) offered for a range.
    pub async fn code_actions(
        &self,
        path: &Path,
        start: FilePosition,
        end: FilePosition,
    ) -> Result<Vec<CodeActionSummary>, LspError> {
        let (running, document) = self.target(path, "codeActionProvider", "code actions").await?;
        let encoding = running.client.position_encoding();
        let range = Range::new(
            to_wire(start, &document.text, encoding)?,
            to_wire(end, &document.text, encoding)?,
        );
        // Quick fixes are computed for the diagnostics the request carries.
        let overlapping = running
            .client
            .merged_diagnostics(&document.uri)
            .into_iter()
            .filter(|d| d.range.start <= range.end && d.range.end >= range.start)
            .collect();
        let actions =
            running.client.code_actions(&document.uri, range, overlapping, token()).await?;
        let mut summaries: Vec<CodeActionSummary> = actions
            .into_iter()
            .map(|action| match action {
                CodeActionOrCommand::CodeAction(action) => CodeActionSummary {
                    title: action.title,
                    kind: action.kind.map(|kind| kind.as_str().to_owned()),
                    preferred: action.is_preferred.unwrap_or(false),
                },
                CodeActionOrCommand::Command(command) => {
                    CodeActionSummary { title: command.title, kind: None, preferred: false }
                }
            })
            .collect();
        summaries.truncate(self.inner.options.max_results);
        Ok(summaries)
    }

    /// Find `symbol` as a whole word in `path`, preferring the occurrence on
    /// or nearest to `line_hint` (one-based). This lets a caller name what it
    /// means instead of counting columns.
    pub async fn locate(
        &self,
        path: &Path,
        symbol: &str,
        line_hint: Option<u32>,
    ) -> Result<FilePosition, LspError> {
        let resolved = self.resolve_path(path)?;
        let document = self.read_document(&resolved).await?.ok_or_else(|| LspError::File {
            path: path.to_path_buf(),
            reason: "the file does not exist".to_owned(),
        })?;
        locate_symbol(&document.text, symbol, line_hint).ok_or_else(|| {
            LspError::InvalidPosition(format!(
                "`{symbol}` does not occur as a whole word in {}",
                path.display()
            ))
        })
    }

    /// The first server for `path` that supports `capability`, with the
    /// current text of the file synced to it.
    async fn target(
        &self,
        path: &Path,
        capability: &str,
        action: &str,
    ) -> Result<(Arc<Running>, Document), LspError> {
        let resolved = self.resolve_path(path)?;
        let definitions = self.definitions_for(&resolved);
        if definitions.is_empty() {
            return Err(LspError::Unavailable(self.no_server_note(&resolved)));
        }
        let document = self.read_document(&resolved).await?.ok_or_else(|| LspError::File {
            path: path.to_path_buf(),
            reason: "the file does not exist".to_owned(),
        })?;
        let mut problems = Vec::new();
        for definition in definitions {
            match self.sync(&definition, &document).await {
                Ok((running, _)) if running.client.supports(capability) => {
                    return Ok((running, document));
                }
                Ok((running, _)) => {
                    problems.push(format!("{} does not support {action}", running.id))
                }
                Err(LspError::Unavailable(reason)) => problems.push(reason),
                Err(error) => problems.push(error.to_string()),
            }
        }
        Err(LspError::Unavailable(problems.join("; ")))
    }

    async fn locations(&self, client: &LspClient, raw: Vec<Location>) -> Listing<FileLocation> {
        let mut texts = Texts::new(self);
        let total = raw.len();
        let limit = self.inner.options.max_results;
        let mut locations = Vec::new();
        for location in raw.iter().take(limit) {
            if let Some(location) = self.location(&mut texts, client, location).await {
                locations.push(location);
            }
        }
        locations.sort_by(|a, b| (&a.path, a.start).cmp(&(&b.path, b.start)));
        locations.dedup();
        Listing { total, limited: total > limit, items: locations }
    }

    /// Convert a server location; `None` for anything that is not a file.
    async fn location(
        &self,
        texts: &mut Texts<'_>,
        client: &LspClient,
        location: &Location,
    ) -> Option<FileLocation> {
        let path = location.uri.to_file_path().ok()?;
        let text = texts.get(&path, &location.uri, client).await;
        let encoding = client.position_encoding();
        Some(FileLocation {
            start: from_wire(location.range.start, text.as_deref(), encoding),
            end: from_wire(location.range.end, text.as_deref(), encoding),
            text: source_line(text.as_deref(), location.range.start.line),
            path,
        })
    }

    async fn preview(&self, client: &LspClient, edit: WorkspaceEdit) -> RenamePreview {
        let mut per_file: Vec<(Url, Vec<TextEdit>)> = Vec::new();
        let mut preview = RenamePreview::default();
        let mut add = |uri: Url, edits: Vec<TextEdit>| match per_file
            .iter_mut()
            .find(|(existing, _)| *existing == uri)
        {
            Some((_, existing)) => existing.extend(edits),
            None => per_file.push((uri, edits)),
        };
        for (uri, edits) in edit.changes.unwrap_or_default() {
            add(uri, edits);
        }
        let plain = |edits: Vec<OneOf<TextEdit, lsp_types::AnnotatedTextEdit>>| {
            edits
                .into_iter()
                .map(|edit| match edit {
                    OneOf::Left(edit) => edit,
                    OneOf::Right(annotated) => annotated.text_edit,
                })
                .collect::<Vec<_>>()
        };
        match edit.document_changes {
            None => {}
            Some(DocumentChanges::Edits(changes)) => {
                for change in changes {
                    add(change.text_document.uri, plain(change.edits));
                }
            }
            Some(DocumentChanges::Operations(operations)) => {
                for operation in operations {
                    match operation {
                        DocumentChangeOperation::Edit(change) => {
                            add(change.text_document.uri, plain(change.edits));
                        }
                        DocumentChangeOperation::Op(operation) => {
                            preview.resource_operations.push(self.describe_operation(&operation));
                        }
                    }
                }
            }
        }

        let mut budget = self.inner.options.max_results;
        let mut texts = Texts::new(self);
        for (uri, mut edits) in per_file {
            let Ok(path) = uri.to_file_path() else { continue };
            edits.sort_by_key(|edit| (edit.range.start.line, edit.range.start.character));
            if edits.len() > budget {
                preview.truncated = true;
                edits.truncate(budget);
            }
            budget -= edits.len();
            if edits.is_empty() {
                continue;
            }
            let text = texts.get(&path, &uri, client).await;
            let encoding = client.position_encoding();
            let edits = edits
                .into_iter()
                .map(|edit| {
                    let start = from_wire(edit.range.start, text.as_deref(), encoding);
                    let end = from_wire(edit.range.end, text.as_deref(), encoding);
                    let old_text = (start.line == end.line)
                        .then(|| line_at(text.as_deref()?, edit.range.start.line as usize))
                        .flatten()
                        .map(|line| {
                            line.chars()
                                .skip((start.column - 1) as usize)
                                .take(end.column.saturating_sub(start.column) as usize)
                                .collect::<String>()
                        });
                    EditPreview { start, end, old_text, new_text: edit.new_text }
                })
                .collect();
            preview.files.push(FileEdits { path, edits });
        }
        preview.files.sort_by(|a, b| a.path.cmp(&b.path));
        preview
    }

    fn describe_operation(&self, operation: &ResourceOp) -> String {
        let show = |uri: &Url| match uri.to_file_path() {
            Ok(path) => crate::display_path(&path, &self.inner.workspace_root),
            Err(()) => uri.to_string(),
        };
        match operation {
            ResourceOp::Create(create) => format!("create {}", show(&create.uri)),
            ResourceOp::Rename(rename) => {
                format!("rename {} -> {}", show(&rename.old_uri), show(&rename.new_uri))
            }
            ResourceOp::Delete(delete) => format!("delete {}", show(&delete.uri)),
        }
    }
}

/// A workspace symbol in either of the two protocol shapes.
struct RawSymbol {
    name: String,
    kind: SymbolKind,
    container: Option<String>,
    uri: Url,
    /// Absent when the server defers the range to `workspaceSymbol/resolve`.
    range: Option<Range>,
}

fn token() -> CancellationToken {
    CancellationToken::new()
}

fn source_line(text: Option<&str>, line: u32) -> Option<String> {
    line_at(text?, line as usize).map(|line| line.trim().to_owned())
}

fn flatten_outline(
    symbols: &[DocumentSymbol],
    depth: usize,
    span: &impl Fn(Range) -> FileLocation,
    output: &mut Vec<SymbolEntry>,
) {
    // Pathological outlines must not blow the stack.
    const MAX_DEPTH: usize = 64;
    for symbol in symbols {
        output.push(SymbolEntry {
            name: symbol.name.clone(),
            kind: symbol_kind_name(symbol.kind),
            container: None,
            detail: symbol.detail.clone().filter(|detail| !detail.is_empty()),
            location: span(symbol.selection_range),
            depth,
        });
        if let Some(children) = symbol.children.as_deref().filter(|_| depth < MAX_DEPTH) {
            flatten_outline(children, depth + 1, span, output);
        }
    }
}

fn hover_text(contents: HoverContents) -> String {
    let marked = |marked: MarkedString| match marked {
        MarkedString::String(text) => text,
        MarkedString::LanguageString(code) => {
            format!("```{}\n{}\n```", code.language, code.value)
        }
    };
    match contents {
        HoverContents::Scalar(single) => marked(single),
        HoverContents::Array(parts) => {
            parts.into_iter().map(marked).collect::<Vec<_>>().join("\n\n")
        }
        HoverContents::Markup(markup) => markup.value,
    }
}

/// Find `symbol` as a whole word in `text`, nearest to `line_hint` (one-based).
/// Ties between equally distant lines go to the earlier line.
#[must_use]
pub fn locate_symbol(text: &str, symbol: &str, line_hint: Option<u32>) -> Option<FilePosition> {
    if symbol.is_empty() {
        return None;
    }
    let hint = line_hint.map_or(0, |line| i64::from(line.saturating_sub(1)));
    text.split('\n')
        .enumerate()
        .filter_map(|(index, line)| {
            let column = find_word(line.strip_suffix('\r').unwrap_or(line), symbol)?;
            let index = u32::try_from(index).ok()?;
            Some((index, column))
        })
        .min_by_key(|(index, _)| ((i64::from(*index) - hint).abs(), *index))
        .map(|(index, column)| FilePosition::new(index + 1, column + 1))
}

/// Zero-based character column of the first whole-word occurrence.
fn find_word(line: &str, word: &str) -> Option<u32> {
    let is_word = |character: char| character.is_alphanumeric() || character == '_';
    let mut from = 0;
    while let Some(found) = line[from..].find(word) {
        let start = from + found;
        let end = start + word.len();
        let before = line[..start].chars().next_back();
        let after = line[end..].chars().next();
        // Only require a boundary on sides where the needle itself is a word
        // character, so operators and `::`-qualified names can be found too.
        let starts_clean =
            !word.chars().next().is_some_and(is_word) || !before.is_some_and(is_word);
        let ends_clean =
            !word.chars().next_back().is_some_and(is_word) || !after.is_some_and(is_word);
        if starts_clean && ends_clean {
            return u32::try_from(line[..start].chars().count()).ok();
        }
        from = start + line[start..].chars().next().map_or(1, char::len_utf8);
    }
    None
}

#[cfg(test)]
mod tests {
    use lsp_types::{LanguageString, MarkupContent, MarkupKind};

    use super::*;

    #[test]
    fn locates_whole_words_nearest_to_the_hint() {
        let text = "fn parse() {}\nlet parsed = parse();\n// parse later\nparse_all();\n";
        // `parsed` and `parse_all` are different words.
        assert_eq!(locate_symbol(text, "parse", None), Some(FilePosition::new(1, 4)));
        assert_eq!(locate_symbol(text, "parse", Some(2)), Some(FilePosition::new(2, 14)));
        assert_eq!(locate_symbol(text, "parse", Some(4)), Some(FilePosition::new(3, 4)));
        assert_eq!(locate_symbol(text, "parse", Some(400)), Some(FilePosition::new(3, 4)));
        assert_eq!(locate_symbol(text, "parse_all", Some(1)), Some(FilePosition::new(4, 1)));
        assert_eq!(locate_symbol(text, "missing", Some(1)), None);
        assert_eq!(locate_symbol(text, "", Some(1)), None);
    }

    #[test]
    fn equally_distant_matches_prefer_the_earlier_line() {
        let text = "x\n\nx\n";
        assert_eq!(locate_symbol(text, "x", Some(2)), Some(FilePosition::new(1, 1)));
    }

    #[test]
    fn located_columns_count_characters_not_bytes() {
        let text = "let 名前 = \"😀\"; value";
        assert_eq!(locate_symbol(text, "value", None), Some(FilePosition::new(1, 15)));
        assert_eq!(locate_symbol(text, "名前", None), Some(FilePosition::new(1, 5)));
        // CRLF line endings do not leak into matching.
        assert_eq!(locate_symbol("a\r\nvalue\r\n", "value", None), Some(FilePosition::new(2, 1)));
    }

    #[test]
    fn non_word_needles_and_overlaps_are_handled() {
        assert_eq!(find_word("a::b::c", "b::c"), Some(3));
        assert_eq!(find_word("x += 1", "+="), Some(2));
        assert_eq!(find_word("aaa aa", "aa"), Some(4));
        assert_eq!(find_word("foo.bar", "bar"), Some(4));
        assert_eq!(find_word("foobar", "bar"), None);
        assert_eq!(find_word("ééé é", "é"), Some(4));
    }

    #[test]
    fn hover_contents_flatten_to_markdown() {
        let markup = HoverContents::Markup(MarkupContent {
            kind: MarkupKind::Markdown,
            value: "**doc**".to_owned(),
        });
        assert_eq!(hover_text(markup), "**doc**");
        let array = HoverContents::Array(vec![
            MarkedString::LanguageString(LanguageString {
                language: "rust".to_owned(),
                value: "fn main()".to_owned(),
            }),
            MarkedString::String("Entry point.".to_owned()),
        ]);
        assert_eq!(hover_text(array), "```rust\nfn main()\n```\n\nEntry point.");
        assert_eq!(hover_text(HoverContents::Scalar(MarkedString::String("x".into()))), "x");
    }

    #[test]
    fn listings_report_truncation() {
        let listing = Listing::bounded(vec![1, 2, 3], 2);
        assert_eq!(listing.items, [1, 2]);
        assert_eq!(listing.total, 3);
        assert!(listing.is_truncated());
        assert!(!Listing::bounded(vec![1], 2).is_truncated());
    }
}
