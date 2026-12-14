//! The seam the agent runtime uses to show compiler feedback after an edit.

use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    time::Duration,
};

use tracing::debug;

use super::{LspManager, files::file_uri};
use crate::{FileDiagnostic, Severity, display_path, model::bounded_lines};

type Fingerprint = (PathBuf, Option<String>, Option<String>, String);

impl LspManager {
    /// Re-check `path` after it was edited and describe the errors the edit
    /// introduced, or `None` when there is nothing to report.
    ///
    /// The errors known before the call are the baseline; the file is then
    /// synced from disk and its diagnostics awaited for at most `timeout`.
    /// Errors that already existed (even if they moved to another line) are
    /// not repeated. New errors in *other* files are included when the server
    /// was already running, since an edit often breaks its callers.
    ///
    /// The first time a file is checked there is no baseline for it, so all of
    /// its errors are listed and the summary says so. Callers that want an
    /// exact diff can call [`LspManager::touch_file`] before editing.
    ///
    /// This never fails: a missing, crashed, or slow server yields `None`.
    /// The result is bounded by [`ManagerOptions::max_summary_lines`] and
    /// [`ManagerOptions::max_summary_bytes`].
    ///
    /// [`ManagerOptions::max_summary_lines`]: super::ManagerOptions::max_summary_lines
    /// [`ManagerOptions::max_summary_bytes`]: super::ManagerOptions::max_summary_bytes
    pub async fn diagnostics_after_edit(&self, path: &Path, timeout: Duration) -> Option<String> {
        let path = self.resolve_path(path).ok()?;
        if !self.handles(&path) {
            return None;
        }
        let uri = file_uri(&path).ok()?;
        let running_before = self.running();
        let had_baseline =
            running_before.iter().any(|running| running.client.document_version(&uri).is_some());
        let servers_before: HashSet<String> =
            running_before.iter().map(|running| running.id.clone()).collect();
        let mut baseline = self.error_baseline();
        drop(running_before);

        if let Err(error) = self.touch_file_with_timeout(&path, timeout).await {
            debug!(path = %path.display(), %error, "no diagnostics after edit");
            return None;
        }

        let mut fresh: Vec<FileDiagnostic> = Vec::new();
        for (file, diagnostics) in self.all_diagnostics().await {
            for diagnostic in diagnostics {
                if diagnostic.severity != Severity::Error {
                    continue;
                }
                // Other files only count when their server had a baseline.
                if file != path && !servers_before.contains(&diagnostic.server) {
                    continue;
                }
                match baseline.get_mut(&diagnostic.fingerprint()) {
                    Some(count) if *count > 0 => *count -= 1,
                    _ => fresh.push(diagnostic),
                }
            }
        }
        if fresh.is_empty() {
            return None;
        }
        // The edited file first, then the rest in path order.
        fresh.sort_by(|a, b| {
            (a.path != path, &a.path, a.start).cmp(&(b.path != path, &b.path, b.start))
        });

        let root = self.workspace_root();
        let shown = display_path(&path, root);
        let count = fresh.len();
        let noun = if count == 1 { "error" } else { "errors" };
        let header = if had_baseline {
            format!("LSP diagnostics: {count} new {noun} after editing {shown}")
        } else {
            format!(
                "LSP diagnostics: {count} {noun} after editing {shown} \
                 (first check of this file; some may predate the edit)"
            )
        };
        let options = &self.inner.options;
        let trailer_reserve = 32;
        let budget = options.max_summary_bytes.saturating_sub(header.len() + trailer_reserve);
        let (body, omitted) = bounded_lines(
            fresh.iter().map(|diagnostic| diagnostic.render(root)),
            options.max_summary_lines,
            budget,
        );
        let mut summary = header;
        if !body.is_empty() {
            summary.push('\n');
            summary.push_str(&body);
        }
        if omitted > 0 {
            summary.push_str(&format!("\n… and {omitted} more"));
        }
        Some(summary)
    }

    /// How many times each error is currently known, by position-independent
    /// identity.
    fn error_baseline(&self) -> HashMap<Fingerprint, usize> {
        let mut baseline: HashMap<Fingerprint, usize> = HashMap::new();
        for running in self.running() {
            for uri in running.client.diagnostic_uris() {
                let Ok(path) = uri.to_file_path() else { continue };
                for diagnostic in running.client.merged_diagnostics(&uri) {
                    if Severity::from_lsp(diagnostic.severity) != Severity::Error {
                        continue;
                    }
                    let code = diagnostic.code.map(|code| match code {
                        lsp_types::NumberOrString::Number(number) => number.to_string(),
                        lsp_types::NumberOrString::String(text) => text,
                    });
                    *baseline
                        .entry((path.clone(), diagnostic.source, code, diagnostic.message))
                        .or_default() += 1;
                }
            }
        }
        baseline
    }
}
