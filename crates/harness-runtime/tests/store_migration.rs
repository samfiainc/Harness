//! Sessions as the current store writes them, checked in as fixtures, must
//! keep loading and must survive schema migration unchanged.
//!
//! The fixtures under `tests/fixtures/storage-current/` are exactly what
//! [`FileSessionStore`] writes for the session built here. When the format
//! changes on purpose, regenerate them with
//! `UPDATE_STORAGE_FIXTURES=1 cargo test -p harness-runtime --test store_migration`
//! and keep the old files as a new fixture directory if old sessions must
//! still be readable.

mod support;

use std::{
    fs,
    path::{Path, PathBuf},
    time::Duration,
};

use chrono::{DateTime, Utc};
use harness_core::{
    Event, EventId, EventKind, FinishReason, Message, MessageId, Role, RunId, Session, SessionId,
    SessionStatus, ToolCall, ToolCallId, ToolResult, Usage,
};
use harness_runtime::{
    COMPACTION_METADATA_KEY, CURRENT_SCHEMA_VERSION, FileSessionStore, LEGACY_SCHEMA_VERSION,
    SessionStore, context_view, detect_schema_version, is_compaction_marker, migrate_events_file,
    migrate_session_file, replay,
};
use serde_json::{Value, json};
use support::{events_path, session_dir, snapshot_path};
use tempfile::tempdir;

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/storage-current").join(name)
}

fn uuid(last: u32) -> uuid::Uuid {
    format!("00000000-0000-4000-8000-{last:012x}").parse().unwrap()
}

fn at(second: u32) -> DateTime<Utc> {
    format!("2026-12-01T09:30:{second:02}.250Z").parse().unwrap()
}

fn message(id: u32, role: Role, text: &str) -> Message {
    let mut message = Message::new(role, text);
    message.id = MessageId::from(uuid(id));
    message.created_at = at(id);
    message
}

/// A sub-agent session that used a tool behind an approval and was compacted.
fn current_session() -> (Session, Vec<Event>) {
    let call = ToolCall {
        id: ToolCallId::from("call_fixture_1"),
        name: "bash".into(),
        arguments: json!({ "command": "cargo test", "timeout_ms": 120_000 }),
    };
    let user = message(1, Role::User, "Run the tests and summarise the failures");
    let assistant =
        message(2, Role::Assistant, "Running them now.").with_tool_calls(vec![call.clone()]);
    let mut tool = Message::tool(call.id.clone(), "bash", "2 passed; 1 failed");
    tool.id = MessageId::from(uuid(3));
    tool.created_at = at(3);
    let reply = message(4, Role::Assistant, "One test fails: parser::rejects_empty_input.");
    let mut marker = message(5, Role::User, "Summary of the conversation so far: tests were run.");
    marker.metadata = json!({ COMPACTION_METADATA_KEY: { "kept_from": reply.id } });

    let id = SessionId::from(uuid(0xa));
    let runs = [RunId::from(uuid(0xb)), RunId::from(uuid(0xd))];
    let usage = Usage {
        input_tokens: 1_200,
        output_tokens: 340,
        cache_read_tokens: 800,
        cache_write_tokens: 64,
    };
    let result = ToolResult {
        call_id: call.id.clone(),
        output: "2 passed; 1 failed".into(),
        structured: json!({ "exit_code": 101 }),
        is_error: true,
        duration: Duration::from_millis(1_532),
        truncated: false,
    };
    let kinds = vec![
        EventKind::SessionCreated {
            title: "New session".into(),
            workspace: "/workspace/project".into(),
            model: "mock".into(),
        },
        EventKind::RunStarted { model: "mock-large".into() },
        EventKind::Message(user.clone()),
        EventKind::ReasoningDelta { message_id: assistant.id, delta: "The user wants".into() },
        EventKind::TextDelta { message_id: assistant.id, delta: "Running them".into() },
        EventKind::TextDelta { message_id: assistant.id, delta: " now.".into() },
        EventKind::Message(assistant.clone()),
        EventKind::ApprovalRequested {
            call_id: call.id.clone(),
            reason: "bash: cargo test is not covered by an allow rule".into(),
        },
        EventKind::ApprovalResolved { call_id: call.id.clone(), approved: true },
        EventKind::ToolCallStarted(call),
        EventKind::ToolCallFinished(result),
        EventKind::Message(tool.clone()),
        EventKind::Message(reply.clone()),
        EventKind::Warning { message: "context is 91% full; compacting".into() },
        EventKind::Message(marker.clone()),
        EventKind::Checkpoint { label: "after compaction".into() },
        EventKind::Error { message: "provider returned 529".into(), recoverable: true },
        EventKind::RunFinished { reason: FinishReason::Completed, usage },
        // A second run that ends with the legacy cancellation event.
        EventKind::RunStarted { model: "mock-large".into() },
        EventKind::RunCancelled,
    ];
    let second_run_starts = kinds.len() as u32 - 1;
    let events: Vec<Event> = kinds
        .into_iter()
        .zip(1_u32..)
        .map(|(kind, sequence)| Event {
            id: EventId::from(uuid(0x100 + sequence)),
            session_id: id,
            sequence: u64::from(sequence),
            timestamp: at(sequence),
            // The creation event is emitted outside any run.
            run_id: (sequence > 1).then_some(runs[usize::from(sequence >= second_run_starts)]),
            kind,
        })
        .collect();

    let session = Session {
        id,
        title: "Run the tests and summarise the failures".into(),
        workspace: "/workspace/project".into(),
        model: "mock-large".into(),
        status: SessionStatus::Idle,
        created_at: at(0),
        updated_at: at(20),
        messages: vec![user, assistant, tool, reply, marker],
        usage,
        next_sequence: events.len() as u64 + 1,
        parent_id: Some(SessionId::from(uuid(0xc))),
    };
    (session, events)
}

/// Writes the session through the store and returns the store's root.
async fn write_with_store(root: &Path) {
    let (session, events) = current_session();
    let store = FileSessionStore::new(root).await.unwrap();
    store.save(&session).await.unwrap();
    for event in &events {
        store.append(event).await.unwrap();
    }
    store.flush().await.unwrap();
}

/// Copies the fixtures into a session directory under `root`.
fn install_fixtures(root: &Path) -> SessionId {
    let (session, _) = current_session();
    fs::create_dir_all(session_dir(root, session.id)).unwrap();
    fs::copy(fixture("session.json"), snapshot_path(root, session.id)).unwrap();
    fs::copy(fixture("events.jsonl"), events_path(root, session.id)).unwrap();
    session.id
}

fn records(path: &Path) -> Vec<Value> {
    fs::read_to_string(path)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

#[tokio::test]
async fn the_fixtures_are_what_the_store_writes_today() {
    let temp = tempdir().unwrap();
    write_with_store(temp.path()).await;
    let (session, _) = current_session();
    let snapshot = fs::read(snapshot_path(temp.path(), session.id)).unwrap();
    let log = fs::read(events_path(temp.path(), session.id)).unwrap();

    if std::env::var_os("UPDATE_STORAGE_FIXTURES").is_some() {
        fs::create_dir_all(fixture("")).unwrap();
        fs::write(fixture("session.json"), &snapshot).unwrap();
        fs::write(fixture("events.jsonl"), &log).unwrap();
    }

    assert_eq!(
        String::from_utf8(snapshot).unwrap(),
        fs::read_to_string(fixture("session.json")).unwrap(),
        "session.json changed shape; see this file's header"
    );
    assert_eq!(
        String::from_utf8(log).unwrap(),
        fs::read_to_string(fixture("events.jsonl")).unwrap(),
        "events.jsonl changed shape; see this file's header"
    );
}

#[tokio::test]
async fn the_store_loads_the_fixtures_without_losing_anything() {
    let temp = tempdir().unwrap();
    let id = install_fixtures(temp.path());
    let (session, events) = current_session();
    let store = FileSessionStore::new(temp.path()).await.unwrap();

    let loaded = store.load(id).await.unwrap();

    assert_eq!(loaded, session);
    assert_eq!(loaded.parent_id, session.parent_id);
    let marker = loaded.messages.last().unwrap();
    assert!(is_compaction_marker(marker));
    // The view the model sees starts at the summary and keeps the tail it names.
    let view = context_view(&loaded.messages);
    assert_eq!(
        view.iter().map(|message| message.id).collect::<Vec<_>>(),
        [marker.id, loaded.messages[3].id]
    );
    assert_eq!(store.events(id).await.unwrap(), events);
    assert!(store.journal(id).await.unwrap().is_complete());
    let listed = store.list().await.unwrap();
    assert_eq!(listed[0].parent_id, session.parent_id);
    assert_eq!(listed[0].workspace, session.workspace);
    assert_eq!(listed[0].message_count, 5);
    // Re-serializing drops and adds nothing.
    assert_eq!(
        serde_json::to_value(&loaded).unwrap(),
        serde_json::from_slice::<Value>(&fs::read(fixture("session.json")).unwrap()).unwrap()
    );
}

#[test]
fn replaying_the_fixture_log_rebuilds_the_fixture_snapshot() {
    let (session, events) = current_session();

    let replayed = replay(&events).unwrap().session;

    assert_eq!(replayed.messages, session.messages);
    assert_eq!(replayed.status, session.status);
    assert_eq!(replayed.next_sequence, session.next_sequence);
    assert_eq!(replayed.usage, session.usage);
}

#[test]
fn the_fixtures_carry_no_version_marker_and_read_as_legacy() {
    let snapshot: Value =
        serde_json::from_slice(&fs::read(fixture("session.json")).unwrap()).unwrap();
    assert_eq!(detect_schema_version(&snapshot), Ok(LEGACY_SCHEMA_VERSION));

    let events = records(&fixture("events.jsonl"));
    assert_eq!(events.len(), 20);
    for event in &events {
        assert_eq!(detect_schema_version(event), Ok(LEGACY_SCHEMA_VERSION));
    }
    // Fields that postdate the first schema are present, so the detection is
    // not being tested against an old shape by accident.
    assert!(snapshot["parent_id"].is_string());
    assert!(snapshot["messages"][4]["metadata"][COMPACTION_METADATA_KEY].is_object());
    let types: Vec<&str> =
        events.iter().filter_map(|event| event["kind"]["type"].as_str()).collect();
    assert!(types.contains(&"approval_requested") && types.contains(&"approval_resolved"));
}

#[tokio::test]
async fn migration_keeps_every_field_and_the_store_reads_the_result() {
    let temp = tempdir().unwrap();
    let id = install_fixtures(temp.path());
    let (session, events) = current_session();
    let snapshot = snapshot_path(temp.path(), id);
    let log = events_path(temp.path(), id);

    let session_report = migrate_session_file(&snapshot).unwrap();
    let events_report = migrate_events_file(&log).unwrap();

    assert_eq!(
        (session_report.previous_version, session_report.current_version),
        (LEGACY_SCHEMA_VERSION, CURRENT_SCHEMA_VERSION)
    );
    assert_eq!(session_report.records_migrated, 1);
    assert_eq!(events_report.records_migrated, events.len());
    // Byte-for-byte backups of what the store wrote.
    assert_eq!(
        fs::read(session_report.backup_path.unwrap()).unwrap(),
        fs::read(fixture("session.json")).unwrap()
    );
    assert_eq!(
        fs::read(events_report.backup_path.unwrap()).unwrap(),
        fs::read(fixture("events.jsonl")).unwrap()
    );

    // The migrated records are the originals plus the version marker.
    let mut expected: Value =
        serde_json::from_slice(&fs::read(fixture("session.json")).unwrap()).unwrap();
    expected["schema_version"] = CURRENT_SCHEMA_VERSION.into();
    let migrated: Value = serde_json::from_slice(&fs::read(&snapshot).unwrap()).unwrap();
    assert_eq!(migrated, expected);
    assert_eq!(detect_schema_version(&migrated), Ok(CURRENT_SCHEMA_VERSION));
    for (migrated, original) in records(&log).into_iter().zip(records(&fixture("events.jsonl"))) {
        let mut expected = original;
        expected["schema_version"] = CURRENT_SCHEMA_VERSION.into();
        assert_eq!(migrated, expected);
    }

    // Migrating again changes nothing.
    assert!(!migrate_session_file(&snapshot).unwrap().is_migrated());
    assert!(!migrate_events_file(&log).unwrap().is_migrated());

    // The store reads migrated files and carries on from them.
    let store = FileSessionStore::new(temp.path()).await.unwrap();
    assert_eq!(store.load(id).await.unwrap(), session);
    assert_eq!(store.events(id).await.unwrap(), events);
    assert_eq!(store.list().await.unwrap()[0].parent_id, session.parent_id);
    let next = Event::new(id, session.next_sequence, EventKind::RunCancelled);
    store.append(&next).await.unwrap();
    assert_eq!(store.events(id).await.unwrap().last(), Some(&next));
}

#[tokio::test]
async fn migration_ignores_the_files_it_does_not_own() {
    let temp = tempdir().unwrap();
    write_with_store(temp.path()).await;
    let (session, _) = current_session();
    let directory = session_dir(temp.path(), session.id);
    let summary = fs::read(directory.join("summary.json")).unwrap();

    migrate_session_file(directory.join("session.json")).unwrap();
    migrate_events_file(directory.join("events.jsonl")).unwrap();

    // The summary now describes a snapshot that was replaced; listing notices.
    assert_eq!(fs::read(directory.join("summary.json")).unwrap(), summary);
    let store = FileSessionStore::new(temp.path()).await.unwrap();
    let listed = store.list().await.unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].title, session.title);
}
