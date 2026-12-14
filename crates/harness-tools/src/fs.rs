use std::path::{Path, PathBuf};

use tokio::{fs, io::AsyncWriteExt};
use uuid::Uuid;

use crate::ToolError;

pub(crate) async fn atomic_write(path: &Path, contents: &[u8]) -> Result<(), ToolError> {
    let parent =
        path.parent().ok_or_else(|| ToolError::Edit("target has no parent directory".into()))?;
    fs::create_dir_all(parent).await.map_err(|error| ToolError::io(parent, error))?;
    let name = path.file_name().ok_or_else(|| ToolError::Edit("target has no file name".into()))?;
    let temporary =
        parent.join(format!(".{}.harness-{}.tmp", name.to_string_lossy(), Uuid::new_v4().simple()));
    let existing_permissions = match fs::metadata(path).await {
        Ok(metadata) => Some(metadata.permissions()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(ToolError::io(path, error)),
    };

    let result = write_and_replace(path, &temporary, contents, existing_permissions).await;
    if result.is_err() {
        let _ = fs::remove_file(&temporary).await;
    }
    result
}

async fn write_and_replace(
    path: &Path,
    temporary: &PathBuf,
    contents: &[u8],
    permissions: Option<std::fs::Permissions>,
) -> Result<(), ToolError> {
    let mut file = fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(temporary)
        .await
        .map_err(|error| ToolError::io(temporary, error))?;
    file.write_all(contents).await.map_err(|error| ToolError::io(temporary, error))?;
    file.sync_all().await.map_err(|error| ToolError::io(temporary, error))?;
    drop(file);
    if let Some(permissions) = permissions {
        fs::set_permissions(temporary, permissions.clone())
            .await
            .map_err(|error| ToolError::io(temporary, error))?;
        #[cfg(windows)]
        if permissions.readonly() {
            return replace_read_only(temporary, path, permissions).await;
        }
    }
    harness_core::replace_file(temporary, path).map_err(|error| ToolError::io(path, error))?;
    Ok(())
}

/// Replace a read-only file, which Windows refuses to do while the attribute is set.
///
/// On Unix replacing a file needs write access to its directory only, so an edit of a
/// read-only file succeeds and the new file is read-only too. To behave the same here, the
/// attribute is lifted from the old file for the moment of the replace; the new file
/// already carries it, and it is put back on the old one if the replace fails.
#[cfg(windows)]
async fn replace_read_only(
    temporary: &Path,
    path: &Path,
    read_only: std::fs::Permissions,
) -> Result<(), ToolError> {
    let mut writable = read_only.clone();
    #[expect(
        clippy::permissions_set_readonly_false,
        reason = "on Windows this clears one attribute; it widens nothing"
    )]
    writable.set_readonly(false);
    fs::set_permissions(path, writable).await.map_err(|error| ToolError::io(path, error))?;
    let replaced = harness_core::replace_file(temporary, path);
    if replaced.is_err() {
        let _ = fs::set_permissions(path, read_only).await;
    }
    replaced.map_err(|error| ToolError::io(path, error))
}

pub(crate) fn truncate_utf8(input: &str, max_bytes: usize) -> (String, bool) {
    const MARKER: &str = "\n… [output truncated]";

    if input.len() <= max_bytes {
        return (input.to_owned(), false);
    }
    let mut end = if max_bytes < MARKER.len() {
        max_bytes.min(input.len())
    } else {
        (max_bytes - MARKER.len()).min(input.len())
    };
    while !input.is_char_boundary(end) {
        end -= 1;
    }
    if max_bytes < MARKER.len() {
        return (input[..end].to_owned(), true);
    }
    (format!("{}{MARKER}", &input[..end]), true)
}

#[cfg(test)]
mod tests {
    use tempfile::tempdir;

    use super::*;

    #[tokio::test]
    async fn atomic_write_replaces_contents_without_leaving_temp_files() {
        let temp = tempdir().unwrap();
        let path = temp.path().join("test.txt");
        atomic_write(&path, b"first").await.unwrap();
        atomic_write(&path, b"second").await.unwrap();
        assert_eq!(fs::read_to_string(&path).await.unwrap(), "second");
        let mut entries = fs::read_dir(temp.path()).await.unwrap();
        let mut count = 0;
        while entries.next_entry().await.unwrap().is_some() {
            count += 1;
        }
        assert_eq!(count, 1);
    }

    #[test]
    fn truncation_never_splits_utf8() {
        let (truncated, did_truncate) = truncate_utf8("a界b", 2);
        assert_eq!(truncated, "a");
        assert!(did_truncate);

        let (truncated, did_truncate) = truncate_utf8(&"a界b".repeat(10), 24);
        assert_eq!(truncated, "a\n… [output truncated]");
        assert_eq!(truncated.len(), 24);
        assert!(did_truncate);
    }
}
