//! A small per-session summary so that listing sessions never reads a
//! transcript.
//!
//! `summary.json` sits next to `session.json` and holds what a session list
//! shows. It is derived data: it records the size and modification time of the
//! snapshot it was computed from, and a summary that is missing, unreadable,
//! or recorded for a different snapshot is ignored and rewritten from the
//! snapshot. Nothing but listing reads it.

use std::{
    fs,
    io::{self, Read},
    path::{Path, PathBuf},
    time::UNIX_EPOCH,
};

use chrono::{DateTime, Utc};
use harness_core::{Session, SessionId, SessionStatus};
use serde::{Deserialize, Serialize};

use crate::{
    SessionSummary, StoreError,
    file_store::{Durability, SNAPSHOT_FILE, is_session_directory_name, write_atomic},
};

pub(crate) const SUMMARY_FILE: &str = "summary.json";
const SUMMARY_VERSION: u32 = 1;
/// Larger than any summary this code writes; a bigger file is not one.
const MAX_SUMMARY_BYTES: u64 = 64 * 1024;

/// Identifies the snapshot file a summary was computed from.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(crate) struct SnapshotStamp {
    len: u64,
    /// Modification time since the Unix epoch; `None` where the platform does
    /// not report one, which never matches and so always falls back.
    modified: Option<(u64, u32)>,
}

impl SnapshotStamp {
    pub(crate) fn of(metadata: &fs::Metadata) -> Self {
        let modified = metadata
            .modified()
            .ok()
            .and_then(|modified| modified.duration_since(UNIX_EPOCH).ok())
            .map(|since_epoch| (since_epoch.as_secs(), since_epoch.subsec_nanos()));
        Self { len: metadata.len(), modified }
    }

    fn matches(self, current: Self) -> bool {
        self.modified.is_some() && self == current
    }
}

/// The content of `summary.json`.
#[derive(Debug, Serialize, Deserialize)]
struct SummaryRecord {
    version: u32,
    snapshot: SnapshotStamp,
    id: SessionId,
    title: String,
    status: SessionStatus,
    updated_at: DateTime<Utc>,
    message_count: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    parent_id: Option<SessionId>,
    workspace: PathBuf,
}

impl SummaryRecord {
    fn new(summary: &SessionSummary, snapshot: SnapshotStamp) -> Self {
        Self {
            version: SUMMARY_VERSION,
            snapshot,
            id: summary.id,
            title: summary.title.clone(),
            status: summary.status,
            updated_at: summary.updated_at,
            message_count: summary.message_count,
            parent_id: summary.parent_id,
            workspace: summary.workspace.clone(),
        }
    }

    fn into_summary(self) -> SessionSummary {
        SessionSummary {
            id: self.id,
            title: self.title,
            status: self.status,
            updated_at: self.updated_at,
            message_count: self.message_count,
            parent_id: self.parent_id,
            workspace: self.workspace,
        }
    }
}

/// Records `summary` as describing the snapshot identified by `snapshot`.
///
/// Not synced: after a power failure a lost or garbled summary is detected and
/// rebuilt, so paying for a second sync on every save buys nothing.
pub(crate) fn write_summary(
    directory: &Path,
    summary: &SessionSummary,
    snapshot: SnapshotStamp,
) -> Result<(), StoreError> {
    let bytes = serde_json::to_vec(&SummaryRecord::new(summary, snapshot))?;
    write_atomic(directory, SUMMARY_FILE, &bytes, Durability::Rebuildable).map(|_| ())
}

/// Reads the summary if it describes the session's current snapshot.
fn read_current_summary(
    directory: &Path,
    id: SessionId,
    snapshot: SnapshotStamp,
) -> Option<SessionSummary> {
    let file = fs::File::open(directory.join(SUMMARY_FILE)).ok()?;
    let mut bytes = Vec::new();
    file.take(MAX_SUMMARY_BYTES + 1).read_to_end(&mut bytes).ok()?;
    if bytes.len() as u64 > MAX_SUMMARY_BYTES {
        return None;
    }
    let record: SummaryRecord = serde_json::from_slice(&bytes).ok()?;
    (record.version == SUMMARY_VERSION && record.id == id && record.snapshot.matches(snapshot))
        .then(|| record.into_summary())
}

/// Where the summaries of a listing came from.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct ListingStats {
    /// Sessions answered from `summary.json` alone.
    pub indexed: usize,
    /// Sessions whose snapshot had to be parsed; their summary was rewritten.
    pub rebuilt: usize,
    /// Session directories without a readable snapshot, left out of the list.
    pub skipped: usize,
}

/// Lists the sessions under `root`, most recently updated first.
pub(crate) fn list_sessions(
    root: &Path,
) -> Result<(Vec<SessionSummary>, ListingStats), StoreError> {
    let directories = match fs::read_dir(root) {
        Ok(directories) => directories,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok((Vec::new(), ListingStats::default()));
        }
        Err(error) => return Err(StoreError::io(root, error)),
    };
    let mut sessions = Vec::new();
    let mut stats = ListingStats::default();
    for entry in directories {
        let entry = entry.map_err(|error| StoreError::io(root, error))?;
        let name = entry.file_name();
        if !is_session_directory_name(&name) {
            continue;
        }
        let Some(id) = name.to_str().and_then(|name| name.parse::<uuid::Uuid>().ok()) else {
            continue;
        };
        let directory = entry.path();
        match summarize(&directory, id.into()) {
            Ok(Some((summary, Source::Index))) => {
                stats.indexed += 1;
                sessions.push(summary);
            }
            Ok(Some((summary, Source::Snapshot))) => {
                stats.rebuilt += 1;
                sessions.push(summary);
            }
            // A directory without a snapshot is not a session (yet): a save
            // creates the directory before the snapshot appears in it.
            Ok(None) => {}
            // One unreadable session must not hide every other one.
            Err(error) => {
                stats.skipped += 1;
                tracing::warn!(
                    path = %directory.display(),
                    %error,
                    "leaving a session with an unreadable snapshot out of the listing"
                );
            }
        }
    }
    sessions.sort_by_key(|session| std::cmp::Reverse(session.updated_at));
    Ok((sessions, stats))
}

enum Source {
    Index,
    Snapshot,
}

fn summarize(
    directory: &Path,
    id: SessionId,
) -> Result<Option<(SessionSummary, Source)>, StoreError> {
    let snapshot_path = directory.join(SNAPSHOT_FILE);
    let stamp = match fs::metadata(&snapshot_path) {
        Ok(metadata) => SnapshotStamp::of(&metadata),
        Err(error)
            if matches!(error.kind(), io::ErrorKind::NotFound | io::ErrorKind::NotADirectory) =>
        {
            return Ok(None);
        }
        Err(error) => return Err(StoreError::io(&snapshot_path, error)),
    };
    if let Some(summary) = read_current_summary(directory, id, stamp) {
        return Ok(Some((summary, Source::Index)));
    }

    let bytes = match fs::read(&snapshot_path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(StoreError::io(&snapshot_path, error)),
    };
    let session: Session = serde_json::from_slice(&bytes)?;
    let summary = SessionSummary::from(&session);
    // If the snapshot was replaced between the stat and the read, this stamp
    // describes neither; the mismatch is caught by the next listing.
    if let Err(error) = write_summary(directory, &summary, stamp) {
        tracing::debug!(path = %directory.display(), %error, "could not rewrite a session summary");
    }
    Ok(Some((summary, Source::Snapshot)))
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, SystemTime};

    use harness_core::Message;
    use tempfile::tempdir;

    use super::*;

    /// Saves a session the way the file store does.
    fn save(root: &Path, session: &Session) -> PathBuf {
        let directory = root.join(session.id.into_uuid().simple().to_string());
        fs::create_dir_all(&directory).unwrap();
        let bytes = serde_json::to_vec(session).unwrap();
        let metadata = write_atomic(&directory, SNAPSHOT_FILE, &bytes, Durability::Synced).unwrap();
        write_summary(&directory, &SessionSummary::from(session), SnapshotStamp::of(&metadata))
            .unwrap();
        directory
    }

    fn session(title: &str) -> Session {
        let mut session = Session::new("/workspace/project".into(), "mock");
        session.title = title.into();
        session.push(Message::user("hello"));
        session
    }

    fn list(root: &Path) -> (Vec<SessionSummary>, ListingStats) {
        list_sessions(root).unwrap()
    }

    #[test]
    fn a_saved_session_is_listed_from_its_summary() {
        let temp = tempdir().unwrap();
        let mut child = session("child");
        child.parent_id = Some(SessionId::new());
        child.status = SessionStatus::Failed;
        save(temp.path(), &child);

        let (listed, stats) = list(temp.path());

        assert_eq!(stats, ListingStats { indexed: 1, rebuilt: 0, skipped: 0 });
        let summary = &listed[0];
        assert_eq!(summary.id, child.id);
        assert_eq!(summary.title, "child");
        assert_eq!(summary.status, SessionStatus::Failed);
        assert_eq!(summary.updated_at, child.updated_at);
        assert_eq!(summary.message_count, 1);
        assert_eq!(summary.parent_id, child.parent_id);
        assert_eq!(summary.workspace, PathBuf::from("/workspace/project"));
    }

    #[test]
    fn a_missing_summary_is_rebuilt_from_the_snapshot_once() {
        let temp = tempdir().unwrap();
        let saved = session("before the index existed");
        let directory = save(temp.path(), &saved);
        fs::remove_file(directory.join(SUMMARY_FILE)).unwrap();

        let (listed, stats) = list(temp.path());
        assert_eq!(stats, ListingStats { indexed: 0, rebuilt: 1, skipped: 0 });
        assert_eq!(listed[0].title, "before the index existed");

        let (listed, stats) = list(temp.path());
        assert_eq!(stats, ListingStats { indexed: 1, rebuilt: 0, skipped: 0 });
        assert_eq!(listed[0].title, "before the index existed");
    }

    #[test]
    fn a_summary_for_an_older_snapshot_is_not_trusted() {
        let temp = tempdir().unwrap();
        let mut saved = session("old title");
        let directory = save(temp.path(), &saved);
        // A crash after the snapshot was replaced and before the summary was.
        saved.title = "new title".into();
        saved.push(Message::assistant("more"));
        write_atomic(
            &directory,
            SNAPSHOT_FILE,
            &serde_json::to_vec(&saved).unwrap(),
            Durability::Synced,
        )
        .unwrap();

        let (listed, stats) = list(temp.path());

        assert_eq!(stats, ListingStats { indexed: 0, rebuilt: 1, skipped: 0 });
        assert_eq!((listed[0].title.as_str(), listed[0].message_count), ("new title", 2));
        assert_eq!(list(temp.path()).1.indexed, 1);
    }

    #[test]
    fn a_same_sized_snapshot_with_a_newer_modification_time_is_noticed() {
        let temp = tempdir().unwrap();
        let mut saved = session("aaaa");
        let directory = save(temp.path(), &saved);
        saved.title = "bbbb".into();
        let snapshot = directory.join(SNAPSHOT_FILE);
        fs::write(&snapshot, serde_json::to_vec(&saved).unwrap()).unwrap();
        fs::File::options()
            .write(true)
            .open(&snapshot)
            .unwrap()
            .set_modified(SystemTime::now() + Duration::from_secs(2))
            .unwrap();

        let (listed, stats) = list(temp.path());

        assert_eq!(stats.rebuilt, 1);
        assert_eq!(listed[0].title, "bbbb");
    }

    #[test]
    fn damaged_summaries_fall_back_to_the_snapshot() {
        let temp = tempdir().unwrap();
        let saved = session("intact");
        let directory = save(temp.path(), &saved);
        let summary_path = directory.join(SUMMARY_FILE);
        let valid = fs::read(&summary_path).unwrap();
        let other_id = serde_json::to_string(&SessionId::new()).unwrap();
        let own_id = serde_json::to_string(&saved.id).unwrap();
        let damaged: [Vec<u8>; 5] = [
            Vec::new(),
            b"{\"version\":1".to_vec(),
            String::from_utf8(valid.clone())
                .unwrap()
                .replace("\"version\":1", "\"version\":2")
                .into(),
            String::from_utf8(valid.clone()).unwrap().replace(&own_id, &other_id).into(),
            vec![b' '; MAX_SUMMARY_BYTES as usize + 1],
        ];

        for bytes in damaged {
            fs::write(&summary_path, &bytes).unwrap();

            let (listed, stats) = list(temp.path());

            assert_eq!(stats, ListingStats { indexed: 0, rebuilt: 1, skipped: 0 });
            assert_eq!(listed[0].title, "intact");
            assert_eq!(fs::read(&summary_path).unwrap(), valid, "the summary is repaired");
        }
    }

    #[test]
    fn an_unreadable_snapshot_hides_only_its_own_session() {
        let temp = tempdir().unwrap();
        let intact = session("intact");
        save(temp.path(), &intact);
        let broken = save(temp.path(), &session("broken"));
        fs::write(broken.join(SNAPSHOT_FILE), b"{ not a session").unwrap();
        // A directory a save has created but not yet written a snapshot into.
        fs::create_dir(temp.path().join(SessionId::new().into_uuid().simple().to_string()))
            .unwrap();

        let (listed, stats) = list(temp.path());

        assert_eq!(stats, ListingStats { indexed: 1, rebuilt: 0, skipped: 1 });
        assert_eq!(listed.iter().map(|summary| summary.id).collect::<Vec<_>>(), [intact.id]);
    }

    #[test]
    fn sessions_are_listed_most_recently_updated_first() {
        let temp = tempdir().unwrap();
        let mut ids = Vec::new();
        for age in [30, 10, 20] {
            let mut session = session("ordered");
            session.updated_at = Utc::now() - chrono::Duration::seconds(age);
            save(temp.path(), &session);
            ids.push((age, session.id));
        }
        ids.sort();

        let (listed, _) = list(temp.path());

        assert_eq!(
            listed.iter().map(|summary| summary.id).collect::<Vec<_>>(),
            ids.iter().map(|(_, id)| *id).collect::<Vec<_>>()
        );
    }

    #[test]
    fn a_missing_root_lists_nothing() {
        let temp = tempdir().unwrap();
        let (listed, stats) = list(&temp.path().join("missing"));
        assert!(listed.is_empty());
        assert_eq!(stats, ListingStats::default());
    }
}
