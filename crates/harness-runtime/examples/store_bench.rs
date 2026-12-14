//! Timing benchmark for the file session store.
//!
//! Run with `cargo run --release -p harness-runtime --example store_bench`.
//!
//! Each section compares the store against a faithful copy of the previous
//! implementation (`legacy`), so the before/after numbers come from one run on
//! one machine. Pass a number to change the repetition count of the
//! snapshot section (default 50).

use std::{
    path::Path,
    time::{Duration, Instant},
};

use harness_core::{Event, EventKind, Message, MessageId, Session};
use harness_runtime::{FileSessionStore, SessionStore};

const DELTAS: u64 = 10_000;
const TRANSCRIPT_MESSAGES: usize = 2_000;
const LISTED_SESSIONS: usize = 1_000;

/// The store as it was before append handles, buffering, and compact snapshots.
mod legacy {
    use std::path::Path;

    use harness_core::{Event, Session};
    use harness_runtime::SessionSummary;
    use tokio::{fs, io::AsyncWriteExt};

    pub async fn append(directory: &Path, event: &Event) {
        assert!(directory.exists());
        let mut line = serde_json::to_vec(event).unwrap();
        line.push(b'\n');
        let mut file = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(directory.join("events.jsonl"))
            .await
            .unwrap();
        file.write_all(&line).await.unwrap();
        if !event.kind.is_transient() {
            file.sync_data().await.unwrap();
        }
    }

    pub async fn save(directory: &Path, session: &Session) {
        fs::create_dir_all(directory).await.unwrap();
        let temporary = directory.join("session.json.tmp");
        let mut bytes = serde_json::to_vec_pretty(session).unwrap();
        bytes.push(b'\n');
        let mut file = fs::File::create(&temporary).await.unwrap();
        file.write_all(&bytes).await.unwrap();
        file.sync_all().await.unwrap();
        drop(file);
        fs::rename(&temporary, directory.join("session.json")).await.unwrap();
    }

    pub async fn list(root: &Path) -> Vec<SessionSummary> {
        let mut directories = fs::read_dir(root).await.unwrap();
        let mut sessions = Vec::new();
        while let Some(entry) = directories.next_entry().await.unwrap() {
            if let Ok(bytes) = fs::read(entry.path().join("session.json")).await {
                let session: Session = serde_json::from_slice(&bytes).unwrap();
                sessions.push(SessionSummary::from(&session));
            }
        }
        sessions
    }
}

fn delta(session: &Session, sequence: u64, message_id: MessageId) -> Event {
    Event::new(session.id, sequence, EventKind::TextDelta { message_id, delta: "token ".into() })
}

fn transcript(messages: usize) -> Session {
    let mut session = Session::new("/workspace/project".into(), "mock");
    for index in 0..messages {
        let text = format!("message {index}: {}", "lorem ipsum dolor sit amet ".repeat(12));
        if index % 2 == 0 {
            session.push(Message::user(text));
        } else {
            session.push(Message::assistant(text));
        }
    }
    session
}

fn per_op(total: Duration, operations: u64) -> String {
    format!("{total:>10.2?} total, {:>9.2?}/op", total / u32::try_from(operations).unwrap())
}

async fn bench_deltas(root: &Path) {
    println!("append: {DELTAS} stream deltas, then one durable event");

    let session = Session::new("/workspace".into(), "mock");
    let directory = root.join("legacy-deltas");
    legacy::save(&directory, &session).await;
    let message_id = MessageId::new();
    let started = Instant::now();
    for sequence in 1..=DELTAS {
        legacy::append(&directory, &delta(&session, sequence, message_id)).await;
    }
    legacy::append(&directory, &Event::new(session.id, DELTAS + 1, EventKind::RunCancelled)).await;
    println!("  before (open per event)   {}", per_op(started.elapsed(), DELTAS + 1));

    let store = FileSessionStore::new(root.join("store-deltas")).await.unwrap();
    let session = Session::new("/workspace".into(), "mock");
    store.save(&session).await.unwrap();
    let started = Instant::now();
    for sequence in 1..=DELTAS {
        store.append(&delta(&session, sequence, message_id)).await.unwrap();
    }
    store.append(&Event::new(session.id, DELTAS + 1, EventKind::RunCancelled)).await.unwrap();
    println!("  after  (FileSessionStore) {}", per_op(started.elapsed(), DELTAS + 1));
    assert_eq!(store.events(session.id).await.unwrap().len() as u64, DELTAS + 1);
}

async fn bench_snapshot(root: &Path, repetitions: u64) {
    let session = transcript(TRANSCRIPT_MESSAGES);
    println!("save: {TRANSCRIPT_MESSAGES}-message snapshot, {repetitions} rewrites");

    let directory = root.join("legacy-snapshot");
    let started = Instant::now();
    for _ in 0..repetitions {
        legacy::save(&directory, &session).await;
    }
    let before = started.elapsed();
    let before_len = std::fs::metadata(directory.join("session.json")).unwrap().len();
    println!("  before (pretty JSON)      {}, {before_len} bytes", per_op(before, repetitions));

    let store_root = root.join("store-snapshot");
    let store = FileSessionStore::new(&store_root).await.unwrap();
    let started = Instant::now();
    for _ in 0..repetitions {
        store.save(&session).await.unwrap();
    }
    let after = started.elapsed();
    let after_len = std::fs::metadata(
        store_root.join(session.id.into_uuid().simple().to_string()).join("session.json"),
    )
    .unwrap()
    .len();
    println!("  after  (FileSessionStore) {}, {after_len} bytes", per_op(after, repetitions));

    // The floor: the same save for a session with no transcript at all.
    let empty = Session::new("/workspace/project".into(), "mock");
    let started = Instant::now();
    for _ in 0..repetitions {
        store.save(&empty).await.unwrap();
    }
    println!("  empty session, for scale  {}", per_op(started.elapsed(), repetitions));

    let started = Instant::now();
    for _ in 0..repetitions {
        std::hint::black_box(serde_json::to_vec_pretty(&session).unwrap());
    }
    let pretty = started.elapsed();
    let started = Instant::now();
    for _ in 0..repetitions {
        std::hint::black_box(serde_json::to_vec(&session).unwrap());
    }
    let compact = started.elapsed();
    println!(
        "  serialization only: pretty {:.2?}/op, compact {:.2?}/op",
        pretty / u32::try_from(repetitions).unwrap(),
        compact / u32::try_from(repetitions).unwrap()
    );
}

async fn bench_list(root: &Path) {
    println!("list: {LISTED_SESSIONS} sessions with 200-message transcripts");
    let store_root = root.join("store-list");
    let store = FileSessionStore::new(&store_root).await.unwrap();
    let mut session = transcript(200);
    for _ in 0..LISTED_SESSIONS {
        session.id = harness_core::SessionId::new();
        store.save(&session).await.unwrap();
    }

    // Each side runs three times; the first run also warms the file cache.
    for _ in 0..3 {
        let started = Instant::now();
        let listed = legacy::list(&store_root).await;
        println!("  before (parse snapshots)  {:>10.2?}", started.elapsed());
        assert_eq!(listed.len(), LISTED_SESSIONS);
    }
    for _ in 0..3 {
        let started = Instant::now();
        let listed = store.list().await.unwrap();
        println!("  after  (FileSessionStore) {:>10.2?}", started.elapsed());
        assert_eq!(listed.len(), LISTED_SESSIONS);
    }
}

#[tokio::main]
async fn main() {
    let repetitions = std::env::args().nth(1).and_then(|value| value.parse().ok()).unwrap_or(50);
    let temp = tempfile::tempdir().unwrap();
    bench_deltas(temp.path()).await;
    bench_snapshot(temp.path(), repetitions).await;
    bench_list(temp.path()).await;
}
