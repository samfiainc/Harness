//! Finding the file a bare program name refers to on Windows.

use std::{
    ffi::{OsStr, OsString},
    path::{Path, PathBuf},
};

/// What Windows tries when `PATHEXT` is not set.
const DEFAULT_EXTENSIONS: &str = ".COM;.EXE;.BAT;.CMD";

/// The program to hand to the operating system in order to run `program`.
///
/// Windows process creation only ever appends `.exe` to a bare name, so `npm`, `npx`,
/// `yarn` and every other tool installed as a `.cmd` or `.bat` shim is "not found" even
/// though a shell runs it happily. On Windows this looks the name up the way a shell
/// does, through `PATH` and `PATHEXT`, and returns the full path of the first match. A
/// name that is not found, already has an extension, or contains a directory is returned
/// unchanged, as is every name on other platforms.
#[must_use]
pub fn resolve_program(program: &OsStr) -> OsString {
    if !cfg!(windows) {
        return program.to_owned();
    }
    let directories = std::env::var_os("PATH")
        .map(|path| std::env::split_paths(&path).collect::<Vec<_>>())
        .unwrap_or_default();
    let extensions = std::env::var("PATHEXT").unwrap_or_else(|_| DEFAULT_EXTENSIONS.to_owned());
    let extensions = extensions.split(';').filter(|extension| !extension.is_empty());
    find_program(program, &directories, extensions)
        .map_or_else(|| program.to_owned(), PathBuf::into_os_string)
}

/// The first `directory/program + extension` that is a file, trying every extension in a
/// directory before moving to the next directory.
fn find_program<'a>(
    program: &OsStr,
    directories: &[PathBuf],
    extensions: impl Iterator<Item = &'a str> + Clone,
) -> Option<PathBuf> {
    let name = Path::new(program);
    let is_bare = name.components().count() == 1
        && name.extension().is_none()
        && !program.to_string_lossy().contains(['/', '\\', ':']);
    if !is_bare {
        return None;
    }
    directories.iter().filter(|directory| directory.is_absolute()).find_map(|directory| {
        extensions.clone().find_map(|extension| {
            let mut file = program.to_owned();
            file.push(extension);
            let candidate = directory.join(file);
            candidate.is_file().then_some(candidate)
        })
    })
}

#[cfg(test)]
mod tests {
    use std::fs;

    use tempfile::tempdir;

    use super::*;

    const EXTENSIONS: [&str; 3] = [".EXE", ".BAT", ".CMD"];

    fn find(program: &str, directories: &[PathBuf]) -> Option<PathBuf> {
        find_program(OsStr::new(program), directories, EXTENSIONS.into_iter())
    }

    #[test]
    fn finds_script_shims_that_process_creation_would_miss() {
        let bin = tempdir().unwrap();
        fs::write(bin.path().join("npm.CMD"), "").unwrap();
        let directories = [bin.path().to_path_buf()];
        assert_eq!(find("npm", &directories), Some(bin.path().join("npm.CMD")));
        assert_eq!(find("missing", &directories), None);
    }

    #[test]
    fn earlier_directories_and_earlier_extensions_win() {
        let (first, second) = (tempdir().unwrap(), tempdir().unwrap());
        fs::write(first.path().join("tool.CMD"), "").unwrap();
        fs::write(second.path().join("tool.EXE"), "").unwrap();
        fs::write(second.path().join("tool.BAT"), "").unwrap();
        let both = [first.path().to_path_buf(), second.path().to_path_buf()];
        assert_eq!(find("tool", &both), Some(first.path().join("tool.CMD")));
        assert_eq!(find("tool", &both[1..]), Some(second.path().join("tool.EXE")));
    }

    #[test]
    fn explicit_paths_and_extensions_are_left_to_the_operating_system() {
        let bin = tempdir().unwrap();
        fs::write(bin.path().join("tool.EXE"), "").unwrap();
        fs::write(bin.path().join("tool.exe.EXE"), "").unwrap();
        let directories = [bin.path().to_path_buf()];
        for program in ["tool.exe", "./tool", "bin/tool", r"bin\tool", r"C:tool", ""] {
            assert_eq!(find(program, &directories), None, "{program:?}");
        }
    }

    #[test]
    fn directories_and_relative_path_entries_are_skipped() {
        let bin = tempdir().unwrap();
        fs::create_dir(bin.path().join("tool.EXE")).unwrap();
        fs::write(bin.path().join("tool.CMD"), "").unwrap();
        let directories = [PathBuf::from("relative"), bin.path().to_path_buf()];
        assert_eq!(find("tool", &directories), Some(bin.path().join("tool.CMD")));
    }

    #[cfg(not(windows))]
    #[test]
    fn names_are_untouched_where_the_system_resolves_them_itself() {
        assert_eq!(resolve_program(OsStr::new("npm")), OsString::from("npm"));
    }
}
