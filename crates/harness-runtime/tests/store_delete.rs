//! Deleting sessions from the file store.

mod support;

use std::{fs, time::Duration};

use harness_core::SessionId;
use harness_runtime::{FileSessionStore, FileStoreOptions, SessionStore, StoreError};
use support::{MinimalStore, delta, durable, saved_session, session_dir, snapshot_path};
use tempfile::tempdir;

fn root_entries(root: &std::path::Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(root)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

#[tokio::test]
async fn a_deleted_session_is_gone_from_every_operation_and_from_disk() {
    let temp = tempdir().unwrap();
    let store = FileSessionStore::new(temp.path()).await.unwrap();
    let session = saved_session(&store).await;
    let kept = saved_session(&store).await;
    store.append(&durable(&session, 1)).await.unwrap();

    store.delete(session.id).await.unwrap();

    let not_found =
        |result: StoreError| matches!(result, StoreError::NotFound(id) if id == session.id);
    assert!(not_found(store.load(session.id).await.unwrap_err()));
    assert!(not_found(store.events(session.id).await.unwrap_err()));
    assert!(not_found(store.append(&durable(&session, 2)).await.unwrap_err()));
    assert!(not_found(store.lock(session.id).await.unwrap_err()));
    assert!(not_found(store.delete(session.id).await.unwrap_err()));
    let listed = store.list().await.unwrap();
    assert_eq!(listed.iter().map(|summary| summary.id).collect::<Vec<_>>(), [kept.id]);
    assert_eq!(root_entries(temp.path()), [kept.id.into_uuid().simple().to_string()]);
}

#[tokio::test]
async fn a_session_that_never_existed_is_not_found() {
    let temp = tempdir().unwrap();
    let store = FileSessionStore::new(temp.path()).await.unwrap();

    assert!(matches!(store.delete(SessionId::new()).await, Err(StoreError::NotFound(_))));
    assert!(root_entries(temp.path()).is_empty());
}

#[tokio::test]
async fn a_locked_session_is_not_deleted() {
    let temp = tempdir().unwrap();
    let holder = FileSessionStore::new(temp.path()).await.unwrap();
    let other = FileSessionStore::new(temp.path()).await.unwrap();
    let session = saved_session(&holder).await;
    holder.append(&durable(&session, 1)).await.unwrap();
    let guard = holder.lock(session.id).await.unwrap();

    for store in [&other, &holder] {
        match store.delete(session.id).await {
            Err(StoreError::Locked { session: id, holder }) => {
                assert_eq!(id, session.id);
                assert_eq!(holder.pid, std::process::id());
            }
            other => panic!("expected the session to be locked, got {other:?}"),
        }
    }
    assert_eq!(other.load(session.id).await.unwrap(), session);
    assert_eq!(other.events(session.id).await.unwrap().len(), 1);
    assert!(!guard.is_lost());

    drop(guard);
    other.delete(session.id).await.unwrap();
    assert!(!session_dir(temp.path(), session.id).exists());
}

#[tokio::test]
async fn deltas_buffered_for_a_deleted_session_are_dropped_quietly() {
    let temp = tempdir().unwrap();
    let options = FileStoreOptions {
        transient_flush_interval: Duration::from_millis(10),
        ..FileStoreOptions::default()
    };
    let store = FileSessionStore::with_options(temp.path(), options).await.unwrap();
    let session = saved_session(&store).await;
    store.append(&delta(&session, 1)).await.unwrap();

    store.delete(session.id).await.unwrap();

    // Neither an explicit flush nor the timer brings anything back.
    store.flush().await.unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(root_entries(temp.path()).is_empty());
    assert!(matches!(store.append(&delta(&session, 2)).await, Err(StoreError::NotFound(_))));
}

#[tokio::test]
async fn another_store_with_the_log_open_sees_the_deletion() {
    let temp = tempdir().unwrap();
    let writer = FileSessionStore::new(temp.path()).await.unwrap();
    let deleter = FileSessionStore::new(temp.path()).await.unwrap();
    let session = saved_session(&writer).await;
    writer.append(&durable(&session, 1)).await.unwrap();

    deleter.delete(session.id).await.unwrap();

    assert!(matches!(writer.append(&durable(&session, 2)).await, Err(StoreError::NotFound(_))));
    assert!(root_entries(temp.path()).is_empty());
}

#[tokio::test]
async fn an_id_can_be_reused_after_deletion_with_a_new_history() {
    let temp = tempdir().unwrap();
    let store = FileSessionStore::new(temp.path()).await.unwrap();
    let session = saved_session(&store).await;
    for sequence in 1..=3 {
        store.append(&durable(&session, sequence)).await.unwrap();
    }
    store.delete(session.id).await.unwrap();

    store.save(&session).await.unwrap();
    let first = durable(&session, 1);
    store.append(&first).await.unwrap();

    assert_eq!(store.events(session.id).await.unwrap(), vec![first]);
}

#[tokio::test]
async fn readers_racing_a_deletion_see_the_whole_session_or_none_of_it() {
    let temp = tempdir().unwrap();
    let store = FileSessionStore::new(temp.path()).await.unwrap();
    for _ in 0..20 {
        let session = saved_session(&store).await;
        for sequence in 1..=5 {
            store.append(&durable(&session, sequence)).await.unwrap();
        }
        let reader = FileSessionStore::new(temp.path()).await.unwrap();
        let expected = session.clone();
        let reading = tokio::spawn(async move {
            loop {
                match reader.load(expected.id).await {
                    Ok(loaded) => assert_eq!(loaded, expected),
                    Err(StoreError::NotFound(_)) => break,
                    Err(other) => panic!("a reader saw a damaged session: {other}"),
                }
                match reader.events(expected.id).await {
                    Ok(events) => assert_eq!(events.len(), 5),
                    Err(StoreError::NotFound(_)) => break,
                    Err(other) => panic!("a reader saw a damaged log: {other}"),
                }
            }
        });
        tokio::task::yield_now().await;

        store.delete(session.id).await.unwrap();

        reading.await.unwrap();
    }
}

#[tokio::test]
async fn directories_left_by_an_interrupted_deletion_are_ignored_and_then_removed() {
    let temp = tempdir().unwrap();
    let store = FileSessionStore::new(temp.path()).await.unwrap();
    let session = saved_session(&store).await;
    // A crash after the rename, before the files were removed.
    let leftover = temp.path().join(format!(
        ".deleted-{}-0123456789abcdef0123456789abcdef",
        session.id.into_uuid().simple()
    ));
    fs::rename(session_dir(temp.path(), session.id), &leftover).unwrap();
    assert!(leftover.join("session.json").exists());

    assert!(store.list().await.unwrap().is_empty());
    assert!(matches!(store.load(session.id).await, Err(StoreError::NotFound(_))));

    let reopened = FileSessionStore::new(temp.path()).await.unwrap();
    assert!(!leftover.exists());
    assert!(reopened.list().await.unwrap().is_empty());
}

#[tokio::test]
async fn listing_ignores_entries_that_are_not_session_directories() {
    let temp = tempdir().unwrap();
    let store = FileSessionStore::new(temp.path()).await.unwrap();
    let session = saved_session(&store).await;
    let snapshot = fs::read(snapshot_path(temp.path(), session.id)).unwrap();
    for name in ["backup", "not-a-uuid-but-32-characters-long"] {
        fs::create_dir(temp.path().join(name)).unwrap();
        fs::write(temp.path().join(name).join("session.json"), &snapshot).unwrap();
    }
    fs::write(temp.path().join("notes.txt"), b"unrelated").unwrap();

    let listed = store.list().await.unwrap();

    assert_eq!(listed.iter().map(|summary| summary.id).collect::<Vec<_>>(), [session.id]);
}

#[tokio::test]
async fn stores_that_cannot_delete_say_so() {
    let error = MinimalStore.delete(SessionId::new()).await.unwrap_err();

    assert!(matches!(error, StoreError::Unsupported { .. }));
    assert_eq!(error.to_string(), "this session store does not support deleting sessions");
}
