//! The snapshot file: complete, atomic, compact.

mod support;

use std::fs;

use harness_core::{Message, Session};
use harness_runtime::{FileSessionStore, SessionStore, StoreError};
use support::{session_dir, snapshot_path};
use tempfile::tempdir;

fn transcript(messages: usize) -> Session {
    let mut session = Session::new("/workspace".into(), "mock");
    for index in 0..messages {
        session.push(Message::user(format!("message {index}\nwith a second line")));
    }
    session
}

#[tokio::test]
async fn the_snapshot_is_one_line_of_json_holding_the_whole_session() {
    let temp = tempdir().unwrap();
    let store = FileSessionStore::new(temp.path()).await.unwrap();
    let session = transcript(50);

    store.save(&session).await.unwrap();

    let bytes = fs::read(snapshot_path(temp.path(), session.id)).unwrap();
    assert_eq!(bytes.iter().filter(|byte| **byte == b'\n').count(), 1);
    assert_eq!(bytes.last(), Some(&b'\n'));
    assert_eq!(serde_json::from_slice::<Session>(&bytes).unwrap(), session);
    assert!(bytes.len() < serde_json::to_vec_pretty(&session).unwrap().len());
    assert_eq!(store.load(session.id).await.unwrap(), session);
}

#[tokio::test]
async fn pretty_printed_snapshots_from_earlier_versions_still_load() {
    let temp = tempdir().unwrap();
    let store = FileSessionStore::new(temp.path()).await.unwrap();
    let session = transcript(3);
    store.save(&session).await.unwrap();
    let mut pretty = serde_json::to_vec_pretty(&session).unwrap();
    pretty.push(b'\n');
    fs::write(snapshot_path(temp.path(), session.id), pretty).unwrap();

    assert_eq!(store.load(session.id).await.unwrap(), session);
    assert_eq!(store.list().await.unwrap()[0].message_count, 3);
}

#[tokio::test]
async fn every_save_replaces_the_snapshot_completely_and_leaves_no_temporary_file() {
    let temp = tempdir().unwrap();
    let store = FileSessionStore::new(temp.path()).await.unwrap();
    let mut session = transcript(40);
    store.save(&session).await.unwrap();

    // A shorter snapshot must not keep a tail of the longer one.
    session.messages.truncate(1);
    store.save(&session).await.unwrap();

    assert_eq!(store.load(session.id).await.unwrap(), session);
    let mut names: Vec<String> = fs::read_dir(session_dir(temp.path(), session.id))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    assert_eq!(names, ["session.json", "summary.json"]);
}

#[tokio::test]
async fn concurrent_saves_of_one_session_leave_one_complete_snapshot() {
    let temp = tempdir().unwrap();
    let store = FileSessionStore::new(temp.path()).await.unwrap();
    let base = transcript(1);
    let mut saves = Vec::new();
    for messages in 1..=12 {
        let store = store.clone();
        let mut session = base.clone();
        for index in 1..messages {
            session.push(Message::assistant(format!("reply {index} {}", "x".repeat(2_000))));
        }
        saves.push(tokio::spawn(async move { store.save(&session).await.map(|()| session) }));
    }
    let mut candidates = Vec::new();
    for save in saves {
        candidates.push(save.await.unwrap().unwrap());
    }

    let loaded = store.load(base.id).await.unwrap();

    assert!(candidates.contains(&loaded), "the snapshot is one of the saved versions, whole");
    // Whichever summary was written last, the listing agrees with the snapshot.
    let listed = store.list().await.unwrap();
    assert_eq!(listed[0].message_count, loaded.messages.len());
}

#[tokio::test]
async fn a_damaged_snapshot_is_a_serialization_error_not_a_missing_session() {
    let temp = tempdir().unwrap();
    let store = FileSessionStore::new(temp.path()).await.unwrap();
    let session = transcript(1);
    store.save(&session).await.unwrap();
    fs::write(snapshot_path(temp.path(), session.id), b"{\"id\":").unwrap();

    assert!(matches!(store.load(session.id).await, Err(StoreError::Serialization(_))));
}
