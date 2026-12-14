//! Keeping servers in sync with files on disk and collecting diagnostics.

use std::{
    collections::{BTreeMap, HashMap},
    io,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use lsp_types::{Diagnostic, NumberOrString, Position, Url};
use tokio::{
    task::JoinSet,
    time::{Instant, timeout_at},
};
use tokio_util::sync::CancellationToken;
use tracing::debug;

use super::{LspManager, Running};
use crate::{
    DocumentSync, FileDiagnostic, FilePosition, LspClient, LspError, PositionEncoding,
    ServerDefinition, Severity, find_root, line_at,
};

/// What touching a file produced.
#[derive(Clone, Debug, Default)]
pub struct FileReport {
    /// The canonical path that was touched.
    pub path: PathBuf,
    /// Diagnostics for the file from every server, sorted by position.
    pub diagnostics: Vec<FileDiagnostic>,
    /// Ids of the servers that have the current version of the file.
    pub servers: Vec<String>,
    /// Why the report may be incomplete: no server for the file type, a
    /// server that is not installed, diagnostics that did not arrive in time.
    pub notes: Vec<String>,
}

/// How one server fared with a touched file.
struct SyncOutcome {
    /// Whether the server has the current version of the file.
    synced: bool,
    note: Option<String>,
}

/// A file as it is on disk right now.
pub(crate) struct Document {
    pub(crate) path: PathBuf,
    pub(crate) uri: Url,
    pub(crate) text: Arc<str>,
}

impl LspManager {
    /// Bring every matching server up to date with `path` as it is on disk
    /// (opening or changing the document), then wait for its diagnostics.
    ///
    /// Waits at most [`ManagerOptions::diagnostics_timeout`]. Servers that are
    /// missing, restarting, or slow do not fail the call; they are described
    /// in [`FileReport::notes`].
    ///
    /// [`ManagerOptions::diagnostics_timeout`]: super::ManagerOptions::diagnostics_timeout
    pub async fn touch_file(&self, path: &Path) -> Result<FileReport, LspError> {
        self.touch_file_with_timeout(path, self.inner.options.diagnostics_timeout).await
    }

    /// [`LspManager::touch_file`] with an explicit diagnostics wait.
    pub async fn touch_file_with_timeout(
        &self,
        path: &Path,
        wait: Duration,
    ) -> Result<FileReport, LspError> {
        let path = self.resolve_path(path)?;
        let mut report = FileReport { path: path.clone(), ..Default::default() };
        let definitions = self.definitions_for(&path);
        if definitions.is_empty() {
            report.notes.push(self.no_server_note(&path));
            return Ok(report);
        }
        let Some(document) = self.read_document(&path).await? else {
            self.forget(&path).await;
            report.notes.push("the file does not exist".to_owned());
            return Ok(report);
        };

        let document = Arc::new(document);
        let deadline = Instant::now() + wait;
        let mut tasks = JoinSet::new();
        for definition in definitions {
            let (manager, document) = (self.clone(), Arc::clone(&document));
            tasks.spawn(async move {
                let outcome = manager.sync_and_wait(&definition, &document, deadline, wait).await;
                (definition.id, outcome)
            });
        }
        let mut outcomes = Vec::new();
        while let Some(joined) = tasks.join_next().await {
            match joined {
                Ok(outcome) => outcomes.push(outcome),
                Err(error) => report.notes.push(format!("language server task failed: {error}")),
            }
        }
        outcomes.sort_by(|a, b| a.0.cmp(&b.0));
        for (id, outcome) in outcomes {
            match outcome {
                Ok(outcome) => {
                    if outcome.synced {
                        report.servers.push(id);
                    }
                    report.notes.extend(outcome.note);
                }
                Err(error) => report.notes.push(unavailable_note(&error)),
            }
        }
        report.diagnostics = self.diagnostics(&path).await?;
        Ok(report)
    }

    /// Cached diagnostics for `path` from every running server.
    ///
    /// This does not contact any server; call [`LspManager::touch_file`] first
    /// when the file may have changed.
    pub async fn diagnostics(&self, path: &Path) -> Result<Vec<FileDiagnostic>, LspError> {
        let path = self.resolve_path(path)?;
        let uri = file_uri(&path)?;
        let mut texts = Texts::new(self);
        let mut diagnostics = Vec::new();
        for running in self.running() {
            let raw = running.client.merged_diagnostics(&uri);
            self.convert_diagnostics(&mut texts, &running, &path, &uri, &raw, &mut diagnostics)
                .await;
        }
        sort_diagnostics(&mut diagnostics);
        Ok(diagnostics)
    }

    /// Cached diagnostics for every workspace file any running server has
    /// reported on, keyed by path. Files outside the workspace are left out.
    pub async fn all_diagnostics(&self) -> BTreeMap<PathBuf, Vec<FileDiagnostic>> {
        let mut texts = Texts::new(self);
        let mut all: BTreeMap<PathBuf, Vec<FileDiagnostic>> = BTreeMap::new();
        for running in self.running() {
            for uri in running.client.diagnostic_uris() {
                let Ok(path) = uri.to_file_path() else { continue };
                if !path.starts_with(&self.inner.workspace_root) {
                    continue;
                }
                let raw = running.client.merged_diagnostics(&uri);
                if raw.is_empty() {
                    continue;
                }
                let entry = all.entry(path.clone()).or_default();
                self.convert_diagnostics(&mut texts, &running, &path, &uri, &raw, entry).await;
            }
        }
        all.retain(|_, diagnostics| !diagnostics.is_empty());
        all.values_mut().for_each(sort_diagnostics);
        all
    }

    async fn convert_diagnostics(
        &self,
        texts: &mut Texts<'_>,
        running: &Running,
        path: &Path,
        uri: &Url,
        raw: &[Diagnostic],
        output: &mut Vec<FileDiagnostic>,
    ) {
        if raw.is_empty() {
            return;
        }
        let encoding = running.client.position_encoding();
        // Reading the file is only needed when a column has to be converted.
        let needs_text = encoding != PositionEncoding::Utf32
            && raw.iter().any(|d| d.range.start.character > 0 || d.range.end.character > 0);
        let text = if needs_text { texts.get(path, uri, &running.client).await } else { None };
        output.extend(raw.iter().map(|diagnostic| FileDiagnostic {
            path: path.to_path_buf(),
            start: from_wire(diagnostic.range.start, text.as_deref(), encoding),
            end: from_wire(diagnostic.range.end, text.as_deref(), encoding),
            severity: Severity::from_lsp(diagnostic.severity),
            source: diagnostic.source.clone(),
            code: diagnostic.code.as_ref().map(|code| match code {
                NumberOrString::Number(number) => number.to_string(),
                NumberOrString::String(text) => text.clone(),
            }),
            message: diagnostic.message.clone(),
            server: running.id.clone(),
        }));
    }

    /// Start (if needed) the server for `definition`, give it the document,
    /// and wait until `deadline` for its diagnostics.
    async fn sync_and_wait(
        &self,
        definition: &ServerDefinition,
        document: &Document,
        deadline: Instant,
        wait: Duration,
    ) -> Result<SyncOutcome, LspError> {
        // Start-up continues in the background if it outlasts the deadline.
        let Ok(synced) = timeout_at(deadline, self.sync(definition, document)).await else {
            return Ok(SyncOutcome {
                synced: false,
                note: Some(format!("{} is still starting", definition.id)),
            });
        };
        let (running, sync) = synced?;
        let client = &running.client;
        let done = |note| Ok(SyncOutcome { synced: true, note });
        if sync.changed {
            // Several servers (rust-analyzer's cargo check among them) only
            // run their full analysis when a file is saved.
            client.did_save(&document.uri).await?;
        } else if client.has_diagnostics(&document.uri)
            && !client.supports_pull_diagnostics()
            && !client.is_busy()
        {
            return done(None);
        }

        let slow = || Some(format!("{}: diagnostics were not ready within {wait:?}", running.id));
        let remaining = || deadline.saturating_duration_since(Instant::now());
        let debounce = self.inner.options.diagnostics_debounce;
        if client.supports_pull_diagnostics() {
            let pull = client.pull_diagnostics(&document.uri, CancellationToken::new());
            match timeout_at(deadline, pull).await {
                Ok(Ok(_)) => {
                    // A background check may still push more for this save.
                    client.wait_until_idle(debounce, remaining()).await;
                    return done(None);
                }
                Ok(Err(error)) => {
                    // Fall back to whatever the server pushes.
                    debug!(server = %running.id, %error, "pull diagnostics failed");
                }
                Err(_) => return done(slow()),
            }
        }
        match client.wait_for_diagnostics(&document.uri, sync.version, debounce, remaining()).await
        {
            Ok(_) => done(None),
            Err(LspError::Timeout { .. }) => done(slow()),
            Err(error) => Err(error),
        }
    }

    /// Make sure the server for `definition` has the current text of `document`.
    pub(crate) async fn sync(
        &self,
        definition: &ServerDefinition,
        document: &Document,
    ) -> Result<(Arc<Running>, DocumentSync), LspError> {
        let root = find_root(
            &document.path,
            &definition.root_markers,
            definition.root_strategy,
            &self.inner.workspace_root,
        );
        let running = self.server(definition, &root).await?;
        let language = definition.language_id(&document.path).unwrap_or("plaintext");
        let sync = running.client.sync_document(&document.uri, language, &document.text).await?;
        Ok((running, sync))
    }

    /// Close a file that no longer exists and drop its diagnostics.
    async fn forget(&self, path: &Path) {
        let Ok(uri) = file_uri(path) else { return };
        for running in self.running() {
            if let Err(error) = running.client.did_close(&uri).await {
                debug!(server = %running.id, %error, "could not close a deleted document");
            }
            running.client.clear_diagnostics(&uri);
        }
    }

    pub(crate) fn definitions_for(&self, path: &Path) -> Vec<ServerDefinition> {
        self.inner.registry.for_path(path).into_iter().cloned().collect()
    }

    pub(crate) fn no_server_note(&self, path: &Path) -> String {
        if !self.inner.registry.is_enabled() {
            return "language servers are disabled by configuration".to_owned();
        }
        match path.extension().and_then(|extension| extension.to_str()) {
            Some(extension) => format!("no language server is configured for .{extension} files"),
            None => "no language server is configured for files without an extension".to_owned(),
        }
    }

    /// Canonicalise `path` (absolute, or relative to the workspace root) and
    /// require it to be inside the workspace, following symlinks.
    pub(crate) fn resolve_path(&self, path: &Path) -> Result<PathBuf, LspError> {
        let root = &self.inner.workspace_root;
        let joined = if path.is_absolute() { path.to_path_buf() } else { root.join(path) };
        let resolved = std::fs::canonicalize(&joined).unwrap_or_else(|_| {
            // The file may have been deleted; resolve its directory instead.
            match (joined.parent().and_then(|p| std::fs::canonicalize(p).ok()), joined.file_name())
            {
                (Some(parent), Some(name)) => parent.join(name),
                _ => joined.clone(),
            }
        });
        let lexically_inside = !resolved
            .components()
            .any(|component| matches!(component, std::path::Component::ParentDir));
        if lexically_inside && resolved.starts_with(root) {
            Ok(resolved)
        } else {
            Err(LspError::OutsideWorkspace(path.to_path_buf()))
        }
    }

    /// Read a source file, refusing anything a language server should not get.
    /// A missing file is `Ok(None)`.
    pub(crate) async fn read_document(&self, path: &Path) -> Result<Option<Document>, LspError> {
        let refuse = |reason: String| LspError::File { path: path.to_path_buf(), reason };
        let metadata = match tokio::fs::metadata(path).await {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(refuse(error.to_string())),
        };
        if !metadata.is_file() {
            return Err(refuse("not a regular file".to_owned()));
        }
        let limit = self.inner.options.max_file_bytes;
        if metadata.len() > limit {
            return Err(refuse(format!(
                "{} bytes is over the {limit}-byte limit for language servers",
                metadata.len()
            )));
        }
        let bytes = match tokio::fs::read(path).await {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(refuse(error.to_string())),
        };
        let text = String::from_utf8(bytes).map_err(|_| refuse("not valid UTF-8".to_owned()))?;
        Ok(Some(Document { path: path.to_path_buf(), uri: file_uri(path)?, text: Arc::from(text) }))
    }
}

/// Per-call cache of file texts used to convert server columns.
///
/// For a document the server has open, the text the *server* saw is used, so
/// positions convert correctly even if the file changed on disk since.
pub(crate) struct Texts<'a> {
    manager: &'a LspManager,
    disk: HashMap<PathBuf, Option<Arc<str>>>,
}

impl<'a> Texts<'a> {
    pub(crate) fn new(manager: &'a LspManager) -> Self {
        Self { manager, disk: HashMap::new() }
    }

    pub(crate) async fn get(
        &mut self,
        path: &Path,
        uri: &Url,
        client: &LspClient,
    ) -> Option<Arc<str>> {
        if let Some(text) = client.document_text(uri) {
            return Some(text);
        }
        if let Some(cached) = self.disk.get(path) {
            return cached.clone();
        }
        // Never read outside the workspace on a server's say-so.
        let text = if path.starts_with(&self.manager.inner.workspace_root) {
            self.manager.read_document(path).await.ok().flatten().map(|document| document.text)
        } else {
            None
        };
        self.disk.insert(path.to_path_buf(), text.clone());
        text
    }
}

pub(crate) fn file_uri(path: &Path) -> Result<Url, LspError> {
    Url::from_file_path(path).map_err(|()| LspError::File {
        path: path.to_path_buf(),
        reason: "not an absolute path".to_owned(),
    })
}

/// Convert a server position to a one-based character position. Without the
/// line's text the column cannot be converted and is passed through.
pub(crate) fn from_wire(
    position: Position,
    text: Option<&str>,
    encoding: PositionEncoding,
) -> FilePosition {
    let column = text
        .and_then(|text| line_at(text, position.line as usize))
        .map_or(position.character as usize, |line| encoding.from_wire(line, position.character));
    FilePosition {
        line: position.line.saturating_add(1),
        column: u32::try_from(column).unwrap_or(u32::MAX).saturating_add(1),
    }
}

/// Convert a one-based character position to a server position.
pub(crate) fn to_wire(
    position: FilePosition,
    text: &str,
    encoding: PositionEncoding,
) -> Result<Position, LspError> {
    if position.line == 0 || position.column == 0 {
        return Err(LspError::InvalidPosition("lines and columns are 1-based".to_owned()));
    }
    let line_index = position.line - 1;
    let line = line_at(text, line_index as usize).ok_or_else(|| {
        LspError::InvalidPosition(format!(
            "line {} is past the end of the file ({} lines)",
            position.line,
            text.split('\n').count()
        ))
    })?;
    Ok(Position::new(line_index, encoding.to_wire(line, (position.column - 1) as usize)))
}

fn sort_diagnostics(diagnostics: &mut Vec<FileDiagnostic>) {
    diagnostics.sort_by(|a, b| {
        (a.start, a.severity, &a.message, &a.server)
            .cmp(&(b.start, b.severity, &b.message, &b.server))
    });
    // Two servers (or push and pull) reporting the very same problem.
    diagnostics.dedup_by(|a, b| {
        a.start == b.start && a.message == b.message && a.source == b.source && a.code == b.code
    });
}

fn unavailable_note(error: &LspError) -> String {
    match error {
        LspError::Unavailable(reason) => reason.clone(),
        other => other.to_string(),
    }
}
