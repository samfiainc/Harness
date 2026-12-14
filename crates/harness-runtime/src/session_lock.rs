//! Exclusive ownership of a session across processes.
//!
//! A lock is a file, `session.lock`, created with `create_new` inside the
//! session directory. It names its holder (process ID, host name, start time)
//! and carries a random token that proves ownership when it is released.
//!
//! # Telling a dead holder from a live one
//!
//! A holder that crashes leaves its lock file behind, so a lock is *stale* and
//! may be taken over when its holder is gone:
//!
//! - **Holder on this host.** The process ID is checked. On Linux that is a
//!   look at `/proc/<pid>`; on other Unix systems it runs `kill -0 <pid>`,
//!   which signals nothing and reports whether the process exists. A lock
//!   whose process is alive is never taken over, however old it is.
//! - **Holder on another host, or no way to check a process** (a session
//!   directory on a network file system, or a platform without either probe).
//!   The holder refreshes the lock file's modification time every
//!   [`LockTiming::heartbeat_interval`]. A lock whose modification time is
//!   older than [`LockTiming::stale_after`] is stale.
//!
//! Both checks run in safe code: this crate forbids `unsafe`, which rules out
//! calling `kill(2)` or `flock(2)` directly.
//!
//! # Limits
//!
//! - A process ID can be reused. If a holder crashes and an unrelated process
//!   on the same host gets its ID, the lock looks held until that process
//!   exits. [`crate::FileSessionStore::break_lock`] removes such a lock.
//! - The heartbeat comparison uses wall clocks, so hosts sharing a directory
//!   need clocks that agree to well within `stale_after`.
//! - Two processes that decide at the same instant that a lock is stale could
//!   both try to take it. The takeover renames the stale file away first and
//!   checks that it moved the file it judged, and every holder re-reads its
//!   token on each heartbeat ([`SessionGuard::is_lost`]), which narrows the
//!   race without closing it on file systems where rename is not atomic.

use std::{
    fmt, fs,
    io::{self, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, SystemTime},
};

use chrono::{DateTime, Utc};
use harness_core::SessionId;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::StoreError;

pub(crate) const LOCK_FILE: &str = "session.lock";
/// How often an unreadable lock file is re-read before it is judged; its
/// creator writes the holder record right after creating the file.
const UNREADABLE_RETRIES: u32 = 5;
const UNREADABLE_RETRY_DELAY: Duration = Duration::from_millis(10);
/// Acquisition restarts when the lock file changes under it; this bounds it.
const ACQUIRE_ATTEMPTS: u32 = 8;

/// Who holds a session lock.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct LockHolder {
    pub pid: u32,
    pub hostname: String,
    /// When the lock was acquired.
    pub started_at: DateTime<Utc>,
}

impl LockHolder {
    /// This process, as of now.
    #[must_use]
    pub fn current() -> Self {
        Self {
            pid: std::process::id(),
            hostname: local_hostname().to_owned(),
            started_at: Utc::now(),
        }
    }

    /// The holder of a lock file that exists but cannot be read yet.
    fn unknown(since: SystemTime) -> Self {
        Self { pid: 0, hostname: "unknown".into(), started_at: since.into() }
    }
}

impl fmt::Display for LockHolder {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.pid == 0 {
            return write!(formatter, "an unidentified process since {}", self.started_at);
        }
        write!(
            formatter,
            "process {} on {} since {}",
            self.pid,
            self.hostname,
            self.started_at.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
        )
    }
}

/// The content of a lock file.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct LockRecord {
    #[serde(flatten)]
    holder: LockHolder,
    /// Random per acquisition; distinguishes this lock from a later one at the
    /// same path, even one taken by the same process.
    token: String,
}

/// Holds a session lock until dropped.
///
/// Returned by [`crate::SessionStore::lock`]. Stores without locking return a
/// guard that excludes nobody ([`SessionGuard::unlocked`]).
#[must_use = "the session is unlocked as soon as the guard is dropped"]
pub struct SessionGuard {
    release: Option<Box<dyn FnOnce() + Send + Sync>>,
    lost: Arc<AtomicBool>,
}

impl SessionGuard {
    /// A guard for a store that does not support locking.
    pub fn unlocked() -> Self {
        Self { release: None, lost: Arc::default() }
    }

    /// A guard that runs `release` when dropped.
    pub fn new(release: impl FnOnce() + Send + Sync + 'static) -> Self {
        Self { release: Some(Box::new(release)), lost: Arc::default() }
    }

    fn with_loss_flag(mut self, lost: Arc<AtomicBool>) -> Self {
        self.lost = lost;
        self
    }

    /// Whether the guard excludes other holders. False for stores without
    /// locking.
    #[must_use]
    pub fn is_exclusive(&self) -> bool {
        self.release.is_some()
    }

    /// Whether the lock was taken away while this guard was alive: the lock
    /// file was removed or replaced by someone else. The holder should stop
    /// writing to the session.
    #[must_use]
    pub fn is_lost(&self) -> bool {
        self.lost.load(Ordering::Relaxed)
    }
}

impl fmt::Debug for SessionGuard {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SessionGuard")
            .field("exclusive", &self.is_exclusive())
            .field("lost", &self.is_lost())
            .finish()
    }
}

impl Drop for SessionGuard {
    fn drop(&mut self) {
        if let Some(release) = self.release.take() {
            release();
        }
    }
}

/// How lock holders prove they are alive when their process cannot be checked.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct LockTiming {
    /// How often a holder refreshes its lock file's modification time.
    pub heartbeat_interval: Duration,
    /// A lock that cannot be checked by process ID is stale once its
    /// modification time is this old. Keep it several heartbeats long.
    pub stale_after: Duration,
}

impl Default for LockTiming {
    fn default() -> Self {
        Self { heartbeat_interval: Duration::from_secs(5), stale_after: Duration::from_secs(30) }
    }
}

/// Answers whether a process on this host exists.
pub(crate) trait ProcessProbe: Send + Sync {
    /// `None` when it cannot be determined.
    fn is_alive(&self, pid: u32) -> Option<bool>;
}

pub(crate) struct SystemProbe;

impl ProcessProbe for SystemProbe {
    fn is_alive(&self, pid: u32) -> Option<bool> {
        if pid == std::process::id() {
            return Some(true);
        }
        // 0 and values that are not a positive `pid_t` address process
        // groups, not a process.
        if pid == 0 || i32::try_from(pid).is_err() {
            return None;
        }
        probe_process(pid)
    }
}

#[cfg(target_os = "linux")]
fn probe_process(pid: u32) -> Option<bool> {
    if Path::new("/proc/self").exists() {
        return Some(Path::new("/proc").join(pid.to_string()).exists());
    }
    probe_with_kill(pid)
}

#[cfg(all(unix, not(target_os = "linux")))]
fn probe_process(pid: u32) -> Option<bool> {
    probe_with_kill(pid)
}

#[cfg(not(unix))]
fn probe_process(_pid: u32) -> Option<bool> {
    None
}

/// `kill -0` delivers no signal; it only reports whether one could be sent.
#[cfg(unix)]
fn probe_with_kill(pid: u32) -> Option<bool> {
    let output = Command::new("kill")
        .args(["-0", &pid.to_string()])
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .output()
        .ok()?;
    if output.status.success() {
        return Some(true);
    }
    let message = String::from_utf8_lossy(&output.stderr);
    if message.contains("No such process") {
        Some(false)
    } else if message.contains("not permitted") {
        // The process exists but belongs to another user.
        Some(true)
    } else {
        None
    }
}

/// The name locks use for this host. Only compared for equality.
pub(crate) fn local_hostname() -> &'static str {
    static HOSTNAME: OnceLock<String> = OnceLock::new();
    HOSTNAME.get_or_init(|| {
        let from_file = ["/proc/sys/kernel/hostname", "/etc/hostname"]
            .into_iter()
            .find_map(|path| fs::read_to_string(path).ok());
        let from_command = || {
            let output = Command::new("hostname").stdin(Stdio::null()).output().ok()?;
            output.status.success().then(|| String::from_utf8_lossy(&output.stdout).into_owned())
        };
        let from_environment =
            || ["HOSTNAME", "COMPUTERNAME"].into_iter().find_map(|name| std::env::var(name).ok());
        from_file
            .or_else(from_command)
            .or_else(from_environment)
            .map(|name| name.trim().to_owned())
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| "localhost".into())
    })
}

/// A held lock file. Dropping it releases the lock.
pub(crate) struct FileLock {
    path: PathBuf,
    token: String,
    lost: Arc<AtomicBool>,
    heartbeat: Option<tokio::task::JoinHandle<()>>,
}

impl FileLock {
    /// Starts refreshing the lock file's modification time. Must be called
    /// from within a Tokio runtime.
    pub(crate) fn start_heartbeat(&mut self, interval: Duration) {
        let path = self.path.clone();
        let token = self.token.clone();
        let lost = Arc::clone(&self.lost);
        self.heartbeat = Some(tokio::spawn(async move {
            loop {
                tokio::time::sleep(interval).await;
                let (path, token) = (path.clone(), token.clone());
                let still_held =
                    tokio::task::spawn_blocking(move || beat(&path, &token)).await.unwrap_or(true);
                if !still_held {
                    lost.store(true, Ordering::Relaxed);
                    return;
                }
            }
        }));
    }

    /// Turns the lock into a guard that releases it on drop.
    pub(crate) fn into_guard(self) -> SessionGuard {
        let lost = Arc::clone(&self.lost);
        SessionGuard::new(move || drop(self)).with_loss_flag(lost)
    }
}

impl Drop for FileLock {
    fn drop(&mut self) {
        if let Some(heartbeat) = self.heartbeat.take() {
            heartbeat.abort();
        }
        // Only remove the file if it still is this lock: after a takeover the
        // path belongs to someone else.
        if read_record(&self.path).is_ok_and(|record| record.token == self.token) {
            let _ = fs::remove_file(&self.path);
        }
    }
}

/// Refreshes the heartbeat. Returns false once the lock file is no longer
/// this holder's.
fn beat(path: &Path, token: &str) -> bool {
    match read_record(path) {
        Ok(record) if record.token == token => {
            if let Ok(file) = fs::OpenOptions::new().write(true).open(path) {
                let _ = file.set_modified(SystemTime::now());
            }
            true
        }
        Ok(_) => false,
        Err(error) if error.kind() == io::ErrorKind::NotFound => false,
        // A read that failed for another reason says nothing about ownership.
        Err(_) => true,
    }
}

fn read_record(path: &Path) -> io::Result<LockRecord> {
    let bytes = fs::read(path)?;
    serde_json::from_slice(&bytes)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

enum Verdict {
    Held(LockHolder),
    /// The lock file with this token (if it could be read) has no live holder.
    Stale(Option<String>),
    /// The lock file disappeared while it was being examined.
    Gone,
}

fn examine(path: &Path, timing: LockTiming, probe: &dyn ProcessProbe) -> io::Result<Verdict> {
    let mut attempt = 0;
    let record = loop {
        match read_record(path) {
            Ok(record) => break Some(record),
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Verdict::Gone),
            Err(error) if error.kind() == io::ErrorKind::InvalidData => {
                attempt += 1;
                if attempt > UNREADABLE_RETRIES {
                    break None;
                }
                std::thread::sleep(UNREADABLE_RETRY_DELAY);
            }
            Err(error) => return Err(error),
        }
    };
    let modified = match fs::metadata(path).and_then(|metadata| metadata.modified()) {
        Ok(modified) => modified,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Verdict::Gone),
        Err(error) => return Err(error),
    };
    // A modification time in the future counts as fresh.
    let heartbeat_expired =
        SystemTime::now().duration_since(modified).is_ok_and(|age| age >= timing.stale_after);

    let Some(record) = record else {
        return Ok(if heartbeat_expired {
            Verdict::Stale(None)
        } else {
            Verdict::Held(LockHolder::unknown(modified))
        });
    };
    let alive = if record.holder.hostname == local_hostname() {
        probe.is_alive(record.holder.pid)
    } else {
        None
    };
    Ok(match alive {
        Some(true) => Verdict::Held(record.holder),
        Some(false) => Verdict::Stale(Some(record.token)),
        None if heartbeat_expired => Verdict::Stale(Some(record.token)),
        None => Verdict::Held(record.holder),
    })
}

/// Moves a stale lock file out of the way so a new one can be created.
fn remove_stale(path: &Path, stale_token: Option<&str>) -> io::Result<()> {
    let aside = path.with_file_name(format!("{LOCK_FILE}.stale.{}", Uuid::new_v4().simple()));
    match fs::rename(path, &aside) {
        Ok(()) => {}
        // Someone else already dealt with it.
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    }
    // Between judging the lock and renaming it, another process may have
    // taken it over. If the file that was moved is not the one that was
    // judged, it is a live lock: put it back unless a third lock exists.
    let moved_token = read_record(&aside).ok().map(|record| record.token);
    if moved_token.as_deref() != stale_token && moved_token.is_some() {
        let _ = fs::hard_link(&aside, path);
    }
    fs::remove_file(&aside)
}

/// Takes the lock in `directory`, the directory of `session`.
pub(crate) fn acquire(
    directory: &Path,
    session: SessionId,
    timing: LockTiming,
    probe: &dyn ProcessProbe,
) -> Result<FileLock, StoreError> {
    let path = directory.join(LOCK_FILE);
    let io_error = |error| StoreError::io(&path, error);
    let record =
        LockRecord { holder: LockHolder::current(), token: Uuid::new_v4().simple().to_string() };
    let content = serde_json::to_vec(&record)?;

    for _ in 0..ACQUIRE_ATTEMPTS {
        match fs::OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(mut file) => {
                if let Err(error) = file.write_all(&content).and_then(|()| file.flush()) {
                    drop(file);
                    let _ = fs::remove_file(&path);
                    return Err(io_error(error));
                }
                return Ok(FileLock {
                    path,
                    token: record.token,
                    lost: Arc::default(),
                    heartbeat: None,
                });
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Err(StoreError::NotFound(session));
            }
            Err(error) => return Err(io_error(error)),
        }
        match examine(&path, timing, probe).map_err(io_error)? {
            Verdict::Held(holder) => return Err(StoreError::Locked { session, holder }),
            Verdict::Stale(token) => {
                tracing::warn!(
                    %session,
                    path = %path.display(),
                    "taking over a session lock whose holder is gone"
                );
                remove_stale(&path, token.as_deref()).map_err(io_error)?;
            }
            Verdict::Gone => {}
        }
    }
    // The file kept changing hands; whoever has it now is a live holder.
    match examine(&path, timing, probe).map_err(io_error)? {
        Verdict::Held(holder) => Err(StoreError::Locked { session, holder }),
        Verdict::Stale(_) | Verdict::Gone => {
            Err(StoreError::Locked { session, holder: LockHolder::unknown(SystemTime::now()) })
        }
    }
}

/// Removes a lock file whoever holds it. Returns the holder that was displaced.
pub(crate) fn break_lock(directory: &Path) -> Result<Option<LockHolder>, StoreError> {
    let path = directory.join(LOCK_FILE);
    let holder = read_record(&path).ok().map(|record| record.holder);
    match fs::remove_file(&path) {
        Ok(()) => Ok(Some(holder.unwrap_or_else(|| LockHolder::unknown(SystemTime::now())))),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(StoreError::io(&path, error)),
    }
}

#[cfg(test)]
mod tests {
    use std::fs::File;

    use tempfile::tempdir;

    use super::*;

    /// A probe with a fixed answer for every other process.
    struct Others(Option<bool>);

    impl ProcessProbe for Others {
        fn is_alive(&self, pid: u32) -> Option<bool> {
            if pid == std::process::id() { Some(true) } else { self.0 }
        }
    }

    const OTHER_PID: u32 = 4_000_000;

    fn timing() -> LockTiming {
        LockTiming {
            heartbeat_interval: Duration::from_millis(10),
            stale_after: Duration::from_secs(30),
        }
    }

    fn take(directory: &Path, probe: &dyn ProcessProbe) -> Result<FileLock, StoreError> {
        acquire(directory, SessionId::nil(), timing(), probe)
    }

    fn write_lock(directory: &Path, pid: u32, hostname: &str, token: &str) -> PathBuf {
        let record = LockRecord {
            holder: LockHolder { pid, hostname: hostname.into(), started_at: Utc::now() },
            token: token.into(),
        };
        let path = directory.join(LOCK_FILE);
        fs::write(&path, serde_json::to_vec(&record).unwrap()).unwrap();
        path
    }

    fn age(path: &Path, by: Duration) {
        File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(SystemTime::now() - by)
            .unwrap();
    }

    fn holder(result: Result<FileLock, StoreError>) -> LockHolder {
        match result {
            Err(StoreError::Locked { holder, session }) => {
                assert_eq!(session, SessionId::nil());
                holder
            }
            Err(other) => panic!("expected the lock to be held, got {other:?}"),
            Ok(_) => panic!("expected the lock to be held, but it was acquired"),
        }
    }

    #[test]
    fn the_lock_file_names_its_holder_and_is_removed_on_release() {
        let temp = tempdir().unwrap();
        let before = Utc::now();

        let lock = take(temp.path(), &SystemProbe).unwrap();

        let record = read_record(&lock.path).unwrap();
        assert_eq!(record.holder.pid, std::process::id());
        assert_eq!(record.holder.hostname, local_hostname());
        assert!(record.holder.started_at >= before && record.holder.started_at <= Utc::now());
        let path = lock.path.clone();
        drop(lock);
        assert!(!path.exists());
    }

    #[test]
    fn a_second_acquisition_reports_the_live_holder() {
        let temp = tempdir().unwrap();
        let first = take(temp.path(), &SystemProbe).unwrap();

        let held_by = holder(take(temp.path(), &SystemProbe));

        assert_eq!(held_by.pid, std::process::id());
        assert_eq!(held_by.hostname, local_hostname());
        assert!(held_by.to_string().contains(&format!("process {}", std::process::id())));
        drop(first);
        take(temp.path(), &SystemProbe).unwrap();
    }

    #[test]
    fn a_missing_session_directory_is_not_found() {
        let temp = tempdir().unwrap();
        let result = take(&temp.path().join("missing"), &SystemProbe);
        assert!(matches!(result, Err(StoreError::NotFound(_))));
    }

    #[test]
    fn a_lock_whose_local_process_is_dead_is_taken_over() {
        let temp = tempdir().unwrap();
        let path = write_lock(temp.path(), OTHER_PID, local_hostname(), "stale");

        let lock = take(temp.path(), &Others(Some(false))).unwrap();

        assert_eq!(read_record(&path).unwrap().holder.pid, std::process::id());
        drop(lock);
        assert!(!path.exists());
        let leftovers: Vec<_> = fs::read_dir(temp.path()).unwrap().collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
    }

    #[test]
    fn a_lock_whose_local_process_is_alive_is_held_however_old_it_is() {
        let temp = tempdir().unwrap();
        let path = write_lock(temp.path(), OTHER_PID, local_hostname(), "live");
        age(&path, Duration::from_secs(86_400));

        assert_eq!(holder(take(temp.path(), &Others(Some(true)))).pid, OTHER_PID);
        assert_eq!(read_record(&path).unwrap().token, "live");
    }

    #[test]
    fn an_unprobeable_local_process_falls_back_to_the_heartbeat() {
        let temp = tempdir().unwrap();
        let path = write_lock(temp.path(), OTHER_PID, local_hostname(), "unknown");

        assert_eq!(holder(take(temp.path(), &Others(None))).pid, OTHER_PID);

        age(&path, Duration::from_secs(31));
        take(temp.path(), &Others(None)).unwrap();
    }

    #[test]
    fn a_lock_from_another_host_is_judged_by_its_heartbeat_not_its_pid() {
        let temp = tempdir().unwrap();
        // The process ID means nothing on this host, even if a probe would
        // call it dead.
        let path = write_lock(temp.path(), OTHER_PID, "another-host", "remote");

        let held_by = holder(take(temp.path(), &Others(Some(false))));
        assert_eq!(held_by.hostname, "another-host");

        age(&path, Duration::from_secs(29));
        holder(take(temp.path(), &Others(Some(false))));
        age(&path, Duration::from_secs(31));
        take(temp.path(), &Others(Some(true))).unwrap();
    }

    #[test]
    fn an_unreadable_lock_file_is_held_while_fresh_and_stale_when_old() {
        let temp = tempdir().unwrap();
        let path = temp.path().join(LOCK_FILE);
        // What a reader sees between `create_new` and the holder's write.
        fs::write(&path, b"").unwrap();

        let held_by = holder(take(temp.path(), &SystemProbe));
        assert_eq!(held_by.pid, 0);
        assert!(held_by.to_string().contains("unidentified process"));

        age(&path, Duration::from_secs(31));
        take(temp.path(), &SystemProbe).unwrap();
    }

    #[test]
    fn releasing_does_not_remove_a_lock_that_someone_else_took_over() {
        let temp = tempdir().unwrap();
        let lock = take(temp.path(), &SystemProbe).unwrap();
        let path = write_lock(temp.path(), OTHER_PID, "another-host", "successor");

        drop(lock);

        assert_eq!(read_record(&path).unwrap().token, "successor");
    }

    #[test]
    fn removing_a_stale_lock_restores_a_live_one_it_moved_by_mistake() {
        let temp = tempdir().unwrap();
        // Judged stale with token "stale", but replaced before the rename.
        let path = write_lock(temp.path(), OTHER_PID, "another-host", "successor");

        remove_stale(&path, Some("stale")).unwrap();

        assert_eq!(read_record(&path).unwrap().token, "successor");
        assert_eq!(fs::read_dir(temp.path()).unwrap().count(), 1);
    }

    #[test]
    fn breaking_a_lock_reports_who_held_it() {
        let temp = tempdir().unwrap();
        assert_eq!(break_lock(temp.path()).unwrap(), None);
        write_lock(temp.path(), OTHER_PID, "another-host", "held");

        let displaced = break_lock(temp.path()).unwrap().unwrap();

        assert_eq!((displaced.pid, displaced.hostname.as_str()), (OTHER_PID, "another-host"));
        take(temp.path(), &SystemProbe).unwrap();
    }

    #[tokio::test]
    async fn the_heartbeat_refreshes_the_modification_time() {
        let temp = tempdir().unwrap();
        let mut lock = take(temp.path(), &SystemProbe).unwrap();
        age(&lock.path, Duration::from_secs(3600));
        let aged = fs::metadata(&lock.path).unwrap().modified().unwrap();

        lock.start_heartbeat(Duration::from_millis(10));

        let mut waited = Duration::ZERO;
        while fs::metadata(&lock.path).unwrap().modified().unwrap() == aged {
            assert!(waited < Duration::from_secs(10), "the heartbeat never ran");
            tokio::time::sleep(Duration::from_millis(5)).await;
            waited += Duration::from_millis(5);
        }
        let guard = lock.into_guard();
        assert!(guard.is_exclusive() && !guard.is_lost());
    }

    #[tokio::test]
    async fn a_holder_notices_that_its_lock_was_taken_away() {
        let temp = tempdir().unwrap();
        let mut lock = take(temp.path(), &SystemProbe).unwrap();
        lock.start_heartbeat(Duration::from_millis(10));
        let guard = lock.into_guard();

        let path = write_lock(temp.path(), OTHER_PID, "another-host", "successor");

        let mut waited = Duration::ZERO;
        while !guard.is_lost() {
            assert!(waited < Duration::from_secs(10), "the loss was never noticed");
            tokio::time::sleep(Duration::from_millis(5)).await;
            waited += Duration::from_millis(5);
        }
        drop(guard);
        assert_eq!(read_record(&path).unwrap().token, "successor");
    }

    #[cfg(unix)]
    #[test]
    fn the_system_probe_tells_a_running_process_from_an_exited_one() {
        let mut child = Command::new("sleep").arg("30").spawn().unwrap();
        let pid = child.id();

        assert_eq!(SystemProbe.is_alive(pid), Some(true));
        assert_eq!(SystemProbe.is_alive(std::process::id()), Some(true));

        child.kill().unwrap();
        child.wait().unwrap();
        assert_eq!(SystemProbe.is_alive(pid), Some(false));
        // Not a process: these would address a process group.
        assert_eq!(SystemProbe.is_alive(0), None);
        assert_eq!(SystemProbe.is_alive(u32::MAX), None);
    }

    #[test]
    fn an_unlocked_guard_excludes_nobody() {
        let guard = SessionGuard::unlocked();
        assert!(!guard.is_exclusive() && !guard.is_lost());
        assert_eq!(format!("{guard:?}"), "SessionGuard { exclusive: false, lost: false }");
    }

    #[test]
    fn the_hostname_is_stable_and_not_empty() {
        assert!(!local_hostname().is_empty());
        assert_eq!(local_hostname(), local_hostname());
        assert_eq!(local_hostname(), local_hostname().trim());
    }
}
