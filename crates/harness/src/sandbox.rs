//! Turning a sandbox level into an operating-system sandbox policy.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use harness_sandbox::{NetworkPolicy, SandboxMode, SandboxPolicy};

use crate::cli::SandboxLevel;

/// Credential stores under the home directory that sandboxed commands may
/// neither read nor write.
const PRIVATE_HOME_PATHS: &[&str] = &[
    ".ssh",
    ".aws",
    ".gnupg",
    ".kube",
    ".netrc",
    ".npmrc",
    ".pypirc",
    ".docker/config.json",
    ".config/gh",
    ".config/gcloud",
    ".cargo/credentials.toml",
];

/// The policy for `level`, or `None` when sandboxing is off.
///
/// `home` is where the private credential stores are looked up; only those
/// that exist are named in the policy.
pub fn policy(
    level: SandboxLevel,
    workspace: &Path,
    home: Option<&Path>,
    extra_writable: &[PathBuf],
) -> Result<Option<SandboxPolicy>> {
    let mode = match level {
        SandboxLevel::Off => return Ok(None),
        SandboxLevel::Workspace | SandboxLevel::Strict => SandboxMode::WorkspaceWrite,
        SandboxLevel::ReadOnly => SandboxMode::ReadOnly,
    };
    let mut builder = SandboxPolicy::builder(mode);
    if mode == SandboxMode::WorkspaceWrite {
        builder = builder.writable_root(workspace).writable_roots(extra_writable.iter().cloned());
    }
    builder = builder
        .network(if level == SandboxLevel::Strict {
            NetworkPolicy::Denied
        } else {
            NetworkPolicy::Allowed
        })
        // Committing is ordinary agent work; `strict` keeps hooks and config
        // inside .git beyond a command's reach.
        .allow_git_dir_write(level == SandboxLevel::Workspace);
    for private in private_paths(home) {
        builder = builder.deny_path(private);
    }
    builder.build().map(Some).context("build the sandbox policy")
}

fn private_paths(home: Option<&Path>) -> Vec<PathBuf> {
    let Some(home) = home else { return Vec::new() };
    PRIVATE_HOME_PATHS
        .iter()
        .map(|relative| home.join(relative))
        .filter(|path| path.exists())
        .collect()
}

/// The user's home directory, if the environment names one.
#[must_use]
pub fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")).map(PathBuf::from)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn levels_map_to_modes_network_and_git_access() {
        let workspace = tempfile::tempdir().unwrap();
        // Policies hold canonical paths (macOS temp dirs live behind a symlink).
        let root = &dunce::canonicalize(workspace.path()).unwrap();
        assert!(policy(SandboxLevel::Off, root, None, &[]).unwrap().is_none());

        let open = policy(SandboxLevel::Workspace, root, None, &[]).unwrap().unwrap();
        assert_eq!(open.mode, SandboxMode::WorkspaceWrite);
        assert_eq!(open.writable_roots, std::slice::from_ref(root));
        assert_eq!(open.network, NetworkPolicy::Allowed);
        assert!(open.allow_git_dir_write);

        let strict = policy(SandboxLevel::Strict, root, None, &[]).unwrap().unwrap();
        assert_eq!(strict.network, NetworkPolicy::Denied);
        assert!(!strict.allow_git_dir_write);

        let read_only = policy(SandboxLevel::ReadOnly, root, None, &[]).unwrap().unwrap();
        assert_eq!(read_only.mode, SandboxMode::ReadOnly);
        assert!(read_only.writable_roots.is_empty());
    }

    #[test]
    fn existing_credential_stores_are_denied_and_extra_roots_are_writable() {
        let workspace = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let cache = tempfile::tempdir().unwrap();
        std::fs::create_dir(home.path().join(".ssh")).unwrap();
        std::fs::write(home.path().join(".netrc"), "machine example").unwrap();

        let policy = policy(
            SandboxLevel::Workspace,
            workspace.path(),
            Some(home.path()),
            &[cache.path().to_path_buf()],
        )
        .unwrap()
        .unwrap();
        let home = dunce::canonicalize(home.path()).unwrap();
        let mut denied = policy.denied_paths.clone();
        denied.sort();
        assert_eq!(denied, [home.join(".netrc"), home.join(".ssh")]);
        assert_eq!(policy.writable_roots.len(), 2);
        assert!(policy.writable_roots.contains(&dunce::canonicalize(cache.path()).unwrap()));
    }

    #[test]
    fn an_unusable_writable_root_is_an_error() {
        let workspace = tempfile::tempdir().unwrap();
        let bad = [PathBuf::from("relative/dir")];
        assert!(policy(SandboxLevel::Workspace, workspace.path(), None, &bad).is_err());
    }
}
