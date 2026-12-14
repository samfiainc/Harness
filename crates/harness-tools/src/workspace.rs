use std::{
    path::{Component, Path, PathBuf},
    sync::Arc,
};

use crate::{ToolError, glob::relative_display};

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
                Component::Normal(part) => {
                    if cfg!(windows) && is_windows_hazard(&part.to_string_lossy()) {
                        return Err(ToolError::Denied(format!(
                            "`{}` names a device, a data stream, or a file Windows would open \
                             under a different name; choose another path",
                            path.display()
                        )));
                    }
                    normalized.push(part);
                }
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

    /// The path as shown to the model: relative to the workspace root with forward slashes
    /// on every platform, or unchanged when it lies outside the workspace.
    #[must_use]
    pub fn display_path(&self, path: &Path) -> String {
        match path.strip_prefix(self.root()) {
            Ok(relative) => relative_display(relative),
            Err(_) => path.display().to_string(),
        }
    }
}

/// Whether Windows would open something other than a file literally called `name`.
///
/// Win32 path parsing rewrites some names before they reach the file system, so a check made
/// on the name as written says nothing about what is opened:
///
/// * `CON`, `NUL`, `COM1`, `LPT1` and friends are devices in every directory, with any
///   extension (`nul.txt`). Reading `CON` blocks on the console; writing `NUL` discards data.
/// * A trailing dot or space is dropped, so `secret.env.` is `secret.env`.
/// * A colon selects an alternate data stream, so `notes.txt::$DATA` is `notes.txt`.
///
/// On other platforms all of these are ordinary file names, so [`Workspace::resolve`] only
/// applies the check on Windows.
fn is_windows_hazard(name: &str) -> bool {
    if name.contains(':') || name.ends_with(['.', ' ']) {
        return true;
    }
    // Devices are matched on the part before the first dot, ignoring trailing spaces.
    let stem = name.split('.').next().unwrap_or(name).trim_end_matches(' ');
    let stem = stem.to_ascii_uppercase();
    if matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$") {
        return true;
    }
    // COM1-COM9 and LPT1-LPT9, including the superscript digits Windows also accepts.
    ["COM", "LPT"].iter().any(|device| {
        stem.strip_prefix(device).is_some_and(|digit| {
            matches!(digit, "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³")
        })
    })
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
    fn display_paths_are_relative_with_forward_slashes() {
        let temp = tempdir().unwrap();
        let workspace = Workspace::new(temp.path()).unwrap();
        let nested = workspace.root().join("src").join("deep").join("mod.rs");
        assert_eq!(workspace.display_path(&nested), "src/deep/mod.rs");
        assert_eq!(workspace.display_path(workspace.root()), "");

        let outside = tempdir().unwrap();
        let elsewhere = outside.path().join("other.rs");
        assert_eq!(workspace.display_path(&elsewhere), elsewhere.display().to_string());
    }

    #[test]
    fn the_root_never_carries_a_verbatim_prefix() {
        let temp = tempdir().unwrap();
        let workspace = Workspace::new(temp.path()).unwrap();
        assert!(!workspace.root().to_string_lossy().starts_with(r"\\?\"));
        assert!(workspace.root().is_absolute());
    }

    #[test]
    fn recognises_names_windows_would_reinterpret() {
        for name in [
            "CON",
            "con",
            "nul",
            "NUL.txt",
            "aux.tar.gz",
            "prn",
            "COM1",
            "com9.log",
            "LPT3",
            "lpt¹",
            "CONIN$",
            "conout$",
            "nul ",
            "NUL .txt",
            "trailing.",
            "trailing ",
            "notes.txt::$DATA",
            "file:stream",
            "...",
        ] {
            assert!(is_windows_hazard(name), "{name:?} should be refused");
        }
        for name in [
            "console",
            "nullable.rs",
            "com",
            "COM0",
            "com10",
            "lpt",
            "auxiliary",
            "con1",
            ".env",
            ".gitignore",
            "a.b.c",
            "README",
            "pr n",
            "con_fig",
            "名前.txt",
        ] {
            assert!(!is_windows_hazard(name), "{name:?} should be allowed");
        }
    }

    #[cfg(windows)]
    #[test]
    fn rejects_device_names_streams_and_drive_relative_paths() {
        let temp = tempdir().unwrap();
        let workspace = Workspace::new(temp.path()).unwrap();
        for path in [
            "NUL",
            "src/con.txt",
            "notes.txt::$DATA",
            "secret.env.",
            r"C:relative",
            r"C:\abs",
            r"\rooted",
            r"\\server\share\file",
            r"\\?\C:\abs",
            r"\\.\NUL",
        ] {
            assert!(workspace.resolve(path).is_err(), "{path:?} should be refused");
        }
        assert_eq!(
            workspace.resolve(r"src\lib.rs").unwrap(),
            workspace.root().join("src").join("lib.rs")
        );
    }

    #[cfg(not(windows))]
    #[test]
    fn windows_only_names_stay_usable_elsewhere() {
        let temp = tempdir().unwrap();
        let workspace = Workspace::new(temp.path()).unwrap();
        for path in ["aux/build.log", "con.rs", "time:12:00.txt"] {
            assert!(workspace.resolve(path).is_ok(), "{path:?} is an ordinary name here");
        }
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
