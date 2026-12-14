//! Appending to the file store's event log: buffering, handle reuse, and
//! session directories that disappear while a handle is open.

mod support;

use std::{fs, time::Duration};

use harness_runtime::{FileSessionStore, FileStoreOptions, SessionStore, StoreError};
use support::{delta, durable, events_path, lines, saved_session, session_dir};
use tempfile::tempdir;

fn flush_after(interval: Duration) -> FileStoreOptions {
    FileStoreOptions { transient_flush_interval: interval, ..FileStoreOptions::default() }
}

/// Deltas stay buffered until something other than the timer writes them.
fn never_flush() -> FileStoreOptions {
    flush_after(Duration::from_secs(3600))
}

#[tokio::test]
async fn buffered_deltas_reach_the_log_within_the_flush_interval() {
    let temp = tempdir().unwrap();
    let store = FileSessionStore::with_options(temp.path(), flush_after(Duration::from_millis(20)))
        .await
        .unwrap();
    let session = saved_session(&store).await;
    let events = [delta(&session, 1), delta(&session, 2), delta(&session, 3)];
    for event in &events {
        store.append(event).await.unwrap();
    }

    // No further store calls: only the timer can write the buffer.
    let path = events_path(temp.path(), session.id);
    let mut waited = Duration::ZERO;
    while fs::read(&path).unwrap() != lines(&events) {
        assert!(waited < Duration::from_secs(10), "deltas were never flushed");
        tokio::time::sleep(Duration::from_millis(10)).await;
        waited += Duration::from_millis(10);
    }
}

#[tokio::test]
async fn deltas_appended_after_a_timer_flush_are_flushed_by_a_new_timer() {
    let temp = tempdir().unwrap();
    let store = FileSessionStore::with_options(temp.path(), flush_after(Duration::from_millis(10)))
        .await
        .unwrap();
    let session = saved_session(&store).await;
    let path = events_path(temp.path(), session.id);

    for sequence in 1..=3 {
        store.append(&delta(&session, sequence)).await.unwrap();
        let mut waited = Duration::ZERO;
        while fs::read(&path).unwrap().iter().filter(|byte| **byte == b'\n').count()
            < sequence as usize
        {
            assert!(waited < Duration::from_secs(10), "delta {sequence} was never flushed");
            tokio::time::sleep(Duration::from_millis(5)).await;
            waited += Duration::from_millis(5);
        }
    }
}

#[tokio::test]
async fn flush_makes_buffered_deltas_visible_to_another_store() {
    let temp = tempdir().unwrap();
    let writer = FileSessionStore::with_options(temp.path(), never_flush()).await.unwrap();
    let reader = FileSessionStore::new(temp.path()).await.unwrap();
    let session = saved_session(&writer).await;
    let events = [durable(&session, 1), delta(&session, 2), delta(&session, 3)];
    for event in &events {
        writer.append(event).await.unwrap();
    }
    assert_eq!(reader.events(session.id).await.unwrap(), events[..1]);

    writer.flush().await.unwrap();

    assert_eq!(reader.events(session.id).await.unwrap(), events);
}

#[tokio::test]
async fn events_include_deltas_that_are_still_buffered() {
    let temp = tempdir().unwrap();
    let store = FileSessionStore::with_options(temp.path(), never_flush()).await.unwrap();
    let session = saved_session(&store).await;
    let events = [delta(&session, 1), delta(&session, 2)];
    for event in &events {
        store.append(event).await.unwrap();
    }

    assert_eq!(store.events(session.id).await.unwrap(), events);
    // A clone shares the buffer.
    store.append(&delta(&session, 3)).await.unwrap();
    assert_eq!(store.clone().events(session.id).await.unwrap().len(), 3);
}

#[tokio::test]
async fn appending_to_a_session_that_was_never_saved_is_not_found() {
    let temp = tempdir().unwrap();
    let store = FileSessionStore::new(temp.path()).await.unwrap();
    let session = harness_core::Session::new("/workspace".into(), "mock");

    for event in [durable(&session, 1), delta(&session, 1)] {
        assert!(matches!(
            store.append(&event).await,
            Err(StoreError::NotFound(id)) if id == session.id
        ));
    }
    assert!(!session_dir(temp.path(), session.id).exists());
    assert!(matches!(store.events(session.id).await, Err(StoreError::NotFound(_))));
}

#[tokio::test]
async fn a_durable_append_after_the_directory_is_deleted_is_not_found() {
    let temp = tempdir().unwrap();
    let store = FileSessionStore::with_options(temp.path(), never_flush()).await.unwrap();
    let session = saved_session(&store).await;
    store.append(&durable(&session, 1)).await.unwrap();
    store.append(&delta(&session, 2)).await.unwrap();

    fs::remove_dir_all(session_dir(temp.path(), session.id)).unwrap();

    assert!(matches!(
        store.append(&durable(&session, 3)).await,
        Err(StoreError::NotFound(id)) if id == session.id
    ));
    // The store must not resurrect the directory.
    assert!(!session_dir(temp.path(), session.id).exists());
    assert!(matches!(store.append(&delta(&session, 3)).await, Err(StoreError::NotFound(_))));
    assert!(matches!(store.events(session.id).await, Err(StoreError::NotFound(_))));
}

#[tokio::test]
async fn flushing_deltas_for_a_deleted_directory_reports_not_found_once() {
    let temp = tempdir().unwrap();
    let store = FileSessionStore::with_options(temp.path(), never_flush()).await.unwrap();
    let session = saved_session(&store).await;
    store.append(&delta(&session, 1)).await.unwrap();
    fs::remove_dir_all(session_dir(temp.path(), session.id)).unwrap();

    assert!(matches!(store.flush().await, Err(StoreError::NotFound(_))));
    // Nothing is left buffered for the vanished session.
    store.flush().await.unwrap();
}

#[tokio::test]
async fn a_session_recreated_after_deletion_gets_a_fresh_log() {
    let temp = tempdir().unwrap();
    let store = FileSessionStore::with_options(temp.path(), never_flush()).await.unwrap();
    let session = saved_session(&store).await;
    store.append(&durable(&session, 1)).await.unwrap();
    store.append(&delta(&session, 2)).await.unwrap();

    fs::remove_dir_all(session_dir(temp.path(), session.id)).unwrap();
    store.save(&session).await.unwrap();
    let first = durable(&session, 1);
    store.append(&first).await.unwrap();

    // Neither the old record nor the delta buffered for the old log leak in.
    assert_eq!(fs::read(events_path(temp.path(), session.id)).unwrap(), lines(&[first]));
}

#[tokio::test]
async fn a_deleted_log_file_is_recreated_inside_an_existing_session() {
    let temp = tempdir().unwrap();
    let store = FileSessionStore::new(temp.path()).await.unwrap();
    let session = saved_session(&store).await;
    store.append(&durable(&session, 1)).await.unwrap();

    fs::remove_file(events_path(temp.path(), session.id)).unwrap();
    let next = durable(&session, 1);
    store.append(&next).await.unwrap();

    assert_eq!(store.events(session.id).await.unwrap(), vec![next]);
}

#[tokio::test]
async fn concurrent_sessions_keep_their_events_apart_and_in_order() {
    let temp = tempdir().unwrap();
    let options = FileStoreOptions { max_open_logs: 3, ..FileStoreOptions::default() };
    let store = FileSessionStore::with_options(temp.path(), options).await.unwrap();
    let mut tasks = Vec::new();
    for _ in 0..8 {
        let store = store.clone();
        tasks.push(tokio::spawn(async move {
            let session = saved_session(&store).await;
            let mut events = Vec::new();
            for sequence in 1..=60 {
                let event = if sequence % 10 == 0 {
                    durable(&session, sequence)
                } else {
                    delta(&session, sequence)
                };
                store.append(&event).await.unwrap();
                events.push(event);
            }
            (session.id, events)
        }));
    }

    for task in tasks {
        let (id, events) = task.await.unwrap();
        assert_eq!(store.events(id).await.unwrap(), events);
    }
}
