use std::{
    collections::BTreeMap,
    fs::Metadata,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::SystemTime,
};

use ignore::WalkBuilder;

use crate::{ToolError, Workspace};

/// An incrementally refreshed, ignore-aware index of regular workspace files.
///
/// Walking and metadata checks are repeated for each snapshot, while entries with
/// unchanged metadata fingerprints are reused. The index never follows symbolic
/// links and retains at most the configured number of entries.
#[derive(Debug)]
pub struct FileIndex {
    workspace: Workspace,
    max_entries: usize,
    state: Mutex<IndexState>,
}

#[derive(Debug, Default)]
struct IndexState {
    entries: BTreeMap<PathBuf, FileIndexEntry>,
}

/// Metadata used to determine whether a cached file entry can be reused.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct MetadataFingerprint {
    size: u64,
    modified: Option<SystemTime>,
    #[cfg(unix)]
    device: u64,
    #[cfg(unix)]
    inode: u64,
    #[cfg(unix)]
    changed_seconds: i64,
    #[cfg(unix)]
    changed_nanoseconds: i64,
}

impl MetadataFingerprint {
    fn from_metadata(metadata: &Metadata) -> Self {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;

        Self {
            size: metadata.len(),
            modified: metadata.modified().ok(),
            #[cfg(unix)]
            device: metadata.dev(),
            #[cfg(unix)]
            inode: metadata.ino(),
            #[cfg(unix)]
            changed_seconds: metadata.ctime(),
            #[cfg(unix)]
            changed_nanoseconds: metadata.ctime_nsec(),
        }
    }

    #[must_use]
    pub fn size(&self) -> u64 {
        self.size
    }

    #[must_use]
    pub fn modified(&self) -> Option<SystemTime> {
        self.modified
    }
}

/// A regular file in a [`FileIndexSnapshot`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FileIndexEntry {
    path: PathBuf,
    fingerprint: MetadataFingerprint,
}

impl FileIndexEntry {
    /// The file path relative to the canonical workspace root.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    #[must_use]
    pub fn size(&self) -> u64 {
        self.fingerprint.size()
    }

    #[must_use]
    pub fn modified(&self) -> Option<SystemTime> {
        self.fingerprint.modified()
    }

    #[must_use]
    pub fn fingerprint(&self) -> &MetadataFingerprint {
        &self.fingerprint
    }
}

/// An immutable, deterministically ordered view of a file index.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FileIndexSnapshot {
    entries: Arc<[FileIndexEntry]>,
    truncated: bool,
}

impl FileIndexSnapshot {
    #[must_use]
    pub fn entries(&self) -> &[FileIndexEntry] {
        &self.entries
    }

    /// Whether the entry limit excluded at least one additional regular file.
    #[must_use]
    pub fn is_truncated(&self) -> bool {
        self.truncated
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    #[must_use]
    pub fn get(&self, path: impl AsRef<Path>) -> Option<&FileIndexEntry> {
        let path = path.as_ref();
        self.entries
            .binary_search_by(|entry| entry.path.as_path().cmp(path))
            .ok()
            .map(|index| &self.entries[index])
    }
}

struct Scan {
    entries: BTreeMap<PathBuf, FileIndexEntry>,
    truncated: bool,
}

impl FileIndex {
    pub fn new(root: impl Into<PathBuf>, max_entries: usize) -> Result<Self, ToolError> {
        Ok(Self {
            workspace: Workspace::new(root)?,
            max_entries,
            state: Mutex::new(IndexState::default()),
        })
    }

    #[must_use]
    pub fn root(&self) -> &Path {
        self.workspace.root()
    }

    #[must_use]
    pub fn max_entries(&self) -> usize {
        self.max_entries
    }

    /// Refresh the index and return a sorted snapshot capped at `max_entries`.
    ///
    /// Ignore files are evaluated on every call. Entries which cannot be traversed
    /// or inspected are omitted from this snapshot rather than retained as stale data.
    pub fn snapshot(&self) -> Result<FileIndexSnapshot, ToolError> {
        let mut state = self.state();
        let scan = self.scan(&state.entries);
        state.entries = scan.entries;
        Ok(FileIndexSnapshot {
            entries: state.entries.values().cloned().collect::<Vec<_>>().into(),
            truncated: scan.truncated,
        })
    }

    /// Forget all cached entries. The next snapshot performs a full cache rebuild.
    pub fn invalidate(&self) {
        self.state().entries.clear();
    }

    /// Forget a cached file or directory subtree.
    ///
    /// Returns the number of cached entries removed. Paths must be relative to
    /// the workspace and may not escape it, including through symbolic links.
    /// Invalidating the root clears the index.
    pub fn invalidate_path(&self, path: impl AsRef<Path>) -> Result<usize, ToolError> {
        let resolved = self.workspace.resolve(path)?;
        let relative = resolved
            .strip_prefix(self.root())
            .expect("workspace resolution returns a path below its root");
        let mut state = self.state();
        let previous_len = state.entries.len();
        if relative.as_os_str().is_empty() {
            state.entries.clear();
        } else {
            state.entries.retain(|path, _| !path.starts_with(relative));
        }
        Ok(previous_len - state.entries.len())
    }

    fn state(&self) -> MutexGuard<'_, IndexState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn scan(&self, previous: &BTreeMap<PathBuf, FileIndexEntry>) -> Scan {
        let walker = WalkBuilder::new(self.root())
            .git_ignore(true)
            .git_global(true)
            .git_exclude(true)
            .follow_links(false)
            .sort_by_file_path(Path::cmp)
            .build();
        let mut entries = BTreeMap::new();
        let mut truncated = false;

        for entry in walker {
            let Ok(entry) = entry else { continue };
            if entry.depth() == 0
                || entry.path_is_symlink()
                || !entry.file_type().is_some_and(|kind| kind.is_file())
            {
                continue;
            }
            if entries.len() == self.max_entries {
                truncated = true;
                break;
            }
            let Ok(relative) = entry.path().strip_prefix(self.root()) else { continue };
            let Ok(metadata) = entry.metadata() else { continue };
            if !metadata.is_file() {
                continue;
            }
            let fingerprint = MetadataFingerprint::from_metadata(&metadata);
            let entry = previous
                .get(relative)
                .filter(|entry| entry.fingerprint == fingerprint)
                .cloned()
                .unwrap_or_else(|| FileIndexEntry { path: relative.to_path_buf(), fingerprint });
            entries.insert(relative.to_path_buf(), entry);
        }

        Scan { entries, truncated }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use tempfile::tempdir;

    use super::*;

    fn paths(snapshot: &FileIndexSnapshot) -> Vec<&Path> {
        snapshot.entries().iter().map(FileIndexEntry::path).collect()
    }

    #[test]
    fn refreshes_changes_and_reuses_unchanged_snapshots() {
        let temp = tempdir().unwrap();
        fs::write(temp.path().join("a.txt"), "a").unwrap();
        let index = FileIndex::new(temp.path(), 10).unwrap();

        let initial = index.snapshot().unwrap();
        assert_eq!(initial.entries()[0].size(), 1);
        assert_eq!(index.snapshot().unwrap(), initial);

        fs::write(temp.path().join("a.txt"), "updated").unwrap();
        fs::write(temp.path().join("b.txt"), "b").unwrap();
        let updated = index.snapshot().unwrap();
        assert_eq!(updated.get("a.txt").unwrap().size(), 7);
        assert_eq!(paths(&updated), [Path::new("a.txt"), Path::new("b.txt")]);

        fs::remove_file(temp.path().join("a.txt")).unwrap();
        assert_eq!(paths(&index.snapshot().unwrap()), [Path::new("b.txt")]);
    }

    #[test]
    fn respects_gitignore_and_refreshes_ignore_rules() {
        let temp = tempdir().unwrap();
        fs::create_dir(temp.path().join(".git")).unwrap();
        fs::write(temp.path().join(".gitignore"), "ignored.txt\n").unwrap();
        fs::write(temp.path().join("ignored.txt"), "ignored").unwrap();
        fs::write(temp.path().join("visible.txt"), "visible").unwrap();
        let index = FileIndex::new(temp.path(), 10).unwrap();

        assert_eq!(paths(&index.snapshot().unwrap()), [Path::new("visible.txt")]);

        fs::write(temp.path().join(".gitignore"), "").unwrap();
        let snapshot = index.snapshot().unwrap();
        assert!(snapshot.get("ignored.txt").is_some());
        assert!(snapshot.get("visible.txt").is_some());
    }

    #[test]
    fn bounds_snapshots_deterministically() {
        let temp = tempdir().unwrap();
        for name in ["c.txt", "a.txt", "b.txt"] {
            fs::write(temp.path().join(name), name).unwrap();
        }
        let index = FileIndex::new(temp.path(), 2).unwrap();

        let snapshot = index.snapshot().unwrap();
        assert_eq!(paths(&snapshot), [Path::new("a.txt"), Path::new("b.txt")]);
        assert!(snapshot.is_truncated());
        assert_eq!(index.snapshot().unwrap(), snapshot);

        let empty = FileIndex::new(temp.path(), 0).unwrap().snapshot().unwrap();
        assert!(empty.is_empty());
        assert!(empty.is_truncated());
    }

    #[test]
    fn invalidates_only_the_requested_subtree() {
        let temp = tempdir().unwrap();
        fs::create_dir_all(temp.path().join("src/nested")).unwrap();
        fs::create_dir(temp.path().join("src-other")).unwrap();
        fs::write(temp.path().join("src/a.rs"), "a").unwrap();
        fs::write(temp.path().join("src/nested/b.rs"), "b").unwrap();
        fs::write(temp.path().join("src-other/c.rs"), "c").unwrap();
        fs::write(temp.path().join("root.rs"), "root").unwrap();
        let index = FileIndex::new(temp.path(), 10).unwrap();
        let initial = index.snapshot().unwrap();

        assert_eq!(index.invalidate_path("src").unwrap(), 2);
        assert_eq!(index.invalidate_path("missing.rs").unwrap(), 0);
        assert_eq!(index.snapshot().unwrap(), initial);
        assert_eq!(index.invalidate_path("").unwrap(), 4);
        assert_eq!(index.snapshot().unwrap(), initial);

        index.invalidate();
        assert_eq!(index.snapshot().unwrap(), initial);
    }

    #[test]
    fn rejects_invalid_paths_before_invalidation() {
        let temp = tempdir().unwrap();
        fs::write(temp.path().join("a.txt"), "a").unwrap();
        let index = FileIndex::new(temp.path(), 10).unwrap();
        index.snapshot().unwrap();

        assert!(index.invalidate_path("../outside.txt").is_err());
        assert!(index.invalidate_path(temp.path().join("a.txt")).is_err());
        assert!(index.invalidate_path("src/../../outside.txt").is_err());
        assert_eq!(index.invalidate_path("a.txt").unwrap(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn excludes_symlinks_and_rejects_escaping_invalidation() {
        use std::os::unix::fs::symlink;

        let temp = tempdir().unwrap();
        let outside = tempdir().unwrap();
        fs::write(outside.path().join("secret.txt"), "secret").unwrap();
        fs::write(temp.path().join("visible.txt"), "visible").unwrap();
        symlink(outside.path().join("secret.txt"), temp.path().join("file-link")).unwrap();
        symlink(outside.path(), temp.path().join("directory-link")).unwrap();
        symlink(temp.path().join("visible.txt"), temp.path().join("internal-link")).unwrap();
        let index = FileIndex::new(temp.path(), 10).unwrap();

        assert_eq!(paths(&index.snapshot().unwrap()), [Path::new("visible.txt")]);
        assert!(index.invalidate_path("file-link").is_err());
        assert!(index.invalidate_path("directory-link/secret.txt").is_err());
    }
}
