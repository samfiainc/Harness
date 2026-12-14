//! Sessions on disk: an atomic snapshot plus an append-only event log.
//!
//! Each session owns `<root>/<session uuid>/`. See the crate README for the
//! layout, the durability guarantees, and how damaged files are recovered.

use std::{
    collections::HashMap,
    fmt,
    fs::{self, File, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant, SystemTime},
};

use async_trait::async_trait;
use harness_core::{Event, Session, SessionId};

use crate::{
    JournalIssue, JournalRead, LockHolder, LockTiming, SessionGuard, SessionStore, SessionSummary,
    StoreError,
    journal::{LastRecord, inspect_tail, read_journal, read_journal_records},
    session_index::{self, SnapshotStamp},
    session_lock::{self, ProcessProbe, SystemProbe},
};

pub(crate) const SNAPSHOT_FILE: &str = "session.json";
pub(crate) const EVENTS_FILE: &str = "events.jsonl";
const TEMPORARY_SUFFIX: &str = ".tmp";
/// Prefix of a session directory that was moved aside to be deleted.
const DELETED_PREFIX: &str = ".deleted-";
/// Temporary files older than this were abandoned by a crashed writer.
const STALE_TEMPORARY_AGE: Duration = Duration::from_secs(60);

static TEMPORARY_SEQUENCE: AtomicU64 = AtomicU64::new(0);

/// Tuning for [`FileSessionStore`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FileStoreOptions {
    /// How many event logs are kept open for appending. The least recently
    /// used log is flushed and closed when the limit is exceeded. At least one
    /// log is always kept.
    pub max_open_logs: usize,
    /// The longest a stream delta stays in memory before it is written to the
    /// log. Deltas are also written before the next durable event, before
    /// [`SessionStore::events`] reads the log, and when the store is dropped.
    pub transient_flush_interval: Duration,
    /// Buffered delta bytes per session above which the buffer is written out
    /// before another delta is accepted.
    pub max_buffered_bytes: usize,
    /// How holders of a session lock prove they are alive when their process
    /// cannot be checked directly.
    pub lock_timing: LockTiming,
}

impl Default for FileStoreOptions {
    fn default() -> Self {
        Self {
            max_open_logs: 64,
            transient_flush_interval: Duration::from_millis(50),
            max_buffered_bytes: 256 * 1024,
            lock_timing: LockTiming::default(),
        }
    }
}

#[derive(Clone)]
pub struct FileSessionStore {
    root: PathBuf,
    shared: Arc<Shared>,
}

impl fmt::Debug for FileSessionStore {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("FileSessionStore")
            .field("root", &self.root)
            .field("options", &self.shared.options)
            .finish_non_exhaustive()
    }
}

impl FileSessionStore {
    pub async fn new(root: impl Into<PathBuf>) -> Result<Self, StoreError> {
        Self::with_options(root, FileStoreOptions::default()).await
    }

    pub async fn with_options(
        root: impl Into<PathBuf>,
        options: FileStoreOptions,
    ) -> Result<Self, StoreError> {
        Self::open(root.into(), Shared::new(options)).await
    }

    async fn open(root: PathBuf, shared: Shared) -> Result<Self, StoreError> {
        let created = root.clone();
        blocking(move || {
            fs::create_dir_all(&created).map_err(|error| StoreError::io(&created, error))?;
            remove_deleted_leftovers(&created);
            Ok(())
        })
        .await?;
        Ok(Self { root, shared: Arc::new(shared) })
    }

    /// Writes every buffered stream delta to its log.
    ///
    /// Buffered deltas reach the log on their own within
    /// [`FileStoreOptions::transient_flush_interval`]; call this to have them
    /// there now, for example before another process reads the log.
    pub async fn flush(&self) -> Result<(), StoreError> {
        let shared = Arc::clone(&self.shared);
        blocking(move || shared.flush_all()).await
    }

    /// Reads and validates a session's event log without failing on damage.
    ///
    /// [`SessionStore::events`] quietly drops a torn final record and fails on
    /// any other damage. This returns the readable prefix together with what,
    /// if anything, stopped the read: a torn final record, a record that is
    /// not an event, or a sequence that is not contiguous from 1. The log is
    /// never modified.
    pub async fn journal(&self, id: SessionId) -> Result<JournalRead, StoreError> {
        let shared = Arc::clone(&self.shared);
        let events_path = self.events_path(id);
        let snapshot_path = self.snapshot_path(id);
        blocking(move || Ok(read_journal(&shared.read_log(id, &events_path, &snapshot_path)?)))
            .await
    }

    /// Removes a session's lock no matter who holds it, and returns the holder
    /// that was displaced.
    ///
    /// For locks that outlived their holder in a way the store cannot detect:
    /// the holder crashed and its process ID now belongs to an unrelated
    /// process. Breaking the lock of a holder that is still running lets two
    /// agents write to one session.
    pub async fn break_lock(&self, id: SessionId) -> Result<Option<LockHolder>, StoreError> {
        let directory = self.session_dir(id);
        blocking(move || session_lock::break_lock(&directory)).await
    }

    fn session_dir(&self, id: SessionId) -> PathBuf {
        self.root.join(id.into_uuid().simple().to_string())
    }

    fn snapshot_path(&self, id: SessionId) -> PathBuf {
        self.session_dir(id).join(SNAPSHOT_FILE)
    }

    fn events_path(&self, id: SessionId) -> PathBuf {
        self.session_dir(id).join(EVENTS_FILE)
    }

    /// Writes `log`'s buffer once the flush interval has passed.
    fn schedule_flush(&self, log: &SharedLog) {
        let interval = self.shared.options.transient_flush_interval;
        // Weak, so dropping the store writes the buffer immediately instead of
        // waiting for this timer.
        let log = Arc::downgrade(log);
        tokio::spawn(async move {
            tokio::time::sleep(interval).await;
            let Some(log) = log.upgrade() else { return };
            // The write is best effort: a failure leaves the bytes buffered for
            // the next durable append, which reports the error to its caller.
            let _ = tokio::task::spawn_blocking(move || {
                let mut log = lock(&log);
                log.flush_due = None;
                if let Err(error) = log.flush() {
                    tracing::warn!(
                        session = %log.session,
                        %error,
                        "buffered stream deltas were not written"
                    );
                }
            })
            .await;
        });
    }
}

#[async_trait]
impl SessionStore for FileSessionStore {
    async fn save(&self, session: &Session) -> Result<(), StoreError> {
        let directory = self.session_dir(session.id);
        // Compact JSON: the snapshot is rewritten in full after every durable
        // event, and indentation is a fifth of a pretty-printed transcript.
        let mut bytes = serde_json::to_vec(session)?;
        bytes.push(b'\n');
        let mut file = fs::File::create(&temporary)
            .await
            .map_err(|error| StoreError::io(&temporary, error))?;
        file.write_all(&bytes).await.map_err(|error| StoreError::io(&temporary, error))?;
        file.sync_all().await.map_err(|error| StoreError::io(&temporary, error))?;
        drop(file);
        harness_core::replace_file(&temporary, &path)
            .map_err(|error| StoreError::io(&path, error))?;
        Ok(())
        let summary = SessionSummary::from(session);
        blocking(move || {
            fs::create_dir_all(&directory).map_err(|error| StoreError::io(&directory, error))?;
            let snapshot = write_atomic(&directory, SNAPSHOT_FILE, &bytes, Durability::Synced)?;
            // The snapshot is what was asked for and it is durable. The
            // summary only speeds up listing and is rebuilt when it does not
            // match the snapshot, so failing to write it fails nothing.
            if let Err(error) =
                session_index::write_summary(&directory, &summary, SnapshotStamp::of(&snapshot))
            {
                tracing::warn!(session = %summary.id, %error, "could not write the session summary");
            }
            Ok(())
        })
        .await
    }

    async fn append(&self, event: &Event) -> Result<(), StoreError> {
        let session = event.session_id;
        let sequence = event.sequence;
        let mut line = serde_json::to_vec(event)?;
        line.push(b'\n');
        let durable = !event.kind.is_transient();

        // Stream deltas for a log that is already open only touch memory.
        if !durable && let Some(armed) = self.shared.try_buffer(session, sequence, &line) {
            if let Some(log) = armed {
                self.schedule_flush(&log);
            }
            return Ok(());
        }

        let shared = Arc::clone(&self.shared);
        let path = self.events_path(session);
        let armed =
            blocking(move || shared.append(session, &path, sequence, &line, durable)).await?;
        if let Some(log) = armed {
            self.schedule_flush(&log);
        }
        Ok(())
    }

    async fn load(&self, id: SessionId) -> Result<Session, StoreError> {
        let shared = Arc::clone(&self.shared);
        let path = self.snapshot_path(id);
        let events_path = self.events_path(id);
        blocking(move || {
            let bytes = match fs::read(&path) {
                Ok(bytes) => bytes,
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    return Err(StoreError::NotFound(id));
                }
                Err(error) => return Err(StoreError::io(&path, error)),
            };
            let mut session: Session = serde_json::from_slice(&bytes)?;
            shared.skip_logged_deltas(&mut session, &events_path, &path);
            Ok(session)
        })
        .await
    }

    async fn events(&self, id: SessionId) -> Result<Vec<Event>, StoreError> {
        let shared = Arc::clone(&self.shared);
        let events_path = self.events_path(id);
        let snapshot_path = self.snapshot_path(id);
        blocking(move || shared.events(id, &events_path, &snapshot_path)).await
    }

    /// Locks the session against every other store over the same directory,
    /// in this process or another. See [`crate::LockTiming`] for how a lock
    /// left behind by a crashed holder is recognised.
    async fn lock(&self, id: SessionId) -> Result<SessionGuard, StoreError> {
        let shared = Arc::clone(&self.shared);
        let directory = self.session_dir(id);
        let mut lock = blocking(move || {
            session_lock::acquire(&directory, id, shared.options.lock_timing, shared.probe.as_ref())
        })
        .await?;
        lock.start_heartbeat(self.shared.options.lock_timing.heartbeat_interval);
        Ok(lock.into_guard())
    }

    /// Removes the session directory. The directory is first renamed out of
    /// the way in one step, so a concurrent reader sees the whole session or
    /// none of it, never a directory with some files already gone.
    async fn delete(&self, id: SessionId) -> Result<(), StoreError> {
        let shared = Arc::clone(&self.shared);
        let root = self.root.clone();
        let directory = self.session_dir(id);
        blocking(move || shared.delete(id, &root, &directory)).await
    }

    /// Lists sessions from their `summary.json` files. A snapshot is only
    /// read when its summary is missing or does not match it, and the summary
    /// is rewritten then. A session whose snapshot cannot be read is left out
    /// (and logged) instead of failing the listing.
    async fn list(&self) -> Result<Vec<SessionSummary>, StoreError> {
        let root = self.root.clone();
        blocking(move || session_index::list_sessions(&root).map(|(sessions, _)| sessions)).await
    }
}

/// Runs blocking file I/O off the async worker threads.
///
/// The closure runs to completion even if the returned future is dropped, so a
/// cancelled caller never leaves a half-written record behind.
pub(crate) async fn blocking<T, F>(operation: F) -> Result<T, StoreError>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T, StoreError> + Send + 'static,
{
    tokio::task::spawn_blocking(operation)
        .await
        .map_err(|error| StoreError::Task(error.to_string()))?
}

pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    // Every guarded value is left consistent before any call that can panic,
    // so a poisoned lock still protects usable state.
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub(crate) enum Durability {
    /// The bytes are on stable storage before the file takes its final name.
    Synced,
    /// The file can be rebuilt from other files, so it is not synced.
    Rebuildable,
}

/// Replaces `directory/name` with `bytes` so that readers see either the old
/// or the new content in full, never a mixture. Returns the metadata of the
/// file that now has that name.
pub(crate) fn write_atomic(
    directory: &Path,
    name: &str,
    bytes: &[u8],
    durability: Durability,
) -> Result<fs::Metadata, StoreError> {
    let path = directory.join(name);
    // Unique per writer, so two writers never share a temporary file.
    let temporary = directory.join(format!(
        "{name}.{}.{}{TEMPORARY_SUFFIX}",
        std::process::id(),
        TEMPORARY_SEQUENCE.fetch_add(1, Ordering::Relaxed)
    ));
    let result = (|| {
        let mut file =
            File::create(&temporary).map_err(|error| StoreError::io(&temporary, error))?;
        file.write_all(bytes).map_err(|error| StoreError::io(&temporary, error))?;
        if durability == Durability::Synced {
            // Data and the size needed to read it back; a new file has no
            // other metadata worth a second journal write.
            file.sync_data().map_err(|error| StoreError::io(&temporary, error))?;
        }
        // Taken from the handle, so it describes these bytes even if another
        // writer replaces the file right after the rename.
        let metadata = file.metadata().map_err(|error| StoreError::io(&temporary, error))?;
        drop(file);
        fs::rename(&temporary, &path).map_err(|error| StoreError::io(&path, error))?;
        Ok(metadata)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}

/// Removes temporary files that a crashed writer left in a session directory.
fn remove_stale_temporaries(directory: &Path) {
    let Ok(entries) = fs::read_dir(directory) else { return };
    let now = SystemTime::now();
    for entry in entries.flatten() {
        if !entry.file_name().to_string_lossy().ends_with(TEMPORARY_SUFFIX) {
            continue;
        }
        let abandoned = entry
            .metadata()
            .and_then(|metadata| metadata.modified())
            .ok()
            .and_then(|modified| now.duration_since(modified).ok())
            .is_some_and(|age| age >= STALE_TEMPORARY_AGE);
        if abandoned {
            let _ = fs::remove_file(entry.path());
        }
    }
}

/// Whether a name in the store's root is a session directory: a UUID in its
/// 32-digit form. Everything else, such as a directory moved aside for
/// deletion, is not a session.
pub(crate) fn is_session_directory_name(name: &std::ffi::OsStr) -> bool {
    name.to_str()
        .is_some_and(|name| name.len() == 32 && name.bytes().all(|byte| byte.is_ascii_hexdigit()))
}

/// Finishes deletions that a crash interrupted after the rename.
fn remove_deleted_leftovers(root: &Path) {
    let Ok(entries) = fs::read_dir(root) else { return };
    for entry in entries.flatten() {
        if entry.file_name().to_string_lossy().starts_with(DELETED_PREFIX) {
            let _ = fs::remove_dir_all(entry.path());
        }
    }
}

/// Makes a newly created directory entry durable. Directories cannot be
/// opened for syncing on every platform, so this is best effort.
fn sync_directory(directory: &Path) {
    #[cfg(unix)]
    if let Ok(directory) = File::open(directory) {
        let _ = directory.sync_all();
    }
    #[cfg(not(unix))]
    let _ = directory;
}

/// The operations the append path performs on an open log.
///
/// A trait so tests can make individual writes and syncs fail.
trait LogFile: Send {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize>;
    fn sync_data(&mut self) -> io::Result<()>;
    fn set_len(&mut self, len: u64) -> io::Result<()>;
}

impl LogFile for File {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        Write::write(self, bytes)
    }

    fn sync_data(&mut self) -> io::Result<()> {
        File::sync_data(self)
    }

    fn set_len(&mut self, len: u64) -> io::Result<()> {
        File::set_len(self, len)
    }
}

type WrapLogFile = Arc<dyn Fn(File) -> Box<dyn LogFile> + Send + Sync>;

/// Identifies the file behind a path, to notice a log that was deleted or
/// replaced while a handle to it stayed open. Platforms without inode numbers
/// only notice deletion.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct FileIdentity {
    #[cfg(unix)]
    device: u64,
    #[cfg(unix)]
    inode: u64,
}

impl FileIdentity {
    fn of(metadata: &fs::Metadata) -> Self {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            Self { device: metadata.dev(), inode: metadata.ino() }
        }
        #[cfg(not(unix))]
        {
            let _ = metadata;
            Self {}
        }
    }
}

struct OpenLog {
    file: Box<dyn LogFile>,
    identity: FileIdentity,
    /// Length of the log counting only bytes of accepted records.
    committed_len: u64,
    /// Length the file has if this handle is its only writer: `committed_len`
    /// plus whatever a failed durable append left behind.
    disk_len: u64,
    /// A durable append failed after writing some of its record; the log is
    /// cut back to `committed_len` before anything else is written.
    needs_rollback: bool,
    /// Sequence of the last accepted event, buffered ones included; 0 for an
    /// empty log.
    last_sequence: u64,
}

impl OpenLog {
    fn rollback(&mut self, path: &Path) -> Result<(), StoreError> {
        if self.needs_rollback {
            self.file.set_len(self.committed_len).map_err(|error| StoreError::io(path, error))?;
            self.disk_len = self.committed_len;
            self.needs_rollback = false;
        }
        Ok(())
    }

    /// Writes buffered records. On failure the unwritten remainder stays in
    /// `pending`, so a retry continues exactly where this attempt stopped.
    fn write_pending(&mut self, pending: &mut Vec<u8>, path: &Path) -> Result<(), StoreError> {
        if pending.is_empty() {
            return Ok(());
        }
        self.rollback(path)?;
        let (written, result) = write_tracked(self.file.as_mut(), pending);
        pending.drain(..written);
        self.committed_len += written as u64;
        self.disk_len += written as u64;
        result.map_err(|error| StoreError::io(path, error))
    }

    /// Writes and syncs one record. The record counts as part of the log only
    /// if this returns `Ok`; otherwise whatever reached the file is cut off
    /// before the next write.
    fn write_durable(&mut self, line: &[u8], path: &Path) -> Result<(), StoreError> {
        self.rollback(path)?;
        let (written, result) = write_tracked(self.file.as_mut(), line);
        self.disk_len += written as u64;
        if let Err(error) = result {
            self.needs_rollback = written > 0;
            return Err(StoreError::io(path, error));
        }
        if let Err(error) = self.file.sync_data() {
            self.needs_rollback = true;
            return Err(StoreError::io(path, error));
        }
        self.committed_len += line.len() as u64;
        Ok(())
    }
}

/// `write_all` that reports how many bytes were written before a failure.
fn write_tracked(file: &mut dyn LogFile, bytes: &[u8]) -> (usize, io::Result<()>) {
    let mut written = 0;
    while written < bytes.len() {
        match file.write(&bytes[written..]) {
            Ok(0) => return (written, Err(io::ErrorKind::WriteZero.into())),
            Ok(count) => written += count,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return (written, Err(error)),
        }
    }
    (written, Ok(()))
}

/// The append state of one session's event log.
struct SessionLog {
    session: SessionId,
    path: PathBuf,
    open: Option<OpenLog>,
    /// Accepted stream deltas that have not been written yet.
    pending: Vec<u8>,
    /// When the scheduled background flush is expected to have run.
    flush_due: Option<Instant>,
    /// Set once this state is retired; a retired state is never reused, so a
    /// task that still holds it looks the session up again.
    closed: bool,
    wrap: Option<WrapLogFile>,
}

impl SessionLog {
    fn new(session: SessionId, path: PathBuf, wrap: Option<WrapLogFile>) -> Self {
        Self {
            session,
            path,
            open: None,
            pending: Vec::new(),
            flush_due: None,
            closed: false,
            wrap,
        }
    }

    /// Opens the log for appending and repairs a torn final record.
    fn ensure_open(&mut self) -> Result<&mut OpenLog, StoreError> {
        if self.open.is_none() {
            self.open = Some(self.open_log()?);
        }
        match self.open.as_mut() {
            Some(open) => Ok(open),
            None => Err(StoreError::NotFound(self.session)),
        }
    }

    fn open_log(&self) -> Result<OpenLog, StoreError> {
        let io_error = |error| StoreError::io(&self.path, error);
        let mut file =
            match OpenOptions::new().read(true).append(true).create(true).open(&self.path) {
                Ok(file) => file,
                // The session directory does not exist: the session was never
                // saved, or it was deleted.
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    return Err(StoreError::NotFound(self.session));
                }
                Err(error) => return Err(io_error(error)),
            };
        let tail = inspect_tail(&mut file).map_err(io_error)?;
        let last_sequence = match tail.last_record {
            LastRecord::None => 0,
            LastRecord::Sequence(sequence) => sequence,
            LastRecord::Invalid => return Err(self.corrupt_journal(tail.valid_len)),
        };
        if tail.torn_len > 0 {
            // A crash interrupted an append. Its caller was never told the
            // event was stored, so the partial record is dropped; appending
            // after it would glue two records into one unreadable line.
            tracing::warn!(
                session = %self.session,
                path = %self.path.display(),
                torn_bytes = tail.torn_len,
                "removing a partially written record from the end of the event log"
            );
            file.set_len(tail.valid_len).map_err(io_error)?;
            file.sync_data().map_err(io_error)?;
        }
        let identity = FileIdentity::of(&file.metadata().map_err(io_error)?);
        if let Some(directory) = self.path.parent() {
            if tail.valid_len == 0 {
                sync_directory(directory);
            }
            remove_stale_temporaries(directory);
        }
        let file: Box<dyn LogFile> = match &self.wrap {
            Some(wrap) => wrap(file),
            None => Box::new(file),
        };
        Ok(OpenLog {
            file,
            identity,
            committed_len: tail.valid_len,
            disk_len: tail.valid_len,
            needs_rollback: false,
            last_sequence,
        })
    }

    fn corrupt_journal(&self, valid_len: u64) -> StoreError {
        let issue = fs::read(&self.path)
            .ok()
            .and_then(|bytes| read_journal_records(&bytes).recovery)
            .unwrap_or_else(|| JournalIssue::InvalidJson {
                line: 0,
                offset: usize::try_from(valid_len).unwrap_or(usize::MAX),
                message: "the final record is not a JSON event".into(),
            });
        StoreError::CorruptJournal { session: self.session, path: self.path.clone(), issue }
    }

    /// Confirms the log on disk is still the one this state describes.
    ///
    /// Runs before every write to disk and catches two things a cached handle
    /// cannot see on its own. A session directory that was deleted: writes to
    /// an unlinked file succeed and vanish, so this reports
    /// [`StoreError::NotFound`] instead. And another writer, usually another
    /// process, that appended to the log: the file is then longer than this
    /// state expects, and the state is rebuilt from the log's tail so that
    /// the sequence check sees the other writer's events.
    fn verify_present(&mut self) -> Result<(), StoreError> {
        let Some(open) = &self.open else { return Ok(()) };
        let reason = match fs::metadata(&self.path) {
            Ok(metadata) if FileIdentity::of(&metadata) != open.identity => "replaced",
            Ok(metadata) if metadata.len() != open.disk_len => "changed by another writer",
            Ok(_) => return Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => "removed",
            Err(error) => return Err(StoreError::io(&self.path, error)),
        };
        if !self.pending.is_empty() {
            // Their sequence numbers were assigned against a log that no
            // longer exists in that form; writing them would corrupt it.
            tracing::warn!(
                session = %self.session,
                bytes = self.pending.len(),
                reason,
                "discarding buffered stream deltas: the event log was {reason}"
            );
            self.pending.clear();
        }
        self.open = None;
        self.ensure_open().map(|_| ())
    }

    /// Opens the log if needed and rejects an event that is not the next one.
    fn expect_sequence(&mut self, sequence: u64) -> Result<(), StoreError> {
        self.ensure_open()?;
        self.verify_present()?;
        let session = self.session;
        let expected = self.ensure_open()?.last_sequence + 1;
        if sequence == expected {
            Ok(())
        } else {
            Err(StoreError::SequenceConflict { session, expected, actual: sequence })
        }
    }

    fn append_durable(&mut self, sequence: u64, line: &[u8]) -> Result<(), StoreError> {
        self.expect_sequence(sequence)?;
        let Self { open: Some(open), pending, path, .. } = self else {
            return Err(StoreError::NotFound(self.session));
        };
        open.write_pending(pending, path)?;
        open.write_durable(line, path)?;
        open.last_sequence = sequence;
        Ok(())
    }

    fn append_transient(
        &mut self,
        sequence: u64,
        line: &[u8],
        max_buffered: usize,
    ) -> Result<(), StoreError> {
        self.expect_sequence(sequence)?;
        if !self.pending.is_empty() && self.pending.len() + line.len() > max_buffered {
            self.flush()?;
        }
        self.pending.extend_from_slice(line);
        self.ensure_open()?.last_sequence = sequence;
        Ok(())
    }

    /// Records that a background flush is needed. Returns whether the caller
    /// must schedule one.
    fn arm_flush(&mut self, interval: Duration) -> bool {
        let now = Instant::now();
        // A flush that is overdue by a whole interval was lost (its runtime
        // shut down), so it is scheduled again.
        if self.flush_due.is_some_and(|due| now < due + interval) {
            return false;
        }
        self.flush_due = Some(now + interval);
        true
    }

    fn flush(&mut self) -> Result<(), StoreError> {
        if self.pending.is_empty() {
            return Ok(());
        }
        self.verify_present()?;
        let Self { open: Some(open), pending, path, .. } = self else {
            return Err(StoreError::NotFound(self.session));
        };
        open.write_pending(pending, path)
    }

    /// Retires this state without writing anything: its session is being
    /// deleted.
    fn discard(&mut self) {
        self.pending.clear();
        self.open = None;
        self.closed = true;
    }

    /// Flushes and retires this state.
    fn close(&mut self) {
        if let Err(error) = self.flush() {
            tracing::warn!(
                session = %self.session,
                %error,
                bytes = self.pending.len(),
                "closing an event log with stream deltas that could not be written"
            );
        }
        self.pending.clear();
        self.open = None;
        self.closed = true;
    }
}

impl Drop for SessionLog {
    fn drop(&mut self) {
        let _ = self.flush();
    }
}

type SharedLog = Arc<Mutex<SessionLog>>;

/// Takes a session's log state out of the cache.
fn take_cached_log(logs: &Mutex<LogCache>, session: SessionId) -> Option<SharedLog> {
    lock(logs).entries.remove(&session).map(|entry| entry.log)
}

struct CacheEntry {
    log: SharedLog,
    used: u64,
}

#[derive(Default)]
struct LogCache {
    entries: HashMap<SessionId, CacheEntry>,
    clock: u64,
}

impl LogCache {
    fn touch(&mut self, session: SessionId) -> Option<SharedLog> {
        self.clock += 1;
        let entry = self.entries.get_mut(&session)?;
        entry.used = self.clock;
        Some(Arc::clone(&entry.log))
    }
}

struct Shared {
    options: FileStoreOptions,
    logs: Mutex<LogCache>,
    wrap: Option<WrapLogFile>,
    probe: Arc<dyn ProcessProbe>,
}

impl Shared {
    fn new(options: FileStoreOptions) -> Self {
        Self {
            options,
            logs: Mutex::new(LogCache::default()),
            wrap: None,
            probe: Arc::new(SystemProbe),
        }
    }

    /// Buffers a stream delta without leaving the async thread. Returns `None`
    /// when the slow path has to decide (the log needs disk work first, or the
    /// sequence is not the expected one), otherwise whether a flush has to be
    /// scheduled for the returned log.
    fn try_buffer(
        &self,
        session: SessionId,
        sequence: u64,
        line: &[u8],
    ) -> Option<Option<SharedLog>> {
        let log = lock(&self.logs).touch(session)?;
        let armed = {
            // Contended means another task is doing disk I/O on this log.
            let mut guard = log.try_lock().ok()?;
            if guard.closed || guard.pending.len() + line.len() > self.options.max_buffered_bytes {
                return None;
            }
            // An unexpected sequence takes the slow path, which first checks
            // that the log on disk still is the one this state describes.
            let open = guard.open.as_mut().filter(|open| open.last_sequence + 1 == sequence)?;
            open.last_sequence = sequence;
            guard.pending.extend_from_slice(line);
            guard.arm_flush(self.options.transient_flush_interval)
        };
        Some(armed.then_some(log))
    }

    /// Returns the cached log state for `session`, creating it if needed, and
    /// the states that were pushed out of the cache to make room.
    fn log_for(&self, session: SessionId, path: &Path) -> (SharedLog, Vec<SharedLog>) {
        let mut cache = lock(&self.logs);
        if let Some(log) = cache.touch(session) {
            return (log, Vec::new());
        }
        let log =
            Arc::new(Mutex::new(SessionLog::new(session, path.to_owned(), self.wrap.clone())));
        let used = cache.clock;
        cache.entries.insert(session, CacheEntry { log: Arc::clone(&log), used });
        let mut evicted = Vec::new();
        while cache.entries.len() > self.options.max_open_logs.max(1) {
            let oldest = cache
                .entries
                .iter()
                .filter(|(id, _)| **id != session)
                .min_by_key(|(_, entry)| entry.used)
                .map(|(id, _)| *id);
            let Some(entry) = oldest.and_then(|id| cache.entries.remove(&id)) else { break };
            evicted.push(entry.log);
        }
        (log, evicted)
    }

    /// Drops `log` from the cache unless a newer state already replaced it.
    fn forget(&self, session: SessionId, log: &SharedLog) {
        let mut cache = lock(&self.logs);
        if cache.entries.get(&session).is_some_and(|entry| Arc::ptr_eq(&entry.log, log)) {
            cache.entries.remove(&session);
        }
    }

    /// Runs `operation` on the session's log state.
    fn with_log<T>(
        &self,
        session: SessionId,
        path: &Path,
        mut operation: impl FnMut(&mut SessionLog) -> Result<T, StoreError>,
    ) -> Result<(T, SharedLog), StoreError> {
        loop {
            let (log, evicted) = self.log_for(session, path);
            for evicted in evicted {
                lock(&evicted).close();
            }
            let mut guard = lock(&log);
            if guard.closed {
                // Evicted between the lookup and the lock.
                drop(guard);
                self.forget(session, &log);
                continue;
            }
            let result = operation(&mut guard);
            if guard.open.is_none() {
                // The log could not be opened or vanished; keep no state for it.
                guard.close();
                drop(guard);
                self.forget(session, &log);
            } else {
                drop(guard);
            }
            return result.map(|value| (value, log));
        }
    }

    fn append(
        &self,
        session: SessionId,
        path: &Path,
        sequence: u64,
        line: &[u8],
        durable: bool,
    ) -> Result<Option<SharedLog>, StoreError> {
        let options = self.options;
        let (armed, log) = self.with_log(session, path, |log| {
            if durable {
                log.append_durable(sequence, line)?;
                Ok(false)
            } else {
                log.append_transient(sequence, line, options.max_buffered_bytes)?;
                Ok(log.arm_flush(options.transient_flush_interval))
            }
        })?;
        Ok(armed.then_some(log))
    }

    /// Reads the session's whole log, buffered deltas included. A session
    /// that exists but has no log yet reads as empty.
    fn read_log(
        &self,
        session: SessionId,
        events_path: &Path,
        snapshot_path: &Path,
    ) -> Result<Vec<u8>, StoreError> {
        let cached = lock(&self.logs).entries.get(&session).map(|entry| Arc::clone(&entry.log));
        // Held across the read so this store's own appends cannot interleave.
        let mut guard = cached.as_ref().map(|log| lock(log));
        if let Some(log) = guard.as_mut()
            && !log.closed
        {
            log.flush()?;
        }
        match fs::read(events_path) {
            Ok(bytes) => Ok(bytes),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                match snapshot_path.try_exists() {
                    Ok(true) => Ok(Vec::new()),
                    Ok(false) => Err(StoreError::NotFound(session)),
                    Err(error) => Err(StoreError::io(snapshot_path, error)),
                }
            }
            Err(error) => Err(StoreError::io(events_path, error)),
        }
    }

    fn events(
        &self,
        session: SessionId,
        events_path: &Path,
        snapshot_path: &Path,
    ) -> Result<Vec<Event>, StoreError> {
        let bytes = self.read_log(session, events_path, snapshot_path)?;
        let journal = read_journal_records(&bytes);
        match journal.recovery {
            None => Ok(journal.events),
            // An append that a crash interrupted, or one another process is
            // in the middle of. Its caller was never told the event was
            // stored, so the events before it are the whole log.
            Some(issue @ JournalIssue::TruncatedFinalLine { .. }) => {
                tracing::warn!(
                    %session,
                    path = %events_path.display(),
                    %issue,
                    "ignoring a partially written record at the end of the event log"
                );
                Ok(journal.events)
            }
            Some(issue) => {
                Err(StoreError::CorruptJournal { session, path: events_path.to_owned(), issue })
            }
        }
    }

    /// Sequence of the last event in the session's log, or `None` when that
    /// cannot be told cheaply (no log, or a damaged one).
    fn last_logged_sequence(&self, session: SessionId, events_path: &Path) -> Option<u64> {
        let cached = lock(&self.logs).entries.get(&session).map(|entry| Arc::clone(&entry.log));
        if let Some(log) = cached
            && let Some(open) = &lock(&log).open
        {
            return Some(open.last_sequence);
        }
        let mut file = File::open(events_path).ok()?;
        match inspect_tail(&mut file).ok()?.last_record {
            LastRecord::Sequence(sequence) => Some(sequence),
            LastRecord::None | LastRecord::Invalid => None,
        }
    }

    /// Advances a loaded snapshot past stream deltas logged after it was saved.
    ///
    /// Deltas are appended without rewriting the snapshot, so after a crash
    /// in the middle of a response the log is ahead of the snapshot by deltas
    /// only. They change nothing in the snapshot except the next sequence
    /// number; without this, the first append of the resumed session would be
    /// a sequence conflict.
    ///
    /// A log that is ahead by a durable event is different: the snapshot is
    /// missing that event's effect, so it is returned as stored and the
    /// conflict on the next append tells the caller to rebuild from the log.
    fn skip_logged_deltas(&self, session: &mut Session, events_path: &Path, snapshot_path: &Path) {
        let Some(last) = self.last_logged_sequence(session.id, events_path) else { return };
        if last < session.next_sequence {
            return;
        }
        let Ok(events) = self.events(session.id, events_path, snapshot_path) else { return };
        let mut next = session.next_sequence;
        for event in events.iter().filter(|event| event.sequence >= session.next_sequence) {
            if event.sequence != next || !event.kind.is_transient() {
                tracing::warn!(
                    session = %session.id,
                    snapshot_next_sequence = session.next_sequence,
                    log_sequence = event.sequence,
                    "the event log is ahead of the snapshot by more than stream deltas"
                );
                return;
            }
            next += 1;
        }
        session.next_sequence = next;
    }

    fn delete(&self, session: SessionId, root: &Path, directory: &Path) -> Result<(), StoreError> {
        // Holding the lock both refuses a session that is in use and keeps
        // anyone from claiming it while it is being removed.
        let session_lock = session_lock::acquire(
            directory,
            session,
            self.options.lock_timing,
            self.probe.as_ref(),
        )?;
        let cached = take_cached_log(&self.logs, session);
        if let Some(log) = cached {
            lock(&log).discard();
        }
        let aside = root.join(format!(
            "{DELETED_PREFIX}{}-{}",
            session.into_uuid().simple(),
            uuid::Uuid::new_v4().simple()
        ));
        match fs::rename(directory, &aside) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Err(StoreError::NotFound(session));
            }
            Err(error) => return Err(StoreError::io(directory, error)),
        }
        // The lock file moved with the directory, so there is nothing left
        // for the guard to release.
        drop(session_lock);
        if let Err(error) = fs::remove_dir_all(&aside) {
            // The session is gone for every reader; what is left is disk
            // space, reclaimed the next time a store opens this root.
            tracing::warn!(
                %session,
                path = %aside.display(),
                %error,
                "a deleted session's files could not be removed yet"
            );
        }
        Ok(())
    }

    fn flush_all(&self) -> Result<(), StoreError> {
        let logs: Vec<SharedLog> =
            lock(&self.logs).entries.values().map(|entry| Arc::clone(&entry.log)).collect();
        let mut first_error = None;
        for log in logs {
            let mut log = lock(&log);
            if !log.closed
                && let Err(error) = log.flush()
            {
                first_error.get_or_insert(error);
            }
        }
        first_error.map_or(Ok(()), Err)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicUsize;

    use harness_core::{Event, EventKind, MessageId, Session};
    use tempfile::tempdir;

    use super::*;

    #[tokio::test]
    async fn snapshots_and_events_survive_reopening() {
        let temp = tempdir().unwrap();
        let store = FileSessionStore::new(temp.path()).await.unwrap();
        let mut session = Session::new("/workspace".into(), "mock");
        store.save(&session).await.unwrap();
        let event = Event::new(session.id, session.next_sequence, EventKind::RunCancelled);
        session.next_sequence += 1;
        store.append(&event).await.unwrap();
        store.save(&session).await.unwrap();

        let reopened = FileSessionStore::new(temp.path()).await.unwrap();
        assert_eq!(reopened.load(session.id).await.unwrap(), session);
        assert_eq!(reopened.events(session.id).await.unwrap(), vec![event]);
        assert_eq!(reopened.list().await.unwrap().len(), 1);
    }

    /// What the next operations on a wrapped log file do.
    #[derive(Default)]
    struct Faults {
        /// Each write accepts at most this many bytes, then the next one fails.
        fail_write_after: Option<usize>,
        fail_sync: bool,
        writes: usize,
        syncs: usize,
        opens: usize,
    }

    struct FaultyFile {
        file: File,
        faults: Arc<Mutex<Faults>>,
    }

    impl LogFile for FaultyFile {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            let mut faults = lock(&self.faults);
            faults.writes += 1;
            match faults.fail_write_after {
                Some(0) => {
                    faults.fail_write_after = None;
                    Err(io::Error::other("injected write failure"))
                }
                Some(limit) => {
                    let count = limit.min(bytes.len());
                    faults.fail_write_after = Some(0);
                    Write::write(&mut self.file, &bytes[..count])
                }
                None => Write::write(&mut self.file, bytes),
            }
        }

        fn sync_data(&mut self) -> io::Result<()> {
            let mut faults = lock(&self.faults);
            faults.syncs += 1;
            if std::mem::take(&mut faults.fail_sync) {
                return Err(io::Error::other("injected sync failure"));
            }
            self.file.sync_data()
        }

        fn set_len(&mut self, len: u64) -> io::Result<()> {
            self.file.set_len(len)
        }
    }

    async fn faulty_store(
        root: &Path,
        options: FileStoreOptions,
    ) -> (FileSessionStore, Arc<Mutex<Faults>>) {
        let faults = Arc::new(Mutex::new(Faults::default()));
        let mut shared = Shared::new(options);
        let wrapped = Arc::clone(&faults);
        shared.wrap = Some(Arc::new(move |file| {
            lock(&wrapped).opens += 1;
            Box::new(FaultyFile { file, faults: Arc::clone(&wrapped) })
        }));
        (FileSessionStore::open(root.to_owned(), shared).await.unwrap(), faults)
    }

    /// Deltas stay buffered until something asks for them.
    fn never_flush() -> FileStoreOptions {
        FileStoreOptions {
            transient_flush_interval: Duration::from_secs(3600),
            ..FileStoreOptions::default()
        }
    }

    async fn saved_session(store: &FileSessionStore) -> Session {
        let session = Session::new("/workspace".into(), "mock");
        store.save(&session).await.unwrap();
        session
    }

    fn delta(session: &Session, sequence: u64) -> Event {
        Event::new(
            session.id,
            sequence,
            EventKind::TextDelta {
                message_id: MessageId::nil(),
                delta: format!("delta {sequence}"),
            },
        )
    }

    fn durable(session: &Session, sequence: u64) -> Event {
        Event::new(
            session.id,
            sequence,
            EventKind::Checkpoint { label: format!("event {sequence}") },
        )
    }

    fn log_bytes(store: &FileSessionStore, session: &Session) -> Vec<u8> {
        fs::read(store.events_path(session.id)).unwrap()
    }

    fn lines(events: &[Event]) -> Vec<u8> {
        let mut bytes = Vec::new();
        for event in events {
            serde_json::to_writer(&mut bytes, event).unwrap();
            bytes.push(b'\n');
        }
        bytes
    }

    #[tokio::test]
    async fn one_handle_serves_every_append_to_a_session() {
        let temp = tempdir().unwrap();
        let (store, faults) = faulty_store(temp.path(), never_flush()).await;
        let session = saved_session(&store).await;

        for sequence in 1..=200 {
            store.append(&delta(&session, sequence)).await.unwrap();
        }
        store.append(&durable(&session, 201)).await.unwrap();

        assert_eq!(lock(&faults).opens, 1);
        assert_eq!(store.events(session.id).await.unwrap().len(), 201);
    }

    #[tokio::test]
    async fn a_durable_event_is_synced_before_append_returns() {
        let temp = tempdir().unwrap();
        let (store, faults) = faulty_store(temp.path(), never_flush()).await;
        let session = saved_session(&store).await;

        store.append(&durable(&session, 1)).await.unwrap();
        assert_eq!(lock(&faults).syncs, 1);
        store.append(&durable(&session, 2)).await.unwrap();
        assert_eq!(lock(&faults).syncs, 2);
    }

    #[tokio::test]
    async fn deltas_are_buffered_without_touching_the_file_or_syncing() {
        let temp = tempdir().unwrap();
        let (store, faults) = faulty_store(temp.path(), never_flush()).await;
        let session = saved_session(&store).await;
        store.append(&durable(&session, 1)).await.unwrap();
        let counts = |faults: &Mutex<Faults>| {
            let faults = lock(faults);
            (faults.writes, faults.syncs)
        };
        let before = counts(&faults);

        for sequence in 2..=50 {
            store.append(&delta(&session, sequence)).await.unwrap();
        }

        assert_eq!(counts(&faults), before);
        assert_eq!(log_bytes(&store, &session), lines(&[durable_like(&store, &session, 1).await]));
    }

    /// The first stored event, read back so IDs and timestamps match.
    async fn durable_like(store: &FileSessionStore, session: &Session, sequence: u64) -> Event {
        let bytes = log_bytes(store, session);
        let events = read_journal_records(&bytes).events;
        events.into_iter().find(|event| event.sequence == sequence).unwrap()
    }

    #[tokio::test]
    async fn a_durable_append_writes_buffered_deltas_first_and_in_order() {
        let temp = tempdir().unwrap();
        let (store, _) = faulty_store(temp.path(), never_flush()).await;
        let session = saved_session(&store).await;
        let events =
            [delta(&session, 1), delta(&session, 2), durable(&session, 3), delta(&session, 4)];

        for event in &events {
            store.append(event).await.unwrap();
        }

        // On disk as soon as the durable append returns; the trailing delta is
        // still buffered.
        assert_eq!(log_bytes(&store, &session), lines(&events[..3]));
        assert_eq!(store.events(session.id).await.unwrap(), events);
        assert_eq!(log_bytes(&store, &session), lines(&events));
    }

    #[tokio::test]
    async fn the_buffer_is_written_out_when_it_reaches_its_limit() {
        let temp = tempdir().unwrap();
        let options = FileStoreOptions { max_buffered_bytes: 512, ..never_flush() };
        let (store, _) = faulty_store(temp.path(), options).await;
        let session = saved_session(&store).await;
        let events: Vec<Event> = (1..=40).map(|sequence| delta(&session, sequence)).collect();

        for event in &events {
            store.append(event).await.unwrap();
            let buffered = lock(&lock(&store.shared.logs).entries[&session.id].log).pending.len();
            assert!(buffered <= 512, "{buffered} bytes buffered");
        }

        assert!(!log_bytes(&store, &session).is_empty());
        assert_eq!(store.events(session.id).await.unwrap(), events);
    }

    #[tokio::test]
    async fn the_open_log_cache_is_bounded_and_evicted_logs_keep_their_deltas() {
        let temp = tempdir().unwrap();
        let options = FileStoreOptions { max_open_logs: 2, ..never_flush() };
        let (store, faults) = faulty_store(temp.path(), options).await;
        let mut sessions = Vec::new();
        for _ in 0..5 {
            sessions.push(saved_session(&store).await);
        }

        for sequence in 1..=3 {
            for session in &sessions {
                store.append(&delta(session, sequence)).await.unwrap();
                assert!(lock(&store.shared.logs).entries.len() <= 2);
            }
        }

        assert!(lock(&faults).opens > 5, "evicted logs are reopened on their next append");
        for session in &sessions {
            let stored = store.events(session.id).await.unwrap();
            assert_eq!(stored.iter().map(|event| event.sequence).collect::<Vec<_>>(), [1, 2, 3]);
        }
    }

    #[tokio::test]
    async fn a_zero_sized_cache_still_keeps_the_log_in_use() {
        let temp = tempdir().unwrap();
        let options = FileStoreOptions { max_open_logs: 0, ..never_flush() };
        let (store, faults) = faulty_store(temp.path(), options).await;
        let session = saved_session(&store).await;

        for sequence in 1..=10 {
            store.append(&delta(&session, sequence)).await.unwrap();
        }

        assert_eq!(lock(&faults).opens, 1);
        assert_eq!(store.events(session.id).await.unwrap().len(), 10);
    }

    #[tokio::test]
    async fn a_failed_durable_write_leaves_no_partial_record_behind() {
        let temp = tempdir().unwrap();
        let (store, faults) = faulty_store(temp.path(), never_flush()).await;
        let session = saved_session(&store).await;
        let first = durable(&session, 1);
        store.append(&first).await.unwrap();

        lock(&faults).fail_write_after = Some(7);
        let failed = store.append(&durable(&session, 2)).await;
        assert!(matches!(failed, Err(StoreError::Io { .. })));
        // The torn bytes stay on disk until the next write removes them; a
        // reader already ignores them.
        assert_eq!(
            log_bytes(&store, &session).len(),
            lines(std::slice::from_ref(&first)).len() + 7
        );
        assert_eq!(store.events(session.id).await.unwrap(), vec![first.clone()]);

        let retried = durable(&session, 2);
        store.append(&retried).await.unwrap();

        assert_eq!(log_bytes(&store, &session), lines(&[first, retried]));
    }

    #[tokio::test]
    async fn a_failed_sync_does_not_keep_the_unacknowledged_record() {
        let temp = tempdir().unwrap();
        let (store, faults) = faulty_store(temp.path(), never_flush()).await;
        let session = saved_session(&store).await;
        let first = durable(&session, 1);
        store.append(&first).await.unwrap();

        lock(&faults).fail_sync = true;
        assert!(matches!(store.append(&durable(&session, 2)).await, Err(StoreError::Io { .. })));
        let retried = durable(&session, 2);
        store.append(&retried).await.unwrap();

        assert_eq!(log_bytes(&store, &session), lines(&[first, retried]));
    }

    #[tokio::test]
    async fn a_failed_flush_resumes_mid_record_without_losing_or_repeating_bytes() {
        let temp = tempdir().unwrap();
        let (store, faults) = faulty_store(temp.path(), never_flush()).await;
        let session = saved_session(&store).await;
        let deltas = [delta(&session, 1), delta(&session, 2)];
        for event in &deltas {
            store.append(event).await.unwrap();
        }

        lock(&faults).fail_write_after = Some(11);
        let last = durable(&session, 3);
        assert!(matches!(store.append(&last).await, Err(StoreError::Io { .. })));
        assert_eq!(log_bytes(&store, &session).len(), 11);

        store.append(&last).await.unwrap();

        let mut expected = deltas.to_vec();
        expected.push(last);
        assert_eq!(log_bytes(&store, &session), lines(&expected));
    }

    #[tokio::test]
    async fn dropping_the_store_writes_buffered_deltas() {
        let temp = tempdir().unwrap();
        let (store, _) = faulty_store(temp.path(), never_flush()).await;
        let session = saved_session(&store).await;
        let events = [delta(&session, 1), delta(&session, 2)];
        for event in &events {
            store.append(event).await.unwrap();
        }
        let path = store.events_path(session.id);
        assert!(fs::read(&path).unwrap().is_empty());

        drop(store);

        assert_eq!(fs::read(&path).unwrap(), lines(&events));
    }

    #[tokio::test]
    async fn stale_temporary_files_are_removed_when_a_log_is_opened() {
        let temp = tempdir().unwrap();
        let store = FileSessionStore::new(temp.path()).await.unwrap();
        let session = saved_session(&store).await;
        let directory = store.session_dir(session.id);
        let abandoned = directory.join("session.json.1.2.tmp");
        let in_use = directory.join("session.json.3.4.tmp");
        fs::write(&abandoned, b"partial").unwrap();
        fs::write(&in_use, b"partial").unwrap();
        File::options()
            .write(true)
            .open(&abandoned)
            .unwrap()
            .set_modified(SystemTime::now() - 2 * STALE_TEMPORARY_AGE)
            .unwrap();

        store.append(&durable(&session, 1)).await.unwrap();

        assert!(!abandoned.exists());
        assert!(in_use.exists());
        assert_eq!(store.load(session.id).await.unwrap(), session);
    }

    #[tokio::test]
    async fn a_failed_snapshot_write_leaves_no_temporary_file() {
        let temp = tempdir().unwrap();
        let directory = temp.path().join("session");
        fs::create_dir(&directory).unwrap();
        // The final name is taken by a directory, so the rename fails.
        fs::create_dir(directory.join(SNAPSHOT_FILE)).unwrap();

        let result = write_atomic(&directory, SNAPSHOT_FILE, b"{}", Durability::Synced);

        assert!(matches!(result, Err(StoreError::Io { .. })));
        let leftovers = AtomicUsize::new(0);
        for entry in fs::read_dir(&directory).unwrap() {
            if entry.unwrap().file_name().to_string_lossy().ends_with(TEMPORARY_SUFFIX) {
                leftovers.fetch_add(1, Ordering::Relaxed);
            }
        }
        assert_eq!(leftovers.into_inner(), 0);
    }
}
