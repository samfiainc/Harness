use std::path::{Path, PathBuf};

use async_trait::async_trait;
use harness_core::{Event, Session, SessionId};
use tokio::{fs, io::AsyncWriteExt};

use crate::{SessionStore, SessionSummary, StoreError};

#[derive(Clone, Debug)]
pub struct FileSessionStore {
    root: PathBuf,
}

impl FileSessionStore {
    pub async fn new(root: impl Into<PathBuf>) -> Result<Self, StoreError> {
        let root = root.into();
        fs::create_dir_all(&root).await.map_err(|error| StoreError::io(&root, error))?;
        Ok(Self { root })
    }

    fn session_dir(&self, id: SessionId) -> PathBuf {
        self.root.join(id.into_uuid().simple().to_string())
    }

    fn snapshot_path(&self, id: SessionId) -> PathBuf {
        self.session_dir(id).join("session.json")
    }

    fn events_path(&self, id: SessionId) -> PathBuf {
        self.session_dir(id).join("events.jsonl")
    }

    async fn read_bytes(&self, path: &Path, id: SessionId) -> Result<Vec<u8>, StoreError> {
        match fs::read(path).await {
            Ok(bytes) => Ok(bytes),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                Err(StoreError::NotFound(id))
            }
            Err(error) => Err(StoreError::io(path, error)),
        }
    }
}

#[async_trait]
impl SessionStore for FileSessionStore {
    async fn save(&self, session: &Session) -> Result<(), StoreError> {
        let directory = self.session_dir(session.id);
        fs::create_dir_all(&directory).await.map_err(|error| StoreError::io(&directory, error))?;
        let path = self.snapshot_path(session.id);
        let temporary = directory.join("session.json.tmp");
        let mut bytes = serde_json::to_vec_pretty(session)?;
        bytes.push(b'\n');
        let mut file = fs::File::create(&temporary)
            .await
            .map_err(|error| StoreError::io(&temporary, error))?;
        file.write_all(&bytes).await.map_err(|error| StoreError::io(&temporary, error))?;
        file.sync_all().await.map_err(|error| StoreError::io(&temporary, error))?;
        drop(file);
        harness_core::replace_file(&temporary, &path)
            .map_err(|error| StoreError::io(&path, error))?;
        Ok(())
    }

    async fn append(&self, event: &Event) -> Result<(), StoreError> {
        let directory = self.session_dir(event.session_id);
        if !directory.exists() {
            return Err(StoreError::NotFound(event.session_id));
        }
        let path = self.events_path(event.session_id);
        let mut line = serde_json::to_vec(event)?;
        line.push(b'\n');
        let mut file = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .await
            .map_err(|error| StoreError::io(&path, error))?;
        file.write_all(&line).await.map_err(|error| StoreError::io(&path, error))?;
        // Stream deltas are superseded by the complete message that follows, so
        // they are written without forcing a disk flush per token.
        if !event.kind.is_transient() {
            file.sync_data().await.map_err(|error| StoreError::io(&path, error))?;
        }
        Ok(())
    }

    async fn load(&self, id: SessionId) -> Result<Session, StoreError> {
        let path = self.snapshot_path(id);
        let bytes = self.read_bytes(&path, id).await?;
        Ok(serde_json::from_slice(&bytes)?)
    }

    async fn events(&self, id: SessionId) -> Result<Vec<Event>, StoreError> {
        let path = self.events_path(id);
        let bytes = match fs::read(&path).await {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                self.load(id).await?;
                return Ok(Vec::new());
            }
            Err(error) => return Err(StoreError::io(&path, error)),
        };
        bytes
            .split(|byte| *byte == b'\n')
            .filter(|line| !line.is_empty())
            .map(|line| serde_json::from_slice(line).map_err(StoreError::from))
            .collect()
    }

    async fn list(&self) -> Result<Vec<SessionSummary>, StoreError> {
        let mut directories = match fs::read_dir(&self.root).await {
            Ok(directories) => directories,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(StoreError::io(&self.root, error)),
        };
        let mut sessions = Vec::new();
        while let Some(entry) =
            directories.next_entry().await.map_err(|error| StoreError::io(&self.root, error))?
        {
            let path = entry.path().join("session.json");
            match fs::read(&path).await {
                Ok(bytes) => {
                    let session: Session = serde_json::from_slice(&bytes)?;
                    sessions.push(SessionSummary::from(&session));
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(StoreError::io(path, error)),
            }
        }
        sessions.sort_by_key(|session| std::cmp::Reverse(session.updated_at));
        Ok(sessions)
    }
}

#[cfg(test)]
mod tests {
    use harness_core::{Event, EventKind, Session};
    use tempfile::tempdir;

    use super::*;

    #[tokio::test]
    async fn snapshots_and_events_survive_reopening() {
        let temp = tempdir().unwrap();
        let store = FileSessionStore::new(temp.path()).await.unwrap();
        let mut session = Session::new("/workspace".into(), "mock");
        store.save(&session).await.unwrap();
        let event = Event::new(session.id, session.next_sequence, EventKind::RunCancelled);
        session.next_sequence += 1;
        store.append(&event).await.unwrap();
        store.save(&session).await.unwrap();

        let reopened = FileSessionStore::new(temp.path()).await.unwrap();
        assert_eq!(reopened.load(session.id).await.unwrap(), session);
        assert_eq!(reopened.events(session.id).await.unwrap(), vec![event]);
        assert_eq!(reopened.list().await.unwrap().len(), 1);
    }
}
