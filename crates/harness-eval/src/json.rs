use std::path::Path;

use serde::{Serialize, de::DeserializeOwned};
use tokio::{fs, io::AsyncWriteExt};

use crate::EvalError;

pub(crate) async fn read<T: DeserializeOwned>(path: &Path) -> Result<T, EvalError> {
    let bytes = fs::read(path).await.map_err(|error| EvalError::io(path, error))?;
    serde_json::from_slice(&bytes).map_err(|error| EvalError::json(path, error))
}

pub(crate) async fn write<T: Serialize>(path: &Path, value: &T) -> Result<(), EvalError> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).await.map_err(|error| EvalError::io(parent, error))?;
    }
    let mut bytes =
        serde_json::to_vec_pretty(value).map_err(|error| EvalError::json(path, error))?;
    bytes.push(b'\n');
    let temporary = path.with_extension("json.tmp");
    let mut file =
        fs::File::create(&temporary).await.map_err(|error| EvalError::io(&temporary, error))?;
    file.write_all(&bytes).await.map_err(|error| EvalError::io(&temporary, error))?;
    file.sync_all().await.map_err(|error| EvalError::io(&temporary, error))?;
    drop(file);
    fs::rename(&temporary, path).await.map_err(|error| EvalError::io(path, error))
}

/// Atomically replace `path` with `bytes`.
pub(crate) async fn write_text(path: &Path, bytes: &[u8]) -> Result<(), EvalError> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).await.map_err(|error| EvalError::io(parent, error))?;
    }
    let mut temporary = path.as_os_str().to_owned();
    temporary.push(".tmp");
    let temporary = std::path::PathBuf::from(temporary);
    let mut file =
        fs::File::create(&temporary).await.map_err(|error| EvalError::io(&temporary, error))?;
    file.write_all(bytes).await.map_err(|error| EvalError::io(&temporary, error))?;
    file.sync_all().await.map_err(|error| EvalError::io(&temporary, error))?;
    drop(file);
    fs::rename(&temporary, path).await.map_err(|error| EvalError::io(path, error))
}
