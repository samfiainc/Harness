//! Session locks through the store API. Two stores over one directory stand
//! in for two processes.

mod support;

use std::{fs, time::Duration};

use async_trait::async_trait;
use harness_core::{Event, Session, SessionId};
use harness_runtime::{
    FileSessionStore, FileStoreOptions, LockTiming, SessionStore, SessionSummary, StoreError,
};
use support::{durable, saved_session, session_dir};
use tempfile::tempdir;

fn lock_path(root: &std::path::Path, id: SessionId) -> std::path::PathBuf {
    session_dir(root, id).join("session.lock")
}

#[tokio::test]
async fn a_session_locked_by_one_store_is_refused_to_another() {
    let temp = tempdir().unwrap();
    let first = FileSessionStore::new(temp.path()).await.unwrap();
    let second = FileSessionStore::new(temp.path()).await.unwrap();
    let session = saved_session(&first).await;

    let guard = first.lock(session.id).await.unwrap();
    assert!(guard.is_exclusive());

    match second.lock(session.id).await {
        Err(StoreError::Locked { session: id, holder }) => {
            assert_eq!(id, session.id);
            assert_eq!(holder.pid, std::process::id());
            assert!(!holder.hostname.is_empty());
        }
        other => panic!("expected the session to be locked, got {other:?}"),
    }
    // The same store cannot lock it twice either.
    assert!(matches!(first.lock(session.id).await, Err(StoreError::Locked { .. })));

    drop(guard);
    assert!(!lock_path(temp.path(), session.id).exists());
    let _reacquired = second.lock(session.id).await.unwrap();
}

#[tokio::test]
async fn locks_are_per_session() {
    let temp = tempdir().unwrap();
    let store = FileSessionStore::new(temp.path()).await.unwrap();
    let first = saved_session(&store).await;
    let second = saved_session(&store).await;

    let _first = store.lock(first.id).await.unwrap();
    let _second = store.lock(second.id).await.unwrap();
}

#[tokio::test]
async fn locking_a_session_that_does_not_exist_is_not_found() {
    let temp = tempdir().unwrap();
    let store = FileSessionStore::new(temp.path()).await.unwrap();
    let id = SessionId::new();

    assert!(matches!(store.lock(id).await, Err(StoreError::NotFound(missing)) if missing == id));
    assert!(!session_dir(temp.path(), id).exists());
}

#[tokio::test]
async fn only_one_of_many_concurrent_claims_wins() {
    let temp = tempdir().unwrap();
    let store = FileSessionStore::new(temp.path()).await.unwrap();
    let session = saved_session(&store).await;
    let mut claims = Vec::new();
    for _ in 0..16 {
        let store = FileSessionStore::new(temp.path()).await.unwrap();
        claims.push(tokio::spawn(async move { store.lock(session.id).await }));
    }

    let mut guards = Vec::new();
    for claim in claims {
        match claim.await.unwrap() {
            Ok(guard) => guards.push(guard),
            Err(StoreError::Locked { .. }) => {}
            Err(other) => panic!("unexpected error: {other}"),
        }
    }

    assert_eq!(guards.len(), 1);
}

#[tokio::test]
async fn the_lock_does_not_block_reads_or_the_holders_writes() {
    let temp = tempdir().unwrap();
    let holder = FileSessionStore::new(temp.path()).await.unwrap();
    let observer = FileSessionStore::new(temp.path()).await.unwrap();
    let session = saved_session(&holder).await;
    let _guard = holder.lock(session.id).await.unwrap();

    holder.append(&durable(&session, 1)).await.unwrap();
    holder.save(&session).await.unwrap();

    assert_eq!(observer.load(session.id).await.unwrap(), session);
    assert_eq!(observer.events(session.id).await.unwrap().len(), 1);
    assert_eq!(observer.list().await.unwrap().len(), 1);
}

#[cfg(unix)]
#[tokio::test]
async fn a_lock_left_by_a_process_that_exited_is_taken_over() {
    let temp = tempdir().unwrap();
    let store = FileSessionStore::new(temp.path()).await.unwrap();
    let session = saved_session(&store).await;
    // A real process ID that is no longer running.
    let mut child = std::process::Command::new("true").spawn().unwrap();
    let dead_pid = child.id();
    child.wait().unwrap();
    // Written by a store on this host: the holder's host name is whatever a
    // live lock records.
    let guard = store.lock(session.id).await.unwrap();
    let path = lock_path(temp.path(), session.id);
    let mut record: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    std::mem::forget(guard);
    record["pid"] = dead_pid.into();
    record["token"] = "crashed".into();
    fs::write(&path, serde_json::to_vec(&record).unwrap()).unwrap();

    let guard = store.lock(session.id).await.unwrap();

    let record: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert_eq!(record["pid"], std::process::id());
    assert!(record["started_at"].is_string() && record["hostname"].is_string());
    drop(guard);
    assert!(!path.exists());
}

#[tokio::test]
async fn a_lock_from_another_host_expires_when_its_heartbeat_stops() {
    let temp = tempdir().unwrap();
    let options = FileStoreOptions {
        lock_timing: LockTiming {
            heartbeat_interval: Duration::from_millis(10),
            stale_after: Duration::from_millis(150),
        },
        ..FileStoreOptions::default()
    };
    let store = FileSessionStore::with_options(temp.path(), options).await.unwrap();
    let session = saved_session(&store).await;
    let path = lock_path(temp.path(), session.id);
    let record = serde_json::json!({
        "pid": 1,
        "hostname": "a-host-that-is-not-this-one",
        "started_at": "2026-01-01T00:00:00Z",
        "token": "remote",
    });
    fs::write(&path, serde_json::to_vec(&record).unwrap()).unwrap();

    match store.lock(session.id).await {
        Err(StoreError::Locked { holder, .. }) => {
            assert_eq!(holder.hostname, "a-host-that-is-not-this-one");
            assert_eq!(holder.pid, 1);
        }
        other => panic!("expected the session to be locked, got {other:?}"),
    }

    tokio::time::sleep(Duration::from_millis(200)).await;
    let _guard = store.lock(session.id).await.unwrap();
}

#[tokio::test]
async fn a_held_lock_outlives_the_stale_threshold_because_it_heartbeats() {
    let temp = tempdir().unwrap();
    let options = FileStoreOptions {
        lock_timing: LockTiming {
            heartbeat_interval: Duration::from_millis(10),
            stale_after: Duration::from_millis(150),
        },
        ..FileStoreOptions::default()
    };
    let store = FileSessionStore::with_options(temp.path(), options).await.unwrap();
    let session = saved_session(&store).await;
    let guard = store.lock(session.id).await.unwrap();
    let path = lock_path(temp.path(), session.id);
    let acquired = fs::metadata(&path).unwrap().modified().unwrap();

    tokio::time::sleep(Duration::from_millis(300)).await;

    assert!(fs::metadata(&path).unwrap().modified().unwrap() > acquired);
    assert!(!guard.is_lost());
    assert!(matches!(store.lock(session.id).await, Err(StoreError::Locked { .. })));
}

#[tokio::test]
async fn breaking_a_lock_frees_the_session_and_the_old_holder_notices() {
    let temp = tempdir().unwrap();
    let options = FileStoreOptions {
        lock_timing: LockTiming {
            heartbeat_interval: Duration::from_millis(10),
            ..LockTiming::default()
        },
        ..FileStoreOptions::default()
    };
    let store = FileSessionStore::with_options(temp.path(), options).await.unwrap();
    let session = saved_session(&store).await;
    assert_eq!(store.break_lock(session.id).await.unwrap(), None);
    let displaced_guard = store.lock(session.id).await.unwrap();

    let displaced = store.break_lock(session.id).await.unwrap().unwrap();

    assert_eq!(displaced.pid, std::process::id());
    let successor = store.lock(session.id).await.unwrap();
    let mut waited = Duration::ZERO;
    while !displaced_guard.is_lost() {
        assert!(waited < Duration::from_secs(10), "the displaced holder never noticed");
        tokio::time::sleep(Duration::from_millis(5)).await;
        waited += Duration::from_millis(5);
    }
    // The displaced guard must not release its successor's lock.
    drop(displaced_guard);
    assert!(lock_path(temp.path(), session.id).exists());
    assert!(!successor.is_lost());
}

/// A store that implements only the required methods.
struct MinimalStore;

#[async_trait]
impl SessionStore for MinimalStore {
    async fn save(&self, _: &Session) -> Result<(), StoreError> {
        Ok(())
    }

    async fn append(&self, _: &Event) -> Result<(), StoreError> {
        Ok(())
    }

    async fn load(&self, id: SessionId) -> Result<Session, StoreError> {
        Err(StoreError::NotFound(id))
    }

    async fn events(&self, id: SessionId) -> Result<Vec<Event>, StoreError> {
        Err(StoreError::NotFound(id))
    }

    async fn list(&self) -> Result<Vec<SessionSummary>, StoreError> {
        Ok(Vec::new())
    }
}

#[tokio::test]
async fn stores_without_locking_hand_out_guards_that_exclude_nobody() {
    let store = MinimalStore;
    let id = SessionId::new();

    let first = store.lock(id).await.unwrap();
    let second = store.lock(id).await.unwrap();

    assert!(!first.is_exclusive() && !second.is_exclusive());
}
