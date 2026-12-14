//! A crash can leave a partial record at the end of `events.jsonl`. Reads
//! tolerate and report it; the next append replaces it.

mod support;

use std::fs;

use harness_runtime::{FileSessionStore, JournalIssue, SessionStore, StoreError};
use support::{delta, durable, events_path, lines, saved_session};
use tempfile::tempdir;

#[tokio::test]
async fn every_truncation_of_the_last_record_is_read_reported_and_repaired() {
    let temp = tempdir().unwrap();
    let store = FileSessionStore::new(temp.path()).await.unwrap();
    let session = saved_session(&store).await;
    let events = [durable(&session, 1), delta(&session, 2), durable(&session, 3)];
    for event in &events {
        store.append(event).await.unwrap();
    }
    drop(store);
    let path = events_path(temp.path(), session.id);
    let complete = lines(&events);
    let intact = lines(&events[..2]);
    assert_eq!(fs::read(&path).unwrap(), complete);

    // Every length from "the last record is missing" to "only its newline is".
    for len in intact.len()..complete.len() {
        fs::write(&path, &complete[..len]).unwrap();
        let store = FileSessionStore::new(temp.path()).await.unwrap();

        assert_eq!(store.events(session.id).await.unwrap(), events[..2], "truncated at {len}");
        let journal = store.journal(session.id).await.unwrap();
        assert_eq!(journal.events, events[..2], "truncated at {len}");
        assert_eq!(journal.valid_prefix_len, intact.len(), "truncated at {len}");
        let expected_issue = (len > intact.len())
            .then_some(JournalIssue::TruncatedFinalLine { line: 3, offset: intact.len() });
        assert_eq!(journal.recovery, expected_issue, "truncated at {len}");
        // Reading repairs nothing.
        assert_eq!(fs::read(&path).unwrap(), complete[..len], "truncated at {len}");

        // The interrupted event was never acknowledged, so its sequence is free.
        let replacement = durable(&session, 3);
        store.append(&replacement).await.unwrap();

        let mut expected = events[..2].to_vec();
        expected.push(replacement);
        assert_eq!(fs::read(&path).unwrap(), lines(&expected), "truncated at {len}");
        assert_eq!(store.events(session.id).await.unwrap(), expected, "truncated at {len}");
        assert!(store.journal(session.id).await.unwrap().is_complete(), "truncated at {len}");
    }
}

#[tokio::test]
async fn a_torn_first_record_reads_as_an_empty_log() {
    let temp = tempdir().unwrap();
    let store = FileSessionStore::new(temp.path()).await.unwrap();
    let session = saved_session(&store).await;
    let path = events_path(temp.path(), session.id);
    fs::write(&path, b"{\"id\":\"").unwrap();

    assert!(store.events(session.id).await.unwrap().is_empty());
    assert_eq!(
        store.journal(session.id).await.unwrap().recovery,
        Some(JournalIssue::TruncatedFinalLine { line: 1, offset: 0 })
    );

    let first = delta(&session, 1);
    store.append(&first).await.unwrap();
    assert_eq!(store.events(session.id).await.unwrap(), vec![first.clone()]);
    assert_eq!(fs::read(&path).unwrap(), lines(&[first]));
}

#[tokio::test]
async fn a_delta_appended_after_a_torn_record_does_not_join_it() {
    let temp = tempdir().unwrap();
    let store = FileSessionStore::new(temp.path()).await.unwrap();
    let session = saved_session(&store).await;
    let first = durable(&session, 1);
    let path = events_path(temp.path(), session.id);
    let mut bytes = lines(std::slice::from_ref(&first));
    bytes.extend(b"{\"id\":\"partial");
    fs::write(&path, &bytes).unwrap();

    let second = delta(&session, 2);
    store.append(&second).await.unwrap();
    store.flush().await.unwrap();

    assert_eq!(fs::read(&path).unwrap(), lines(&[first, second]));
}

#[tokio::test]
async fn damage_before_the_final_record_fails_events_and_is_located_by_journal() {
    let temp = tempdir().unwrap();
    let store = FileSessionStore::new(temp.path()).await.unwrap();
    let session = saved_session(&store).await;
    let first = durable(&session, 1);
    let mut bytes = lines(std::slice::from_ref(&first));
    let damaged_at = bytes.len();
    bytes.extend(b"\x00\x00\x00\n");
    bytes.extend(lines(&[durable(&session, 2)]));
    fs::write(events_path(temp.path(), session.id), &bytes).unwrap();

    assert!(matches!(
        store.events(session.id).await,
        Err(StoreError::CorruptJournal {
            issue: JournalIssue::InvalidJson { line: 2, offset, .. },
            ..
        }) if offset == damaged_at
    ));
    let journal = store.journal(session.id).await.unwrap();
    assert_eq!(journal.events, vec![first]);
    assert_eq!(journal.valid_prefix_len, damaged_at);
    assert!(matches!(journal.recovery, Some(JournalIssue::InvalidJson { line: 2, .. })));
}

#[tokio::test]
async fn journal_reports_sequence_damage_that_events_passes_through() {
    let temp = tempdir().unwrap();
    let store = FileSessionStore::new(temp.path()).await.unwrap();
    let session = saved_session(&store).await;
    // Written by a version of the store that did not check sequences.
    let legacy = [durable(&session, 1), durable(&session, 2), durable(&session, 2)];
    fs::write(events_path(temp.path(), session.id), lines(&legacy)).unwrap();

    assert_eq!(store.events(session.id).await.unwrap(), legacy);
    let journal = store.journal(session.id).await.unwrap();
    assert_eq!(journal.events, legacy[..2]);
    assert!(matches!(
        journal.recovery,
        Some(JournalIssue::SequenceMismatch { line: 3, expected: 3, actual: 2, .. })
    ));
}

#[tokio::test]
async fn journal_of_a_session_without_a_log_is_empty_and_of_no_session_is_not_found() {
    let temp = tempdir().unwrap();
    let store = FileSessionStore::new(temp.path()).await.unwrap();
    let session = saved_session(&store).await;

    let journal = store.journal(session.id).await.unwrap();
    assert!(journal.is_complete() && journal.events.is_empty());
    assert!(matches!(
        store.journal(harness_core::SessionId::new()).await,
        Err(StoreError::NotFound(_))
    ));
}
