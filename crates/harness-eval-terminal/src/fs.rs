use std::path::Path;

use serde::Serialize;
use tokio::{fs, io::AsyncWriteExt};
use uuid::Uuid;

use crate::EvalError;

pub(crate) async fn atomic_write(path: &Path, contents: &[u8]) -> Result<(), EvalError> {
    let parent = path
        .parent()
        .ok_or_else(|| EvalError::io(path, std::io::Error::other("artifact has no parent")))?;
    fs::create_dir_all(parent).await.map_err(|error| EvalError::io(parent, error))?;
    let name = path
        .file_name()
        .ok_or_else(|| EvalError::io(path, std::io::Error::other("artifact has no file name")))?;
    let temporary =
        parent.join(format!(".{}.harness-{}.tmp", name.to_string_lossy(), Uuid::new_v4().simple()));
    let result = write_and_replace(path, &temporary, contents).await;
    if result.is_err() {
        let _ = fs::remove_file(&temporary).await;
    }
    result
}

async fn write_and_replace(
    path: &Path,
    temporary: &Path,
    contents: &[u8],
) -> Result<(), EvalError> {
    let mut file = fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(temporary)
        .await
        .map_err(|error| EvalError::io(temporary, error))?;
    file.write_all(contents).await.map_err(|error| EvalError::io(temporary, error))?;
    file.sync_all().await.map_err(|error| EvalError::io(temporary, error))?;
    drop(file);
    fs::rename(temporary, path).await.map_err(|error| EvalError::io(path, error))
}

pub(crate) async fn write_json<T: Serialize + Sync>(
    path: &Path,
    value: &T,
) -> Result<(), EvalError> {
    let mut bytes = serde_json::to_vec_pretty(value)?;
    bytes.push(b'\n');
    atomic_write(path, &bytes).await
}
