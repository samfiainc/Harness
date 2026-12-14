//! Listing sessions reads the per-session summaries, not the transcripts.

mod support;

use std::{collections::BTreeMap, fs, path::Path};

use harness_core::{Message, Session, SessionId, SessionStatus};
use harness_runtime::{FileSessionStore, SessionStore};
use support::{saved_session, session_dir, snapshot_path};
use tempfile::tempdir;

fn summary_path(root: &Path, id: SessionId) -> std::path::PathBuf {
    session_dir(root, id).join("summary.json")
}

/// Overwrites a file with bytes that are not JSON while keeping the size and
/// modification time a summary recorded for it.
fn garble_in_place(path: &Path) {
    let metadata = fs::metadata(path).unwrap();
    let garbage = vec![b'#'; usize::try_from(metadata.len()).unwrap()];
    fs::write(path, garbage).unwrap();
    fs::File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(metadata.modified().unwrap())
        .unwrap();
}

#[tokio::test]
async fn listing_a_thousand_sessions_never_reads_a_transcript() {
    let temp = tempdir().unwrap();
    let store = FileSessionStore::new(temp.path()).await.unwrap();
    let mut expected = BTreeMap::new();
    for index in 0..1_000_usize {
        let mut session = Session::new(format!("/workspace/project-{}", index % 7).into(), "mock");
        session.title = format!("session {index}");
        for turn in 0..(index % 5) {
            session.push(Message::user(format!("turn {turn}: {}", "transcript ".repeat(40))));
        }
        if index % 11 == 0 {
            session.status = SessionStatus::Failed;
            session.parent_id = Some(SessionId::new());
        }
        store.save(&session).await.unwrap();
        expected.insert(session.id, session);
    }
    // Any attempt to parse a snapshot now fails, and on Unix so does any
    // attempt to open one.
    for id in expected.keys() {
        let snapshot = snapshot_path(temp.path(), *id);
        garble_in_place(&snapshot);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&snapshot, fs::Permissions::from_mode(0o000)).unwrap();
        }
    }

    let listed = store.list().await.unwrap();

    assert_eq!(listed.len(), 1_000);
    for summary in &listed {
        let session = &expected[&summary.id];
        assert_eq!(summary.title, session.title);
        assert_eq!(summary.status, session.status);
        assert_eq!(summary.updated_at, session.updated_at);
        assert_eq!(summary.message_count, session.messages.len());
        assert_eq!(summary.parent_id, session.parent_id);
        assert_eq!(summary.workspace, session.workspace);
    }
    assert!(listed.windows(2).all(|pair| pair[0].updated_at >= pair[1].updated_at));
    // The workspace is enough to pick one project's sessions.
    let in_project =
        listed.iter().filter(|summary| summary.workspace == Path::new("/workspace/project-3"));
    assert_eq!(
        in_project.count(),
        expected.values().filter(|s| s.workspace.ends_with("project-3")).count()
    );
}

#[tokio::test]
async fn every_save_refreshes_the_summary() {
    let temp = tempdir().unwrap();
    let store = FileSessionStore::new(temp.path()).await.unwrap();
    let mut session = saved_session(&store).await;
    assert_eq!(store.list().await.unwrap()[0].message_count, 0);

    session.title = "renamed".into();
    session.status = SessionStatus::Running;
    session.push(Message::user("hello"));
    store.save(&session).await.unwrap();
    garble_in_place(&snapshot_path(temp.path(), session.id));

    let listed = store.list().await.unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].title, "renamed");
    assert_eq!(listed[0].status, SessionStatus::Running);
    assert_eq!(listed[0].message_count, 1);
}

#[tokio::test]
async fn the_summary_file_holds_only_listing_fields() {
    let temp = tempdir().unwrap();
    let store = FileSessionStore::new(temp.path()).await.unwrap();
    let mut session = Session::new("/workspace".into(), "mock");
    session.push(Message::user("hello"));
    session.push(Message::assistant("a secret that must stay in the transcript"));
    store.save(&session).await.unwrap();

    let bytes = fs::read(summary_path(temp.path(), session.id)).unwrap();
    let summary: serde_json::Value = serde_json::from_slice(&bytes).unwrap();

    let mut fields: Vec<&str> = summary.as_object().unwrap().keys().map(String::as_str).collect();
    fields.sort_unstable();
    assert_eq!(
        fields,
        [
            "id",
            "message_count",
            "snapshot",
            "status",
            "title",
            "updated_at",
            "version",
            "workspace"
        ]
    );
    assert!(!String::from_utf8(bytes).unwrap().contains("secret"));
    assert_eq!(summary["workspace"], "/workspace");
    assert_eq!(summary["message_count"], 2);
}

#[tokio::test]
async fn sessions_saved_before_summaries_existed_are_listed_and_indexed() {
    let temp = tempdir().unwrap();
    let store = FileSessionStore::new(temp.path()).await.unwrap();
    let session = saved_session(&store).await;
    let summary = summary_path(temp.path(), session.id);
    fs::remove_file(&summary).unwrap();

    let listed = store.list().await.unwrap();

    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].id, session.id);
    assert_eq!(listed[0].workspace, session.workspace);
    assert!(summary.exists(), "the first listing writes the missing summary");
    // From now on the snapshot is not needed.
    garble_in_place(&snapshot_path(temp.path(), session.id));
    assert_eq!(store.list().await.unwrap().len(), 1);
}

#[tokio::test]
async fn a_snapshot_changed_behind_the_summarys_back_is_listed_correctly() {
    let temp = tempdir().unwrap();
    let store = FileSessionStore::new(temp.path()).await.unwrap();
    let mut session = saved_session(&store).await;
    // What a crash between the snapshot rename and the summary write leaves,
    // or a snapshot restored from a backup.
    session.title = "written without a summary".into();
    fs::write(snapshot_path(temp.path(), session.id), serde_json::to_vec(&session).unwrap())
        .unwrap();

    assert_eq!(store.list().await.unwrap()[0].title, "written without a summary");
    assert_eq!(store.load(session.id).await.unwrap(), session);
}
