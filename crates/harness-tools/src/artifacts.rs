use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::{
    fs,
    io::{AsyncReadExt, AsyncWriteExt},
};
use uuid::Uuid;

/// Default maximum size of a single artifact (64 MiB).
pub const DEFAULT_MAX_ARTIFACT_BYTES: u64 = 64 * 1024 * 1024;

/// A serializable, host-path-independent reference to a stored artifact.
#[derive(Clone, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ArtifactRef {
    /// Lowercase hexadecimal BLAKE3 digest of the artifact contents.
    pub hash: String,
    /// Exact artifact length in bytes.
    pub size_bytes: u64,
}

#[derive(Debug, Error)]
pub enum ArtifactError {
    #[error("artifact is {size_bytes} bytes, exceeding the {max_bytes}-byte limit")]
    TooLarge { size_bytes: u64, max_bytes: u64 },
    #[error("invalid artifact reference: {0}")]
    InvalidReference(String),
    #[error("artifact not found: {hash}")]
    NotFound { hash: String },
    #[error("artifact integrity check failed for {hash}: {reason}")]
    Integrity { hash: String, reason: String },
    #[error("I/O failed for {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
}

impl ArtifactError {
    fn io(path: impl Into<PathBuf>, source: std::io::Error) -> Self {
        Self::Io { path: path.into(), source }
    }

    fn size_mismatch(reference: &ArtifactRef, actual: u64) -> Self {
        Self::Integrity {
            hash: reference.hash.clone(),
            reason: format!("expected {} bytes, found {actual}", reference.size_bytes),
        }
    }
}

/// Content-addressed, bounded persistence for large tool outputs.
///
/// Objects are immutable and named by their BLAKE3 digest. Writes use a synced
/// same-directory temporary file followed by an atomic rename. Loads verify the
/// reference's size and digest before returning any bytes.
#[derive(Clone, Debug)]
pub struct ArtifactStore {
    root: PathBuf,
    max_bytes: u64,
}

impl ArtifactStore {
    /// Create a store with [`DEFAULT_MAX_ARTIFACT_BYTES`].
    pub async fn new(root: impl Into<PathBuf>) -> Result<Self, ArtifactError> {
        Self::with_max_bytes(root, DEFAULT_MAX_ARTIFACT_BYTES).await
    }

    /// Create a store with an explicit per-artifact size limit.
    pub async fn with_max_bytes(
        root: impl Into<PathBuf>,
        max_bytes: u64,
    ) -> Result<Self, ArtifactError> {
        let root = root.into();
        fs::create_dir_all(&root).await.map_err(|error| ArtifactError::io(&root, error))?;
        Ok(Self { root, max_bytes })
    }

    #[must_use]
    pub fn max_bytes(&self) -> u64 {
        self.max_bytes
    }

    /// Persist bytes and return their content-addressed reference.
    ///
    /// Storing identical bytes again is idempotent. An existing object is read
    /// and verified rather than being trusted solely because its path exists.
    pub async fn store(&self, contents: &[u8]) -> Result<ArtifactRef, ArtifactError> {
        let size_bytes = u64::try_from(contents.len()).unwrap_or(u64::MAX);
        self.check_size(size_bytes)?;
        let reference =
            ArtifactRef { hash: blake3::hash(contents).to_hex().to_string(), size_bytes };
        let path = self.object_path(&reference.hash);
        let parent = path.parent().expect("artifact object path always has a parent");
        fs::create_dir_all(parent).await.map_err(|error| ArtifactError::io(parent, error))?;

        match fs::metadata(&path).await {
            Ok(_) => {
                self.load(&reference).await?;
                return Ok(reference);
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(ArtifactError::io(&path, error)),
        }

        let temporary =
            parent.join(format!(".{}.harness-{}.tmp", reference.hash, Uuid::new_v4().simple()));
        let result = write_and_rename(&path, &temporary, contents).await;
        if result.is_err() {
            let _ = fs::remove_file(&temporary).await;
        }
        result.map(|()| reference)
    }

    /// Load an artifact, enforcing the size limit and verifying its integrity.
    pub async fn load(&self, reference: &ArtifactRef) -> Result<Vec<u8>, ArtifactError> {
        self.validate_reference(reference)?;
        self.check_size(reference.size_bytes)?;
        let path = self.object_path(&reference.hash);
        let mut file = match fs::File::open(&path).await {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Err(ArtifactError::NotFound { hash: reference.hash.clone() });
            }
            Err(error) => return Err(ArtifactError::io(&path, error)),
        };
        let metadata = file.metadata().await.map_err(|error| ArtifactError::io(&path, error))?;
        if !metadata.is_file() {
            return Err(ArtifactError::Integrity {
                hash: reference.hash.clone(),
                reason: "object is not a regular file".into(),
            });
        }
        self.check_size(metadata.len())?;
        if metadata.len() != reference.size_bytes {
            return Err(ArtifactError::size_mismatch(reference, metadata.len()));
        }

        let mut contents = Vec::with_capacity(reference.size_bytes.min(8192) as usize);
        let mut hasher = blake3::Hasher::new();
        let mut total = 0_u64;
        let mut buffer = [0_u8; 8192];
        loop {
            let read =
                file.read(&mut buffer).await.map_err(|error| ArtifactError::io(&path, error))?;
            if read == 0 {
                break;
            }
            total = total.saturating_add(read as u64);
            self.check_size(total)?;
            if total > reference.size_bytes {
                return Err(ArtifactError::size_mismatch(reference, total));
            }
            hasher.update(&buffer[..read]);
            contents.extend_from_slice(&buffer[..read]);
        }
        if total != reference.size_bytes {
            return Err(ArtifactError::size_mismatch(reference, total));
        }
        let actual_hash = hasher.finalize().to_hex().to_string();
        if actual_hash != reference.hash {
            return Err(ArtifactError::Integrity {
                hash: reference.hash.clone(),
                reason: format!("expected BLAKE3 {}, found {actual_hash}", reference.hash),
            });
        }
        Ok(contents)
    }

    fn check_size(&self, size_bytes: u64) -> Result<(), ArtifactError> {
        if size_bytes > self.max_bytes {
            return Err(ArtifactError::TooLarge { size_bytes, max_bytes: self.max_bytes });
        }
        Ok(())
    }

    fn validate_reference(&self, reference: &ArtifactRef) -> Result<(), ArtifactError> {
        let valid = reference.hash.len() == 64
            && reference
                .hash
                .as_bytes()
                .iter()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(byte));
        if !valid {
            return Err(ArtifactError::InvalidReference(
                "hash must be exactly 64 lowercase hexadecimal characters".into(),
            ));
        }
        Ok(())
    }

    fn object_path(&self, hash: &str) -> PathBuf {
        self.root.join("objects").join(&hash[..2]).join(&hash[2..4]).join(hash)
    }
}

async fn write_and_rename(
    path: &Path,
    temporary: &Path,
    contents: &[u8],
) -> Result<(), ArtifactError> {
    let mut file = fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(temporary)
        .await
        .map_err(|error| ArtifactError::io(temporary, error))?;
    file.write_all(contents).await.map_err(|error| ArtifactError::io(temporary, error))?;
    file.sync_all().await.map_err(|error| ArtifactError::io(temporary, error))?;
    drop(file);
    harness_core::replace_file(temporary, path).map_err(|error| ArtifactError::io(path, error))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use tempfile::tempdir;

    use super::*;

    #[tokio::test]
    async fn persists_content_addressed_artifacts_across_reopening() {
        let temp = tempdir().unwrap();
        let store = ArtifactStore::with_max_bytes(temp.path(), 1024).await.unwrap();
        let contents = b"large output\0with binary data";
        let reference = store.store(contents).await.unwrap();

        assert_eq!(reference.hash, blake3::hash(contents).to_hex().to_string());
        assert_eq!(reference.size_bytes, contents.len() as u64);
        assert_eq!(store.max_bytes(), 1024);
        assert!(store.object_path(&reference.hash).is_file());

        let reopened = ArtifactStore::with_max_bytes(temp.path(), 1024).await.unwrap();
        assert_eq!(reopened.load(&reference).await.unwrap(), contents);
        assert_eq!(reopened.store(contents).await.unwrap(), reference);
    }

    #[tokio::test]
    async fn references_have_stable_json_and_reject_unknown_fields() {
        let temp = tempdir().unwrap();
        let store = ArtifactStore::new(temp.path()).await.unwrap();
        let reference = store.store(b"contents").await.unwrap();
        let encoded = serde_json::to_string(&reference).unwrap();
        assert_eq!(encoded, format!("{{\"hash\":\"{}\",\"size_bytes\":8}}", reference.hash));
        assert_eq!(serde_json::from_str::<ArtifactRef>(&encoded).unwrap(), reference);
        let with_unknown = encoded.trim_end_matches('}').to_owned() + ",\"path\":\"secret\"}";
        assert!(serde_json::from_str::<ArtifactRef>(&with_unknown).is_err());
    }

    #[tokio::test]
    async fn enforces_limits_for_writes_references_and_files() {
        let temp = tempdir().unwrap();
        let store = ArtifactStore::with_max_bytes(temp.path(), 4).await.unwrap();
        assert!(matches!(
            store.store(b"12345").await,
            Err(ArtifactError::TooLarge { size_bytes: 5, max_bytes: 4 })
        ));
        assert_eq!(store.store(b"1234").await.unwrap().size_bytes, 4);

        let reference = store.store(b"123").await.unwrap();
        let smaller = ArtifactStore::with_max_bytes(temp.path(), 2).await.unwrap();
        assert!(matches!(
            smaller.load(&reference).await,
            Err(ArtifactError::TooLarge { size_bytes: 3, max_bytes: 2 })
        ));

        let mut oversized_file = store.store(b"abcd").await.unwrap();
        oversized_file.size_bytes = 3;
        assert!(matches!(store.load(&oversized_file).await, Err(ArtifactError::Integrity { .. })));
    }

    #[tokio::test]
    async fn zero_limit_admits_only_empty_artifacts() {
        let temp = tempdir().unwrap();
        let store = ArtifactStore::with_max_bytes(temp.path(), 0).await.unwrap();
        let reference = store.store(&[]).await.unwrap();
        assert_eq!(reference.size_bytes, 0);
        assert_eq!(store.load(&reference).await.unwrap(), Vec::<u8>::new());
        assert!(matches!(
            store.store(b"nonempty").await,
            Err(ArtifactError::TooLarge { size_bytes: 8, max_bytes: 0 })
        ));
    }

    #[tokio::test]
    async fn rejects_invalid_and_missing_references() {
        let temp = tempdir().unwrap();
        let store = ArtifactStore::new(temp.path()).await.unwrap();
        for hash in ["../secrets".to_owned(), "a".repeat(63), "A".repeat(64), "g".repeat(64)] {
            let reference = ArtifactRef { hash, size_bytes: 0 };
            assert!(matches!(
                store.load(&reference).await,
                Err(ArtifactError::InvalidReference(_))
            ));
        }

        let missing =
            ArtifactRef { hash: blake3::hash(b"missing").to_hex().to_string(), size_bytes: 7 };
        assert!(matches!(store.load(&missing).await, Err(ArtifactError::NotFound { .. })));
    }

    #[tokio::test]
    async fn detects_hash_corruption_and_truncation() {
        let temp = tempdir().unwrap();
        let store = ArtifactStore::new(temp.path()).await.unwrap();
        let corrupted = store.store(b"original").await.unwrap();
        let corrupted_path = store.object_path(&corrupted.hash);
        fs::write(&corrupted_path, b"tampered").await.unwrap();
        assert!(matches!(
            store.load(&corrupted).await,
            Err(ArtifactError::Integrity { reason, .. }) if reason.contains("BLAKE3")
        ));
        assert!(matches!(store.store(b"original").await, Err(ArtifactError::Integrity { .. })));

        let truncated = store.store(b"truncate me").await.unwrap();
        let truncated_path = store.object_path(&truncated.hash);
        fs::write(&truncated_path, b"short").await.unwrap();
        assert!(matches!(
            store.load(&truncated).await,
            Err(ArtifactError::Integrity { reason, .. }) if reason.contains("expected 11 bytes")
        ));
    }

    #[tokio::test]
    async fn concurrent_duplicate_writes_leave_one_verified_object() {
        let temp = tempdir().unwrap();
        let store = Arc::new(ArtifactStore::new(temp.path()).await.unwrap());
        let contents = vec![42_u8; 32 * 1024];
        let mut tasks = Vec::new();
        for _ in 0..8 {
            let store = Arc::clone(&store);
            let contents = contents.clone();
            tasks.push(tokio::spawn(async move { store.store(&contents).await.unwrap() }));
        }
        let reference = store.store(&contents).await.unwrap();
        for task in tasks {
            assert_eq!(task.await.unwrap(), reference);
        }
        assert_eq!(store.load(&reference).await.unwrap(), contents);

        let mut remaining = vec![store.root.clone()];
        let mut files = 0;
        while let Some(directory) = remaining.pop() {
            let mut entries = fs::read_dir(directory).await.unwrap();
            while let Some(entry) = entries.next_entry().await.unwrap() {
                if entry.file_type().await.unwrap().is_dir() {
                    remaining.push(entry.path());
                } else {
                    files += 1;
                    assert!(!entry.file_name().to_string_lossy().ends_with(".tmp"));
                }
            }
        }
        assert_eq!(files, 1);
    }
}
