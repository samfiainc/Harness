use harness_core::{EventId, Session, SessionId};

use crate::{SessionStore, StoreError};

/// A forked session snapshot and its source lineage.
///
/// The current session and event schemas do not have general-purpose metadata fields. Returning
/// the source ID here records lineage without changing otherwise immutable event payloads.
#[derive(Clone, Debug, PartialEq)]
pub struct ForkedSession {
    pub session: Session,
    pub source_session_id: SessionId,
}

/// Copies a session snapshot and its complete event history under fresh IDs.
///
/// Event sequences, timestamps, run IDs, and payloads are preserved exactly. Only the session ID
/// and event IDs change. The source snapshot and event log are never modified.
///
/// Stores do not currently expose transactions. If copying fails after the destination snapshot is
/// created, the partially copied destination may remain and the error is returned to the caller.
pub async fn fork_session<S>(
    store: &S,
    source_session_id: SessionId,
) -> Result<ForkedSession, StoreError>
where
    S: SessionStore + ?Sized,
{
    let source = store.load(source_session_id).await?;
    let events = store.events(source_session_id).await?;
    let fork_id = SessionId::new();
    let mut fork = source.clone();
    fork.id = fork_id;

    // Create the destination before appending so stores that require an existing session accept
    // the copied events. Its next_sequence already accounts for the complete source history.
    store.save(&fork).await?;
    for event in events {
        let mut copied = event;
        copied.id = EventId::new();
        copied.session_id = fork_id;
        store.append(&copied).await?;
    }

    Ok(ForkedSession { session: fork, source_session_id })
}

#[cfg(test)]
mod tests {
    use harness_core::{Event, EventKind, Message, RunId, SessionStatus};

    use tempfile::tempdir;

    use super::*;
    use crate::{FileSessionStore, MemoryStore};

    #[tokio::test]
    async fn copies_snapshots_and_events_without_rewriting_history() {
        let store = MemoryStore::new();
        let mut source = Session::new("/workspace".into(), "mock");
        source.status = SessionStatus::Failed;
        source.push(Message::user("inspect the original"));
        store.save(&source).await.unwrap();

        let run_id = RunId::new();
        let events = vec![
            Event::new(
                source.id,
                source.next_sequence,
                EventKind::SessionCreated {
                    title: source.title.clone(),
                    workspace: source.workspace.clone(),
                    model: source.model.clone(),
                },
            ),
            Event::new(
                source.id,
                source.next_sequence + 1,
                EventKind::RunStarted { model: source.model.clone() },
            )
            .in_run(run_id),
            Event::new(
                source.id,
                source.next_sequence + 2,
                EventKind::Message(Message::assistant("original response")),
            )
            .in_run(run_id),
        ];
        for event in &events {
            store.append(event).await.unwrap();
        }
        source.next_sequence += events.len() as u64;
        store.save(&source).await.unwrap();

        let forked = fork_session(&store, source.id).await.unwrap();

        assert_eq!(forked.source_session_id, source.id);
        assert_ne!(forked.session.id, source.id);
        let mut expected_snapshot = source.clone();
        expected_snapshot.id = forked.session.id;
        assert_eq!(forked.session, expected_snapshot);
        assert_eq!(store.load(source.id).await.unwrap(), source);

        let copied = store.events(forked.session.id).await.unwrap();
        assert_eq!(copied.len(), events.len());
        for (original, copy) in events.iter().zip(&copied) {
            assert_ne!(copy.id, original.id);
            assert_eq!(copy.session_id, forked.session.id);
            let mut expected_event = original.clone();
            expected_event.id = copy.id;
            expected_event.session_id = forked.session.id;
            assert_eq!(copy, &expected_event);
        }
        assert_eq!(store.events(source.id).await.unwrap(), events);
        assert_eq!(store.list().await.unwrap().len(), 2);
    }

    #[tokio::test]
    async fn file_backed_fork_survives_reopening() {
        let temp = tempdir().unwrap();
        let store = FileSessionStore::new(temp.path()).await.unwrap();
        let mut source = Session::new("/workspace".into(), "mock");
        store.save(&source).await.unwrap();
        let event = Event::new(
            source.id,
            source.next_sequence,
            EventKind::Checkpoint { label: "before fork".into() },
        );
        store.append(&event).await.unwrap();
        source.next_sequence += 1;
        store.save(&source).await.unwrap();

        let forked = fork_session(&store, source.id).await.unwrap();
        let fork_id = forked.session.id;
        drop(store);

        let reopened = FileSessionStore::new(temp.path()).await.unwrap();
        assert_eq!(reopened.load(source.id).await.unwrap(), source);
        assert_eq!(reopened.load(fork_id).await.unwrap(), forked.session);
        assert_eq!(reopened.events(source.id).await.unwrap(), vec![event.clone()]);
        let copied = reopened.events(fork_id).await.unwrap();
        assert_eq!(copied.len(), 1);
        assert_ne!(copied[0].id, event.id);
        assert_eq!(copied[0].session_id, fork_id);
        assert_eq!(copied[0].sequence, event.sequence);
        assert_eq!(copied[0].timestamp, event.timestamp);
        assert_eq!(copied[0].kind, event.kind);
    }

    #[tokio::test]
    async fn missing_source_does_not_create_a_fork() {
        let store = MemoryStore::new();
        let source_id = SessionId::new();

        assert!(matches!(
            fork_session(&store, source_id).await,
            Err(StoreError::NotFound(id)) if id == source_id
        ));
        assert!(store.list().await.unwrap().is_empty());
    }
}
