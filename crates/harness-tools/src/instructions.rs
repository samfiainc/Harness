use std::{
    fs,
    io::Read,
    path::{Path, PathBuf},
};

use crate::{ToolError, Workspace};

/// Maximum number of instruction files returned by one discovery operation.
pub const MAX_INSTRUCTION_FILES: usize = 32;
/// Maximum number of bytes read from any one instruction file.
pub const MAX_INSTRUCTION_FILE_BYTES: usize = 64 * 1024;
/// Maximum combined instruction bytes returned by one discovery operation.
pub const MAX_INSTRUCTION_TOTAL_BYTES: usize = 256 * 1024;

const INSTRUCTION_FILE_NAMES: [&str; 2] = ["AGENTS.md", "HARNESS.md"];

/// One repository instruction file, with its path relative to the workspace root.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct InstructionFile {
    pub path: PathBuf,
    pub contents: String,
    /// Whether this file's contents were cut off by a byte limit.
    pub truncated: bool,
}

/// Instruction files applicable to a target in a workspace.
///
/// Files are ordered from least to most specific: workspace root first and target
/// directory last. Within each directory, `AGENTS.md` precedes `HARNESS.md`.
/// Consumers that merge instructions should therefore give later files precedence.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct RepositoryInstructions {
    pub files: Vec<InstructionFile>,
    /// Whether a file or aggregate limit omitted instruction content.
    pub truncated: bool,
}

#[derive(Clone, Copy)]
struct Limits {
    max_files: usize,
    max_file_bytes: usize,
    max_total_bytes: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_files: MAX_INSTRUCTION_FILES,
            max_file_bytes: MAX_INSTRUCTION_FILE_BYTES,
            max_total_bytes: MAX_INSTRUCTION_TOTAL_BYTES,
        }
    }
}

/// Discover `AGENTS.md` and `HARNESS.md` files applying to a target.
///
/// The target may be a directory or an existing file. For a file, discovery ends
/// at its parent directory. Reads are bounded per file and in aggregate. Symbolic
/// links named as instruction files are ignored rather than followed.
pub fn discover_instructions(
    workspace: &Workspace,
    target: impl AsRef<Path>,
) -> Result<RepositoryInstructions, ToolError> {
    discover_with_limits(workspace, target.as_ref(), Limits::default())
}

fn discover_with_limits(
    workspace: &Workspace,
    target: &Path,
    limits: Limits,
) -> Result<RepositoryInstructions, ToolError> {
    let target = workspace.resolve(target)?;
    let metadata = fs::metadata(&target).map_err(|error| ToolError::io(&target, error))?;
    let target = dunce::canonicalize(&target).map_err(|error| ToolError::io(&target, error))?;
    if !target.starts_with(workspace.root()) {
        return Err(ToolError::OutsideWorkspace(target));
    }
    let target = if metadata.is_file() {
        target.parent().ok_or_else(|| {
            ToolError::Denied(format!("instruction target has no parent: {}", target.display()))
        })?
    } else if metadata.is_dir() {
        target.as_path()
    } else {
        return Err(ToolError::Denied(format!(
            "instruction target is not a file or directory: {}",
            target.display()
        )));
    };

    let relative = target
        .strip_prefix(workspace.root())
        .map_err(|_| ToolError::OutsideWorkspace(target.to_path_buf()))?;
    let mut directories = vec![workspace.root().to_path_buf()];
    let mut directory = workspace.root().to_path_buf();
    for component in relative.components() {
        directory.push(component);
        directories.push(directory.clone());
    }

    let mut discovered = RepositoryInstructions::default();
    let mut total_bytes = 0_usize;
    'directories: for directory in directories {
        for name in INSTRUCTION_FILE_NAMES {
            let path = directory.join(name);
            let metadata = match fs::symlink_metadata(&path) {
                Ok(metadata) => metadata,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => return Err(ToolError::io(&path, error)),
            };
            if !metadata.file_type().is_file() {
                continue;
            }
            if discovered.files.len() == limits.max_files {
                discovered.truncated = true;
                break 'directories;
            }
            let remaining = limits.max_total_bytes.saturating_sub(total_bytes);
            if remaining == 0 {
                discovered.truncated = true;
                break 'directories;
            }

            let file =
                read_instruction(workspace.root(), &path, limits.max_file_bytes.min(remaining))?;
            total_bytes += file.contents.len();
            discovered.truncated |= file.truncated;
            discovered.files.push(file);
        }
    }
    Ok(discovered)
}

fn read_instruction(root: &Path, path: &Path, limit: usize) -> Result<InstructionFile, ToolError> {
    let file = fs::File::open(path).map_err(|error| ToolError::io(path, error))?;
    let mut bytes = Vec::new();
    file.take(limit as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| ToolError::io(path, error))?;
    let truncated = bytes.len() > limit;
    bytes.truncate(limit);

    let contents = match String::from_utf8(bytes) {
        Ok(contents) => contents,
        Err(error) if truncated && error.utf8_error().error_len().is_none() => {
            let valid = error.utf8_error().valid_up_to();
            String::from_utf8(error.into_bytes()[..valid].to_vec())
                .expect("the valid UTF-8 prefix must decode")
        }
        Err(_) => {
            return Err(ToolError::Denied(format!(
                "instruction file is not valid UTF-8: {}",
                path.display()
            )));
        }
    };
    let path = path.strip_prefix(root).unwrap_or(path).to_path_buf();
    Ok(InstructionFile { path, contents, truncated })
}

#[cfg(test)]
mod tests {
    use tempfile::tempdir;

    use super::*;

    fn discover(
        workspace: &Workspace,
        target: &Path,
        max_files: usize,
        max_file_bytes: usize,
        max_total_bytes: usize,
    ) -> Result<RepositoryInstructions, ToolError> {
        discover_with_limits(
            workspace,
            target,
            Limits { max_files, max_file_bytes, max_total_bytes },
        )
    }

    #[test]
    fn orders_instructions_from_general_to_specific_for_file_targets() {
        let temp = tempdir().unwrap();
        let nested = temp.path().join("src/nested");
        fs::create_dir_all(&nested).unwrap();
        fs::write(temp.path().join("AGENTS.md"), "root agents").unwrap();
        fs::write(temp.path().join("HARNESS.md"), "root harness").unwrap();
        fs::write(temp.path().join("src/AGENTS.md"), "source agents").unwrap();
        fs::write(nested.join("HARNESS.md"), "nested harness").unwrap();
        fs::write(nested.join("main.rs"), "fn main() {}\n").unwrap();
        fs::create_dir(nested.join("unrelated")).unwrap();
        fs::write(nested.join("unrelated/AGENTS.md"), "not applicable").unwrap();
        let workspace = Workspace::new(temp.path()).unwrap();

        let result = discover_instructions(&workspace, "src/nested/main.rs").unwrap();

        let paths = result.files.iter().map(|file| file.path.as_path()).collect::<Vec<_>>();
        assert_eq!(
            paths,
            [
                Path::new("AGENTS.md"),
                Path::new("HARNESS.md"),
                Path::new("src/AGENTS.md"),
                Path::new("src/nested/HARNESS.md"),
            ]
        );
        assert_eq!(result.files[2].contents, "source agents");
        assert!(!result.truncated);
        assert!(result.files.iter().all(|file| !file.truncated));
    }

    #[test]
    fn enforces_file_count_in_precedence_order() {
        let temp = tempdir().unwrap();
        fs::create_dir(temp.path().join("src")).unwrap();
        fs::write(temp.path().join("AGENTS.md"), "root agents").unwrap();
        fs::write(temp.path().join("HARNESS.md"), "root harness").unwrap();
        fs::write(temp.path().join("src/AGENTS.md"), "source agents").unwrap();
        let workspace = Workspace::new(temp.path()).unwrap();

        let result = discover(&workspace, Path::new("src"), 2, 100, 100).unwrap();

        assert_eq!(result.files.len(), 2);
        assert_eq!(result.files[0].path, Path::new("AGENTS.md"));
        assert_eq!(result.files[1].path, Path::new("HARNESS.md"));
        assert!(result.truncated);
    }

    #[test]
    fn truncates_at_utf8_boundaries() {
        let temp = tempdir().unwrap();
        fs::write(temp.path().join("AGENTS.md"), "a界bc").unwrap();
        let workspace = Workspace::new(temp.path()).unwrap();

        let result = discover(&workspace, Path::new(""), 1, 3, 100).unwrap();

        assert_eq!(result.files[0].contents, "a");
        assert!(result.files[0].truncated);
        assert!(result.truncated);
    }

    #[test]
    fn enforces_the_aggregate_byte_budget() {
        let temp = tempdir().unwrap();
        fs::write(temp.path().join("AGENTS.md"), "abcdef").unwrap();
        fs::write(temp.path().join("HARNESS.md"), "123456").unwrap();
        let workspace = Workspace::new(temp.path()).unwrap();

        let result = discover(&workspace, Path::new(""), 2, 4, 6).unwrap();

        assert_eq!(result.files[0].contents, "abcd");
        assert_eq!(result.files[1].contents, "12");
        assert_eq!(result.files.iter().map(|file| file.contents.len()).sum::<usize>(), 6);
        assert!(result.files.iter().all(|file| file.truncated));
        assert!(result.truncated);
    }

    #[test]
    fn exact_limits_do_not_report_truncation() {
        let temp = tempdir().unwrap();
        fs::write(temp.path().join("AGENTS.md"), "abc").unwrap();
        fs::write(temp.path().join("HARNESS.md"), "de").unwrap();
        let workspace = Workspace::new(temp.path()).unwrap();

        let result = discover(&workspace, Path::new(""), 2, 3, 5).unwrap();

        assert_eq!(result.files.len(), 2);
        assert_eq!(result.files[0].contents, "abc");
        assert_eq!(result.files[1].contents, "de");
        assert!(!result.truncated);
        assert!(result.files.iter().all(|file| !file.truncated));
    }

    #[test]
    fn rejects_invalid_utf8_instruction_files() {
        let temp = tempdir().unwrap();
        fs::write(temp.path().join("HARNESS.md"), [0xff, 0xfe]).unwrap();
        let workspace = Workspace::new(temp.path()).unwrap();

        let error = discover_instructions(&workspace, "").unwrap_err();

        assert!(matches!(error, ToolError::Denied(message) if message.contains("not valid UTF-8")));
    }

    #[cfg(unix)]
    #[test]
    fn resolves_internal_target_symlinks_to_canonical_paths() {
        use std::os::unix::fs::symlink;

        let temp = tempdir().unwrap();
        fs::create_dir_all(temp.path().join("actual/nested")).unwrap();
        fs::write(temp.path().join("actual/AGENTS.md"), "actual").unwrap();
        fs::write(temp.path().join("actual/nested/HARNESS.md"), "nested").unwrap();
        symlink(temp.path().join("actual/nested"), temp.path().join("linked")).unwrap();
        let workspace = Workspace::new(temp.path()).unwrap();

        let result = discover_instructions(&workspace, "linked").unwrap();

        let paths = result.files.iter().map(|file| file.path.as_path()).collect::<Vec<_>>();
        assert_eq!(paths, [Path::new("actual/AGENTS.md"), Path::new("actual/nested/HARNESS.md")]);
    }

    #[cfg(unix)]
    #[test]
    fn ignores_instruction_symlinks_and_rejects_escaping_targets() {
        use std::os::unix::fs::symlink;

        let temp = tempdir().unwrap();
        let outside = tempdir().unwrap();
        fs::write(outside.path().join("HARNESS.md"), "outside secret").unwrap();
        fs::write(temp.path().join("AGENTS.md"), "inside").unwrap();
        symlink(outside.path().join("HARNESS.md"), temp.path().join("HARNESS.md")).unwrap();
        symlink(outside.path(), temp.path().join("escape")).unwrap();
        let workspace = Workspace::new(temp.path()).unwrap();

        let result = discover_instructions(&workspace, "").unwrap();

        assert_eq!(result.files.len(), 1);
        assert_eq!(result.files[0].contents, "inside");
        assert!(matches!(
            discover_instructions(&workspace, "escape"),
            Err(ToolError::OutsideWorkspace(_))
        ));
        assert!(discover_instructions(&workspace, "../outside").is_err());
    }
}
