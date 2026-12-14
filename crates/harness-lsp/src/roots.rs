//! Project-root detection for language servers.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// Which marker-bearing ancestor becomes a server's project root.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RootStrategy {
    /// The closest ancestor that contains a marker (one server per package).
    #[default]
    Nearest,
    /// The furthest ancestor that contains a marker, so a multi-package
    /// workspace (for example a Cargo workspace) shares a single server.
    Outermost,
}

/// Find the project root for `file`.
///
/// Ancestors of `file` are searched for any of `markers`, never looking above
/// `workspace_root`. When no marker is found — or `file` is not inside
/// `workspace_root` — the workspace root itself is returned, so the result is
/// always within the workspace.
#[must_use]
pub fn find_root(
    file: &Path,
    markers: &[String],
    strategy: RootStrategy,
    workspace_root: &Path,
) -> PathBuf {
    if !file.starts_with(workspace_root) {
        return workspace_root.to_path_buf();
    }
    let mut found = None;
    for directory in file.ancestors().skip(1) {
        if !directory.starts_with(workspace_root) {
            break;
        }
        if markers.iter().any(|marker| has_marker(directory, marker)) {
            found = Some(directory.to_path_buf());
            if strategy == RootStrategy::Nearest {
                break;
            }
        }
        if directory == workspace_root {
            break;
        }
    }
    found.unwrap_or_else(|| workspace_root.to_path_buf())
}

fn has_marker(directory: &Path, marker: &str) -> bool {
    // Markers are plain file or directory names; anything path-like could
    // probe outside the directory being tested.
    if marker.is_empty() || marker.contains(['/', '\\']) || marker == ".." {
        return false;
    }
    directory.join(marker).symlink_metadata().is_ok()
}

#[cfg(test)]
mod tests {
    use std::fs;

    use tempfile::tempdir;

    use super::*;

    fn markers(names: &[&str]) -> Vec<String> {
        names.iter().map(|name| (*name).to_owned()).collect()
    }

    #[test]
    fn nearest_marker_wins_by_default() {
        let temp = tempdir().unwrap();
        let root = temp.path();
        fs::create_dir_all(root.join("packages/app/src")).unwrap();
        fs::write(root.join("package.json"), "{}").unwrap();
        fs::write(root.join("packages/app/package.json"), "{}").unwrap();
        let file = root.join("packages/app/src/index.ts");

        let found = find_root(&file, &markers(&["package.json"]), RootStrategy::Nearest, root);
        assert_eq!(found, root.join("packages/app"));
    }

    #[test]
    fn outermost_strategy_prefers_the_enclosing_workspace() {
        let temp = tempdir().unwrap();
        let root = temp.path();
        fs::create_dir_all(root.join("crates/core/src")).unwrap();
        fs::write(root.join("Cargo.toml"), "[workspace]").unwrap();
        fs::write(root.join("crates/core/Cargo.toml"), "[package]").unwrap();
        let file = root.join("crates/core/src/lib.rs");

        let found = find_root(&file, &markers(&["Cargo.toml"]), RootStrategy::Outermost, root);
        assert_eq!(found, root);
    }

    #[test]
    fn search_never_escapes_the_workspace_root() {
        let temp = tempdir().unwrap();
        let outer = temp.path();
        let workspace = outer.join("workspace");
        fs::create_dir_all(workspace.join("src")).unwrap();
        fs::write(outer.join("go.mod"), "module outer").unwrap();
        let file = workspace.join("src/main.go");

        for strategy in [RootStrategy::Nearest, RootStrategy::Outermost] {
            assert_eq!(find_root(&file, &markers(&["go.mod"]), strategy, &workspace), workspace);
        }
    }

    #[test]
    fn falls_back_to_workspace_root_without_markers_or_for_outside_files() {
        let temp = tempdir().unwrap();
        let root = temp.path().join("ws");
        fs::create_dir_all(root.join("a/b")).unwrap();
        let inside = root.join("a/b/file.py");
        assert_eq!(
            find_root(&inside, &markers(&["pyproject.toml"]), RootStrategy::Nearest, &root),
            root
        );
        assert_eq!(find_root(&inside, &[], RootStrategy::Nearest, &root), root);

        let outside = temp.path().join("elsewhere/file.py");
        fs::create_dir_all(outside.parent().unwrap()).unwrap();
        fs::write(outside.parent().unwrap().join("pyproject.toml"), "").unwrap();
        assert_eq!(
            find_root(&outside, &markers(&["pyproject.toml"]), RootStrategy::Nearest, &root),
            root
        );
    }

    #[test]
    fn directory_markers_count_and_path_like_markers_are_ignored() {
        let temp = tempdir().unwrap();
        let root = temp.path();
        fs::create_dir_all(root.join("pkg/.git")).unwrap();
        fs::create_dir_all(root.join("pkg/src")).unwrap();
        fs::write(root.join("secret.txt"), "").unwrap();
        let file = root.join("pkg/src/main.c");

        assert_eq!(
            find_root(&file, &markers(&[".git"]), RootStrategy::Nearest, root),
            root.join("pkg")
        );
        // `../secret.txt` exists relative to pkg/, but must not be honoured.
        assert_eq!(
            find_root(&file, &markers(&["../secret.txt", ""]), RootStrategy::Nearest, root),
            root
        );
    }

    #[test]
    fn a_marker_in_the_workspace_root_itself_is_found() {
        let temp = tempdir().unwrap();
        let root = temp.path();
        fs::write(root.join("build.zig"), "").unwrap();
        let file = root.join("main.zig");
        assert_eq!(find_root(&file, &markers(&["build.zig"]), RootStrategy::Nearest, root), root);
    }
}
