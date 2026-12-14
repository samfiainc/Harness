use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::Arc,
};

use chrono::{DateTime, Utc};
use harness_core::RunId;
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;

use crate::{ToolError, Workspace, fs::atomic_write};

const CHECKPOINT_FORMAT_VERSION: u32 = 1;

#[derive(Clone, Debug)]
pub struct Checkpoint {
    inner: Arc<Inner>,
}

#[derive(Debug)]
struct Inner {
    directory: PathBuf,
    workspace: PathBuf,
    manifest: Mutex<Manifest>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Manifest {
    version: u32,
    id: RunId,
    workspace: PathBuf,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
    files: BTreeMap<String, CapturedFile>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct CapturedFile {
    before: FileState,
    after: Option<FileState>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
enum FileState {
    Missing,
    Present { hash: String, bytes: u64, readonly: bool, mode: Option<u32> },
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct CheckpointSummary {
    pub id: RunId,
    pub workspace: PathBuf,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub file_count: usize,
}

impl From<&Manifest> for CheckpointSummary {
    fn from(manifest: &Manifest) -> Self {
        Self {
            id: manifest.id,
            workspace: manifest.workspace.clone(),
            created_at: manifest.created_at,
            updated_at: manifest.updated_at,
            file_count: manifest.files.len(),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct RestoreReport {
    pub checkpoint_id: RunId,
    pub restored: Vec<String>,
    pub forced: bool,
}

#[derive(Debug)]
#[must_use = "commit the guard after a successful write to record the expected post-run state"]
pub struct BeforeChange {
    checkpoint: Checkpoint,
    workspace: Workspace,
    path: PathBuf,
}

impl BeforeChange {
    pub async fn commit(self) -> Result<(), ToolError> {
        self.checkpoint.capture_after(&self.workspace, &self.path).await
    }
}

impl Checkpoint {
    pub async fn create(
        root: impl Into<PathBuf>,
        workspace: Workspace,
        id: RunId,
    ) -> Result<Self, ToolError> {
        let root = root.into();
        tokio::fs::create_dir_all(&root).await.map_err(|error| ToolError::io(&root, error))?;
        let directory = root.join(id.into_uuid().simple().to_string());
        tokio::fs::create_dir(&directory)
            .await
            .map_err(|error| ToolError::io(&directory, error))?;
        let now = Utc::now();
        let manifest = Manifest {
            version: CHECKPOINT_FORMAT_VERSION,
            id,
            workspace: workspace.root().to_path_buf(),
            created_at: now,
            updated_at: now,
            files: BTreeMap::new(),
        };
        let checkpoint = Self {
            inner: Arc::new(Inner {
                directory,
                workspace: workspace.root().to_path_buf(),
                manifest: Mutex::new(manifest),
            }),
        };
        checkpoint.save(&mut *checkpoint.inner.manifest.lock().await).await?;
        Ok(checkpoint)
    }

    pub async fn before_change(
        &self,
        workspace: &Workspace,
        path: impl Into<PathBuf>,
    ) -> Result<BeforeChange, ToolError> {
        let path = path.into();
        self.capture_before(workspace, &path).await?;
        Ok(BeforeChange { checkpoint: self.clone(), workspace: workspace.clone(), path })
    }

    async fn capture_before(&self, workspace: &Workspace, path: &Path) -> Result<(), ToolError> {
        self.validate_workspace(workspace)?;
        let relative = relative_path(workspace, path)?;
        let mut manifest = self.inner.manifest.lock().await;
        if manifest.files.contains_key(&relative) {
            return Ok(());
        }
        let before = FileState::read(path).await?;
        if let FileState::Present { hash, .. } = &before {
            let bytes = tokio::fs::read(path).await.map_err(|error| ToolError::io(path, error))?;
            let actual = blake3::hash(&bytes).to_hex().to_string();
            if actual != *hash {
                return Err(ToolError::Checkpoint(format!(
                    "file changed while capturing {relative}; retry the edit"
                )));
            }
            self.write_blob(hash, &bytes).await?;
        }
        manifest.files.insert(relative, CapturedFile { before, after: None });
        self.save(&mut manifest).await
    }

    async fn capture_after(&self, workspace: &Workspace, path: &Path) -> Result<(), ToolError> {
        self.validate_workspace(workspace)?;
        let relative = relative_path(workspace, path)?;
        let after = FileState::read(path).await?;
        let mut manifest = self.inner.manifest.lock().await;
        let Some(file) = manifest.files.get_mut(&relative) else {
            return Err(ToolError::Checkpoint(format!(
                "no original state was captured for {relative}"
            )));
        };
        file.after = Some(after);
        self.save(&mut manifest).await
    }

    pub async fn list(
        root: impl Into<PathBuf>,
        workspace: &Workspace,
    ) -> Result<Vec<CheckpointSummary>, ToolError> {
        let root = root.into();
        let mut directories = match tokio::fs::read_dir(&root).await {
            Ok(directories) => directories,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(ToolError::io(&root, error)),
        };
        let mut checkpoints = Vec::new();
        while let Some(entry) =
            directories.next_entry().await.map_err(|error| ToolError::io(&root, error))?
        {
            let path = entry.path().join("manifest.json");
            match tokio::fs::read(&path).await {
                Ok(bytes) => {
                    let manifest: Manifest = serde_json::from_slice(&bytes)
                        .map_err(|error| ToolError::Checkpoint(error.to_string()))?;
                    validate_manifest(&manifest)?;
                    if manifest.workspace == workspace.root() {
                        checkpoints.push(CheckpointSummary::from(&manifest));
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(ToolError::io(path, error)),
            }
        }
        checkpoints.sort_by_key(|checkpoint| std::cmp::Reverse(checkpoint.updated_at));
        Ok(checkpoints)
    }

    pub async fn restore(
        root: impl Into<PathBuf>,
        workspace: &Workspace,
        id: RunId,
        force: bool,
    ) -> Result<RestoreReport, ToolError> {
        let directory = root.into().join(id.into_uuid().simple().to_string());
        let path = directory.join("manifest.json");
        let bytes = tokio::fs::read(&path).await.map_err(|error| ToolError::io(&path, error))?;
        let manifest: Manifest = serde_json::from_slice(&bytes)
            .map_err(|error| ToolError::Checkpoint(error.to_string()))?;
        validate_manifest(&manifest)?;
        if manifest.id != id || manifest.workspace != workspace.root() {
            return Err(ToolError::Checkpoint(
                "checkpoint identity or workspace does not match the requested restore".into(),
            ));
        }

        let mut plans = Vec::new();
        let mut conflicts = Vec::new();
        for (relative, captured) in &manifest.files {
            let path = workspace.resolve(relative)?;
            let current = FileState::read(&path).await?;
            let expected = captured.after.as_ref().unwrap_or(&captured.before);
            if !force && current != *expected {
                conflicts.push(relative.clone());
            }
            let contents = match &captured.before {
                FileState::Missing => None,
                FileState::Present { hash, bytes, .. } => {
                    validate_hash(hash)?;
                    let blob = directory.join("blobs").join(hash);
                    let contents = tokio::fs::read(&blob)
                        .await
                        .map_err(|error| ToolError::io(&blob, error))?;
                    if contents.len() as u64 != *bytes
                        || blake3::hash(&contents).to_hex().to_string() != *hash
                    {
                        return Err(ToolError::Checkpoint(format!(
                            "original blob integrity check failed for {relative}"
                        )));
                    }
                    Some(contents)
                }
            };
            plans.push((relative.clone(), path, captured.before.clone(), contents));
        }
        if !conflicts.is_empty() {
            return Err(ToolError::Checkpoint(format!(
                "rollback would overwrite later changes to {}; inspect the files or use --force",
                conflicts.join(", ")
            )));
        }

        let mut restored = Vec::new();
        for (relative, path, before, contents) in plans {
            match (before, contents) {
                (FileState::Missing, None) => match tokio::fs::remove_file(&path).await {
                    Ok(()) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => return Err(ToolError::io(&path, error)),
                },
                (FileState::Present { readonly, mode, .. }, Some(contents)) => {
                    atomic_write(&path, &contents).await?;
                    restore_permissions(&path, readonly, mode).await?;
                }
                _ => {
                    return Err(ToolError::Checkpoint(format!(
                        "invalid restore plan for {relative}"
                    )));
                }
            }
            restored.push(relative);
        }
        Ok(RestoreReport { checkpoint_id: id, restored, forced: force })
    }

    fn validate_workspace(&self, workspace: &Workspace) -> Result<(), ToolError> {
        if self.inner.workspace != workspace.root() {
            return Err(ToolError::Checkpoint(
                "tool workspace differs from checkpoint workspace".into(),
            ));
        }
        Ok(())
    }

    async fn save(&self, manifest: &mut Manifest) -> Result<(), ToolError> {
        manifest.updated_at = Utc::now();
        let path = self.inner.directory.join("manifest.json");
        let mut bytes = serde_json::to_vec_pretty(manifest)
            .map_err(|error| ToolError::Checkpoint(error.to_string()))?;
        bytes.push(b'\n');
        atomic_write(&path, &bytes).await
    }

    async fn write_blob(&self, hash: &str, contents: &[u8]) -> Result<(), ToolError> {
        let path = self.inner.directory.join("blobs").join(hash);
        match tokio::fs::metadata(&path).await {
            Ok(metadata) if metadata.is_file() => return Ok(()),
            Ok(_) => {
                return Err(ToolError::Checkpoint(format!(
                    "blob path is not a file: {}",
                    path.display()
                )));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(ToolError::io(&path, error)),
        }
        atomic_write(&path, contents).await
    }
}

impl FileState {
    async fn read(path: &Path) -> Result<Self, ToolError> {
        let metadata = match tokio::fs::symlink_metadata(path).await {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Self::Missing),
            Err(error) => return Err(ToolError::io(path, error)),
        };
        if !metadata.file_type().is_file() {
            return Err(ToolError::Checkpoint(format!(
                "only regular files can be checkpointed: {}",
                path.display()
            )));
        }
        let bytes = tokio::fs::read(path).await.map_err(|error| ToolError::io(path, error))?;
        let readonly = metadata.permissions().readonly();
        #[cfg(unix)]
        let mode = {
            use std::os::unix::fs::PermissionsExt;
            Some(metadata.permissions().mode())
        };
        #[cfg(not(unix))]
        let mode = None;
        Ok(Self::Present {
            hash: blake3::hash(&bytes).to_hex().to_string(),
            bytes: bytes.len() as u64,
            readonly,
            mode,
        })
    }
}

async fn restore_permissions(
    path: &Path,
    readonly: bool,
    mode: Option<u32>,
) -> Result<(), ToolError> {
    let mut permissions =
        tokio::fs::metadata(path).await.map_err(|error| ToolError::io(path, error))?.permissions();
    #[cfg(unix)]
    if let Some(mode) = mode {
        use std::os::unix::fs::PermissionsExt;
        permissions.set_mode(mode);
    }
    #[cfg(not(unix))]
    {
        let _ = mode;
        permissions.set_readonly(readonly);
    }
    #[cfg(unix)]
    let _ = readonly;
    tokio::fs::set_permissions(path, permissions).await.map_err(|error| ToolError::io(path, error))
}

fn relative_path(workspace: &Workspace, path: &Path) -> Result<String, ToolError> {
    let relative = path.strip_prefix(workspace.root()).map_err(|_| {
        ToolError::Checkpoint(format!("path is outside checkpoint workspace: {}", path.display()))
    })?;
    if relative.as_os_str().is_empty() {
        return Err(ToolError::Checkpoint("workspace root is not a file".into()));
    }
    // Forward slashes keep a manifest readable by a checkout on any platform.
    Ok(crate::glob::relative_display(relative))
}

fn validate_manifest(manifest: &Manifest) -> Result<(), ToolError> {
    if manifest.version != CHECKPOINT_FORMAT_VERSION {
        return Err(ToolError::Checkpoint(format!(
            "unsupported checkpoint format version {}",
            manifest.version
        )));
    }
    Ok(())
}

fn validate_hash(hash: &str) -> Result<(), ToolError> {
    if hash.len() != 64
        || !hash.bytes().all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return Err(ToolError::Checkpoint("manifest contains an invalid blob hash".into()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use tempfile::tempdir;

    use super::*;
    use crate::{Tool, ToolContext, WriteFile};
    use serde_json::json;

    #[tokio::test]
    async fn restores_first_version_and_removes_created_files() {
        let workspace_dir = tempdir().unwrap();
        let store_dir = tempdir().unwrap();
        let workspace = Workspace::new(workspace_dir.path()).unwrap();
        tokio::fs::write(workspace.root().join("existing.txt"), "original").await.unwrap();
        let checkpoint =
            Checkpoint::create(store_dir.path(), workspace.clone(), RunId::new()).await.unwrap();
        let mut context = ToolContext::new(workspace.clone());
        context.checkpoint = Some(checkpoint.clone());

        let write = WriteFile;
        write.execute(json!({"path":"existing.txt","content":"first"}), &context).await.unwrap();
        write.execute(json!({"path":"existing.txt","content":"second"}), &context).await.unwrap();
        write.execute(json!({"path":"created.txt","content":"new"}), &context).await.unwrap();

        let report = Checkpoint::restore(
            store_dir.path(),
            &workspace,
            checkpoint_id(&checkpoint).await,
            false,
        )
        .await
        .unwrap();
        assert_eq!(report.restored.len(), 2);
        assert_eq!(
            tokio::fs::read_to_string(workspace.root().join("existing.txt")).await.unwrap(),
            "original"
        );
        assert!(!workspace.root().join("created.txt").exists());
        assert_eq!(Checkpoint::list(store_dir.path(), &workspace).await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn refuses_later_user_changes_unless_forced() {
        let workspace_dir = tempdir().unwrap();
        let store_dir = tempdir().unwrap();
        let workspace = Workspace::new(workspace_dir.path()).unwrap();
        let path = workspace.root().join("file.txt");
        tokio::fs::write(&path, "original").await.unwrap();
        let checkpoint =
            Checkpoint::create(store_dir.path(), workspace.clone(), RunId::new()).await.unwrap();
        let pending = checkpoint.before_change(&workspace, &path).await.unwrap();
        tokio::fs::write(&path, "agent").await.unwrap();
        pending.commit().await.unwrap();
        tokio::fs::write(&path, "later user edit").await.unwrap();
        let id = checkpoint_id(&checkpoint).await;

        let error = Checkpoint::restore(store_dir.path(), &workspace, id, false).await.unwrap_err();
        assert!(error.to_string().contains("later changes"));
        assert_eq!(tokio::fs::read_to_string(&path).await.unwrap(), "later user edit");

        Checkpoint::restore(store_dir.path(), &workspace, id, true).await.unwrap();
        assert_eq!(tokio::fs::read_to_string(&path).await.unwrap(), "original");
    }

    async fn checkpoint_id(checkpoint: &Checkpoint) -> RunId {
        checkpoint.inner.manifest.lock().await.id
    }
}
