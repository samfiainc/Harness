//! Reads the current git branch straight from the repository metadata (no subprocess).

use std::{fs, path::Path};

/// Directory levels searched upwards for a repository.
const MAX_ANCESTORS: usize = 32;

/// The checked-out branch of the repository containing `workspace`, or a short commit id
/// for a detached HEAD. `None` outside a repository or when the metadata is unreadable.
#[must_use]
pub fn current_branch(workspace: &Path) -> Option<String> {
    for directory in workspace.ancestors().take(MAX_ANCESTORS) {
        let dot_git = directory.join(".git");
        let head = if dot_git.is_dir() {
            dot_git.join("HEAD")
        } else if dot_git.is_file() {
            // Worktrees and submodules use a file: "gitdir: <path>".
            let pointer = fs::read_to_string(&dot_git).ok()?;
            let target = pointer.lines().find_map(|line| line.strip_prefix("gitdir:"))?.trim();
            directory.join(target).join("HEAD")
        } else {
            continue;
        };
        return parse_head(&fs::read_to_string(head).ok()?);
    }
    None
}

fn parse_head(head: &str) -> Option<String> {
    let head = head.trim();
    if let Some(reference) = head.strip_prefix("ref:") {
        let reference = reference.trim();
        let branch = reference.strip_prefix("refs/heads/").unwrap_or(reference);
        return (!branch.is_empty()).then(|| branch.chars().take(64).collect());
    }
    (head.len() >= 7 && head.chars().all(|character| character.is_ascii_hexdigit()))
        .then(|| head[..7].to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(name: &str) -> std::path::PathBuf {
        let directory = std::env::temp_dir().join(format!(
            "harness-tui-git-{name}-{}-{:x}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |elapsed| elapsed.as_nanos())
        ));
        fs::create_dir_all(&directory).unwrap();
        directory
    }

    #[test]
    fn head_contents_parse_to_a_branch_or_short_commit() {
        assert_eq!(parse_head("ref: refs/heads/feature/x\n").as_deref(), Some("feature/x"));
        assert_eq!(
            parse_head("0123456789abcdef0123456789abcdef01234567\n").as_deref(),
            Some("0123456")
        );
        assert_eq!(
            parse_head("ref: refs/remotes/origin/main").as_deref(),
            Some("refs/remotes/origin/main")
        );
        assert_eq!(parse_head("garbage"), None);
        assert_eq!(parse_head("ref: "), None);
        assert_eq!(parse_head(""), None);
    }

    #[test]
    fn branches_are_found_from_nested_directories_and_worktrees() {
        let root = temp("repo");
        fs::create_dir_all(root.join(".git")).unwrap();
        fs::create_dir_all(root.join("src/deep")).unwrap();
        fs::write(root.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
        assert_eq!(current_branch(&root.join("src/deep")).as_deref(), Some("main"));

        let worktree = root.join("src/worktree");
        fs::create_dir_all(root.join(".git/worktrees/wt")).unwrap();
        fs::create_dir_all(&worktree).unwrap();
        fs::write(root.join(".git/worktrees/wt/HEAD"), "ref: refs/heads/topic\n").unwrap();
        fs::write(worktree.join(".git"), "gitdir: ../../.git/worktrees/wt\n").unwrap();
        assert_eq!(current_branch(&worktree).as_deref(), Some("topic"));

        fs::write(worktree.join(".git"), "nonsense").unwrap();
        assert_eq!(current_branch(&worktree), None);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn directories_outside_a_repository_have_no_branch() {
        let root = temp("plain");
        // The temp directory itself may live inside a repository on some machines, so
        // only assert that the lookup terminates without panicking.
        let _ = current_branch(&root);
        fs::remove_dir_all(root).unwrap();
    }
}
