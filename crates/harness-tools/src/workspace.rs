use std::{
    path::{Component, Path, PathBuf},
    sync::Arc,
};

use crate::ToolError;

#[derive(Clone, Debug)]
pub struct Workspace {
    root: Arc<PathBuf>,
}

impl Workspace {
    pub fn new(root: impl Into<PathBuf>) -> Result<Self, ToolError> {
        let root = root.into();
        let canonical = dunce::canonicalize(&root).map_err(|error| ToolError::io(&root, error))?;
        if !canonical.is_dir() {
            return Err(ToolError::Denied(format!(
                "workspace is not a directory: {}",
                canonical.display()
            )));
        }
        Ok(Self { root: Arc::new(canonical) })
    }

    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Resolve a user-supplied relative path and verify every existing ancestor.
    /// Absolute paths are rejected so model inputs are unambiguous.
    pub fn resolve(&self, path: impl AsRef<Path>) -> Result<PathBuf, ToolError> {
        let path = path.as_ref();
        if path.as_os_str().is_empty() {
            return Ok(self.root().to_path_buf());
        }
        if path.is_absolute()
            || path.components().any(|component| matches!(component, Component::Prefix(_)))
        {
            return Err(ToolError::OutsideWorkspace(path.to_path_buf()));
        }

        let mut normalized = PathBuf::new();
        for component in path.components() {
            match component {
                Component::CurDir => {}
                Component::Normal(part) => normalized.push(part),
                Component::ParentDir => {
                    if !normalized.pop() {
                        return Err(ToolError::OutsideWorkspace(path.to_path_buf()));
                    }
                }
                Component::RootDir | Component::Prefix(_) => {
                    return Err(ToolError::OutsideWorkspace(path.to_path_buf()));
                }
            }
        }

        let candidate = self.root().join(&normalized);
        self.check_existing_ancestors(&candidate)?;
        Ok(candidate)
    }

    fn check_existing_ancestors(&self, candidate: &Path) -> Result<(), ToolError> {
        let mut existing = candidate;
        while !existing.exists() {
            existing = existing
                .parent()
                .ok_or_else(|| ToolError::OutsideWorkspace(candidate.to_path_buf()))?;
        }
        let canonical =
            dunce::canonicalize(existing).map_err(|error| ToolError::io(existing, error))?;
        if !canonical.starts_with(self.root()) {
            return Err(ToolError::OutsideWorkspace(candidate.to_path_buf()));
        }
        Ok(())
    }

    #[must_use]
    pub fn display_path(&self, path: &Path) -> String {
        path.strip_prefix(self.root()).unwrap_or(path).display().to_string()
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use tempfile::tempdir;

    use super::*;

    #[test]
    fn normalizes_relative_paths_without_leaving_root() {
        let temp = tempdir().unwrap();
        let workspace = Workspace::new(temp.path()).unwrap();
        let path = workspace.resolve("src/../README.md").unwrap();
        assert_eq!(path, workspace.root().join("README.md"));
        assert!(workspace.resolve("../secret").is_err());
        assert!(workspace.resolve("/etc/passwd").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlinks_that_escape_workspace() {
        use std::os::unix::fs::symlink;

        let temp = tempdir().unwrap();
        let outside = tempdir().unwrap();
        let workspace = Workspace::new(temp.path()).unwrap();
        symlink(outside.path(), workspace.root().join("escape")).unwrap();
        assert!(workspace.resolve("escape/file.txt").is_err());
    }

    #[test]
    fn permits_new_files_below_existing_canonical_parent() {
        let temp = tempdir().unwrap();
        let workspace = Workspace::new(temp.path()).unwrap();
        fs::create_dir(workspace.root().join("src")).unwrap();
        let path = workspace.resolve("src/nested/new.rs").unwrap();
        assert!(path.starts_with(workspace.root()));
    }
}
