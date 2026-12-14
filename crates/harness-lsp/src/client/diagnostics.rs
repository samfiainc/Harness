use std::collections::{HashMap, VecDeque};

use lsp_types::{Diagnostic, PublishDiagnosticsParams, Url};
use tokio::time::Instant;

/// A bounded map that evicts the least recently written document.
struct Lru<V> {
    entries: HashMap<Url, V>,
    recency: VecDeque<Url>,
    capacity: usize,
}

impl<V> Lru<V> {
    fn new(capacity: usize) -> Self {
        Self { entries: HashMap::new(), recency: VecDeque::new(), capacity }
    }

    fn insert(&mut self, uri: Url, value: V) {
        if self.entries.insert(uri.clone(), value).is_some() {
            if let Some(index) = self.recency.iter().position(|cached| cached == &uri) {
                self.recency.remove(index);
            }
        }
        self.recency.push_back(uri);
        while self.entries.len() > self.capacity {
            match self.recency.pop_front() {
                Some(oldest) => self.entries.remove(&oldest),
                None => break,
            };
        }
    }

    fn get(&self, uri: &Url) -> Option<&V> {
        self.entries.get(uri)
    }

    fn remove(&mut self, uri: &Url) {
        if self.entries.remove(uri).is_some() {
            self.recency.retain(|cached| cached != uri);
        }
    }
}

/// The most recent `publishDiagnostics` for one document.
pub(super) struct Published {
    pub(super) params: PublishDiagnosticsParams,
    /// Position in the client's event order, comparable to document sync events.
    pub(super) seq: u64,
    pub(super) received_at: Instant,
}

/// The most recent pull-diagnostics report for one document.
pub(super) struct Pulled {
    pub(super) result_id: Option<String>,
    pub(super) items: Vec<Diagnostic>,
}

/// Bounded cache of pushed and pulled diagnostics per document.
pub(super) struct DiagnosticStore {
    pushed: Lru<Published>,
    pulled: Lru<Pulled>,
    max_per_document: usize,
}

impl DiagnosticStore {
    pub(super) fn new(max_documents: usize, max_per_document: usize) -> Self {
        Self { pushed: Lru::new(max_documents), pulled: Lru::new(max_documents), max_per_document }
    }

    pub(super) fn insert_pushed(&mut self, mut params: PublishDiagnosticsParams, seq: u64) {
        params.diagnostics.truncate(self.max_per_document);
        let uri = params.uri.clone();
        self.pushed.insert(uri, Published { params, seq, received_at: Instant::now() });
    }

    pub(super) fn insert_pulled(
        &mut self,
        uri: Url,
        result_id: Option<String>,
        mut items: Vec<Diagnostic>,
    ) {
        items.truncate(self.max_per_document);
        self.pulled.insert(uri, Pulled { result_id, items });
    }

    pub(super) fn pushed(&self, uri: &Url) -> Option<&Published> {
        self.pushed.get(uri)
    }

    pub(super) fn pulled(&self, uri: &Url) -> Option<&Pulled> {
        self.pulled.get(uri)
    }

    pub(super) fn remove(&mut self, uri: &Url) {
        self.pushed.remove(uri);
        self.pulled.remove(uri);
    }

    /// Pushed and pulled diagnostics for `uri`, without duplicates.
    pub(super) fn merged(&self, uri: &Url) -> Vec<Diagnostic> {
        let mut merged =
            self.pushed.get(uri).map(|entry| entry.params.diagnostics.clone()).unwrap_or_default();
        if let Some(pulled) = self.pulled.get(uri) {
            for diagnostic in &pulled.items {
                if !merged.contains(diagnostic) {
                    merged.push(diagnostic.clone());
                }
            }
        }
        merged
    }

    /// Every document that currently has cached diagnostics of either kind.
    pub(super) fn uris(&self) -> Vec<Url> {
        let mut uris: Vec<Url> = self.pushed.entries.keys().cloned().collect();
        uris.extend(
            self.pulled
                .entries
                .keys()
                .filter(|uri| !self.pushed.entries.contains_key(uri))
                .cloned(),
        );
        uris.sort();
        uris
    }
}
