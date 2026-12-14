//! The file store only accepts the next event of a session, across reopening
//! and after an interrupted append.

mod support;

use std::{fs, io::Write, time::Duration};

use harness_core::{Event, EventKind, Session};
use harness_runtime::{
    FileSessionStore, FileStoreOptions, JournalIssue, SessionStore, StoreError, fork_session,
};
use support::{delta, durable, events_path, lines, saved_session};
use tempfile::tempdir;

fn never_flush() -> FileStoreOptions {
    FileStoreOptions {
        transient_flush_interval: Duration::from_secs(3600),
        ..FileStoreOptions::default()
    }
}

fn conflict(result: Result<(), StoreError>) -> (u64, u64) {
    match result {
        Err(StoreError::SequenceConflict { expected, actual, .. }) => (expected, actual),
        other => panic!("expected a sequence conflict, got {other:?}"),
    }
}

#[tokio::test]
async fn the_first_event_must_have_sequence_one() {
    let temp = tempdir().unwrap();
    let store = FileSessionStore::new(temp.path()).await.unwrap();
    let session = saved_session(&store).await;

    assert_eq!(conflict(store.append(&durable(&session, 2)).await), (1, 2));
    assert_eq!(conflict(store.append(&delta(&session, 0)).await), (1, 0));
    assert!(store.events(session.id).await.unwrap().is_empty());
}

#[tokio::test]
async fn gaps_and_repeats_are_rejected_and_leave_the_log_untouched() {
    let temp = tempdir().unwrap();
    let store = FileSessionStore::with_options(temp.path(), never_flush()).await.unwrap();
    let session = saved_session(&store).await;
    let accepted = [durable(&session, 1), delta(&session, 2), durable(&session, 3)];
    for event in &accepted {
        store.append(event).await.unwrap();
    }

    for rejected in [durable(&session, 3), durable(&session, 5), delta(&session, 1)] {
        let actual = rejected.sequence;
        assert_eq!(conflict(store.append(&rejected).await), (4, actual));
    }

    assert_eq!(fs::read(events_path(temp.path(), session.id)).unwrap(), lines(&accepted));
    // The rejection did not disturb the expected sequence.
    store.append(&durable(&session, 4)).await.unwrap();
}

#[tokio::test]
async fn buffered_deltas_count_towards_the_expected_sequence() {
    let temp = tempdir().unwrap();
    let store = FileSessionStore::with_options(temp.path(), never_flush()).await.unwrap();
    let session = saved_session(&store).await;
    store.append(&delta(&session, 1)).await.unwrap();
    store.append(&delta(&session, 2)).await.unwrap();

    // Both deltas are still in memory; the log file is empty.
    assert!(fs::read(events_path(temp.path(), session.id)).unwrap().is_empty());
    assert_eq!(conflict(store.append(&delta(&session, 2)).await), (3, 2));
    assert_eq!(conflict(store.append(&durable(&session, 4)).await), (3, 4));
    store.append(&durable(&session, 3)).await.unwrap();
}

#[tokio::test]
async fn the_expected_sequence_is_recovered_from_the_log_after_reopening() {
    let temp = tempdir().unwrap();
    let session = {
        let store = FileSessionStore::new(temp.path()).await.unwrap();
        let session = saved_session(&store).await;
        for sequence in 1..=3 {
            store.append(&durable(&session, sequence)).await.unwrap();
        }
        session
    };

    let reopened = FileSessionStore::new(temp.path()).await.unwrap();

    assert_eq!(conflict(reopened.append(&durable(&session, 3)).await), (4, 3));
    assert_eq!(conflict(reopened.append(&delta(&session, 1)).await), (4, 1));
    reopened.append(&delta(&session, 4)).await.unwrap();
    reopened.append(&durable(&session, 5)).await.unwrap();
    assert_eq!(reopened.events(session.id).await.unwrap().len(), 5);
}

#[tokio::test]
async fn a_torn_final_record_does_not_count_as_stored() {
    let temp = tempdir().unwrap();
    let store = FileSessionStore::new(temp.path()).await.unwrap();
    let session = saved_session(&store).await;
    let first = durable(&session, 1);
    store.append(&first).await.unwrap();
    drop(store);
    // A crash in the middle of writing event 2.
    let torn = lines(&[durable(&session, 2)]);
    fs::OpenOptions::new()
        .append(true)
        .open(events_path(temp.path(), session.id))
        .unwrap()
        .write_all(&torn[..torn.len() / 2])
        .unwrap();

    let reopened = FileSessionStore::new(temp.path()).await.unwrap();

    assert_eq!(conflict(reopened.append(&durable(&session, 3)).await), (2, 3));
    let second = durable(&session, 2);
    reopened.append(&second).await.unwrap();
    assert_eq!(fs::read(events_path(temp.path(), session.id)).unwrap(), lines(&[first, second]));
}

#[tokio::test]
async fn two_stores_over_one_directory_cannot_both_append_the_same_sequence() {
    let temp = tempdir().unwrap();
    let first = FileSessionStore::new(temp.path()).await.unwrap();
    let second = FileSessionStore::new(temp.path()).await.unwrap();
    let session = saved_session(&first).await;
    first.append(&durable(&session, 1)).await.unwrap();

    // The second store reads the log when it first appends, so it sees event 1.
    assert_eq!(conflict(second.append(&durable(&session, 1)).await), (2, 1));
    second.append(&durable(&session, 2)).await.unwrap();
}

#[tokio::test]
async fn a_store_with_the_log_open_notices_another_writers_append() {
    let temp = tempdir().unwrap();
    let first = FileSessionStore::with_options(temp.path(), never_flush()).await.unwrap();
    let second = FileSessionStore::new(temp.path()).await.unwrap();
    let session = saved_session(&first).await;
    // `first` now has the log open and expects sequence 2 next.
    first.append(&durable(&session, 1)).await.unwrap();
    let theirs = durable(&session, 2);
    second.append(&theirs).await.unwrap();

    assert_eq!(conflict(first.append(&durable(&session, 2)).await), (3, 2));

    let ours = durable(&session, 3);
    first.append(&ours).await.unwrap();
    let stored = second.events(session.id).await.unwrap();
    assert_eq!(stored[1..], [theirs, ours]);
    assert!(first.journal(session.id).await.unwrap().is_complete());
}

#[tokio::test]
async fn deltas_buffered_against_a_log_another_writer_extended_are_not_written() {
    let temp = tempdir().unwrap();
    let first = FileSessionStore::with_options(temp.path(), never_flush()).await.unwrap();
    let second = FileSessionStore::new(temp.path()).await.unwrap();
    let session = saved_session(&first).await;
    first.append(&durable(&session, 1)).await.unwrap();
    // Accepted into memory as sequences 2 and 3 ...
    first.append(&delta(&session, 2)).await.unwrap();
    first.append(&delta(&session, 3)).await.unwrap();
    // ... while another writer stores a different event 2.
    let theirs = durable(&session, 2);
    second.append(&theirs).await.unwrap();

    assert_eq!(conflict(first.append(&durable(&session, 4)).await), (3, 4));

    // The log holds no duplicate sequence and no orphaned delta.
    let journal = second.journal(session.id).await.unwrap();
    assert!(journal.is_complete(), "{:?}", journal.recovery);
    assert_eq!(journal.events.len(), 2);
    assert_eq!(journal.events[1], theirs);
    first.flush().await.unwrap();
    assert_eq!(second.events(session.id).await.unwrap().len(), 2);
}

#[tokio::test]
async fn a_log_ending_in_an_unparseable_record_refuses_appends() {
    let temp = tempdir().unwrap();
    let store = FileSessionStore::new(temp.path()).await.unwrap();
    let session = saved_session(&store).await;
    let mut bytes = lines(&[durable(&session, 1)]);
    let damaged_at = bytes.len();
    bytes.extend(b"not an event\n");
    fs::write(events_path(temp.path(), session.id), &bytes).unwrap();

    for event in [durable(&session, 2), delta(&session, 2)] {
        match store.append(&event).await {
            Err(StoreError::CorruptJournal {
                session: id,
                path,
                issue: JournalIssue::InvalidJson { line: 2, offset, .. },
            }) => {
                assert_eq!(id, session.id);
                assert_eq!(path, events_path(temp.path(), session.id));
                assert_eq!(offset, damaged_at);
            }
            other => panic!("expected a corrupt journal error, got {other:?}"),
        }
    }
    assert_eq!(fs::read(events_path(temp.path(), session.id)).unwrap(), bytes);
}

#[tokio::test]
async fn a_fork_copies_its_history_in_sequence() {
    let temp = tempdir().unwrap();
    let store = FileSessionStore::new(temp.path()).await.unwrap();
    let mut session = saved_session(&store).await;
    for sequence in 1..=4 {
        store.append(&durable(&session, sequence)).await.unwrap();
    }
    session.next_sequence = 5;
    store.save(&session).await.unwrap();

    let fork = fork_session(&store, session.id).await.unwrap().session;

    assert_eq!(store.events(fork.id).await.unwrap().len(), 4);
    store.append(&Event::new(fork.id, fork.next_sequence, EventKind::RunCancelled)).await.unwrap();
}

/// Appends like the agent does: log first, then snapshot for durable events.
async fn emit(store: &FileSessionStore, session: &mut Session, event: fn(&Session, u64) -> Event) {
    let event = event(session, session.next_sequence);
    store.append(&event).await.unwrap();
    session.next_sequence += 1;
    if !event.kind.is_transient() {
        store.save(session).await.unwrap();
    }
}

#[tokio::test]
async fn loading_after_a_crash_mid_stream_resumes_past_the_logged_deltas() {
    let temp = tempdir().unwrap();
    let store = FileSessionStore::new(temp.path()).await.unwrap();
    let mut session = saved_session(&store).await;
    emit(&store, &mut session, durable).await;
    emit(&store, &mut session, durable).await;
    emit(&store, &mut session, delta).await;
    emit(&store, &mut session, delta).await;
    // The process dies here: the deltas reached the log (dropping the store
    // flushes them), the snapshot still says the next sequence is 3.
    drop(store);

    let reopened = FileSessionStore::new(temp.path()).await.unwrap();
    let mut resumed = reopened.load(session.id).await.unwrap();

    assert_eq!(resumed.next_sequence, 5);
    resumed.next_sequence = 3;
    assert_eq!(resumed, {
        let mut snapshot = session.clone();
        snapshot.next_sequence = 3;
        snapshot
    });
    reopened.append(&durable(&session, 5)).await.unwrap();
}

#[tokio::test]
async fn loading_a_running_session_counts_deltas_that_are_still_buffered() {
    let temp = tempdir().unwrap();
    let store = FileSessionStore::with_options(temp.path(), never_flush()).await.unwrap();
    let mut session = saved_session(&store).await;
    emit(&store, &mut session, durable).await;
    emit(&store, &mut session, delta).await;

    assert_eq!(store.load(session.id).await.unwrap(), session);
}

#[tokio::test]
async fn loading_does_not_skip_a_durable_event_the_snapshot_never_saw() {
    let temp = tempdir().unwrap();
    let store = FileSessionStore::new(temp.path()).await.unwrap();
    let mut session = saved_session(&store).await;
    emit(&store, &mut session, durable).await;
    // A crash between appending event 2 and saving the snapshot.
    store.append(&delta(&session, 2)).await.unwrap();
    store.append(&durable(&session, 3)).await.unwrap();
    drop(store);

    let reopened = FileSessionStore::new(temp.path()).await.unwrap();
    let stale = reopened.load(session.id).await.unwrap();

    assert_eq!(stale, session);
    assert_eq!(stale.next_sequence, 2);
    // Appending from the stale snapshot is refused rather than forking history.
    assert_eq!(conflict(reopened.append(&durable(&session, 2)).await), (4, 2));
}

#[tokio::test]
async fn loading_ignores_a_log_that_is_behind_or_missing() {
    let temp = tempdir().unwrap();
    let store = FileSessionStore::new(temp.path()).await.unwrap();
    let mut session = saved_session(&store).await;
    session.next_sequence = 9;
    store.save(&session).await.unwrap();
    assert_eq!(store.load(session.id).await.unwrap(), session);

    store.append(&durable(&session, 1)).await.unwrap();
    assert_eq!(store.load(session.id).await.unwrap(), session);
}
