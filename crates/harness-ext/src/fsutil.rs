//! Bounded, symlink-aware filesystem helpers shared by every loader.

use std::{
    fs,
    io::{self, Read},
    path::{Component, Path, PathBuf},
};

/// Text read from a file under a byte limit.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct BoundedText {
    pub text: String,
    /// Whether the file held more than the limit.
    pub truncated: bool,
}

/// Read at most `limit` bytes of a regular file as UTF-8.
///
/// Truncation never splits a character. A file that is not valid UTF-8 is an
/// `InvalidData` error rather than being decoded lossily, so binary files are
/// never injected into a prompt.
pub(crate) fn read_bounded(path: &Path, limit: usize) -> io::Result<BoundedText> {
    let file = fs::File::open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "not a regular file"));
    }
    let mut bytes = Vec::new();
    file.take(limit as u64 + 1).read_to_end(&mut bytes)?;
    let truncated = bytes.len() > limit;
    bytes.truncate(limit);
    let text = match String::from_utf8(bytes) {
        Ok(text) => text,
        Err(error) => {
            let valid = error.utf8_error().valid_up_to();
            // Only a character cut by the limit is tolerated.
            if !truncated || error.as_bytes().len() - valid >= 4 {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "file is not valid UTF-8"));
            }
            let mut bytes = error.into_bytes();
            bytes.truncate(valid);
            String::from_utf8(bytes).map_err(|_| {
                io::Error::new(io::ErrorKind::InvalidData, "file is not valid UTF-8")
            })?
        }
    };
    Ok(BoundedText { text, truncated })
}

/// Entries of a directory in byte-wise name order, at most `limit` of them.
///
/// A missing directory is an empty listing. The boolean reports whether entries
/// were dropped by the limit.
pub(crate) fn sorted_entries(directory: &Path, limit: usize) -> io::Result<(Vec<PathBuf>, bool)> {
    let reader = match fs::read_dir(directory) {
        Ok(reader) => reader,
        Err(error)
            if matches!(error.kind(), io::ErrorKind::NotFound | io::ErrorKind::NotADirectory) =>
        {
            return Ok((Vec::new(), false));
        }
        Err(error) => return Err(error),
    };
    let mut entries = Vec::new();
    for entry in reader {
        entries.push(entry?.path());
    }
    entries.sort();
    let truncated = entries.len() > limit;
    entries.truncate(limit);
    Ok((entries, truncated))
}

/// Resolve `relative` against `base` and require the result to be an existing
/// path whose canonical form stays inside the canonical `root`.
///
/// Absolute paths and lexical escapes are rejected before touching the
/// filesystem; symlinks that lead outside are rejected after canonicalisation.
pub(crate) fn confine(root: &Path, base: &Path, relative: &str) -> Result<PathBuf, ConfineError> {
    let path = Path::new(relative);
    if relative.is_empty()
        || path.is_absolute()
        || path.components().any(|part| matches!(part, Component::Prefix(_) | Component::RootDir))
    {
        return Err(ConfineError::Outside);
    }
    // Lexical escapes are refused without consulting the filesystem, so the
    // answer never reveals whether an outside path exists.
    let mut lexical = base.to_path_buf();
    for part in path.components() {
        match part {
            Component::ParentDir => {
                lexical.pop();
            }
            Component::Normal(part) => lexical.push(part),
            Component::CurDir | Component::Prefix(_) | Component::RootDir => {}
        }
        if !lexical.starts_with(root) {
            return Err(ConfineError::Outside);
        }
    }
    let root = dunce::canonicalize(root).map_err(ConfineError::Io)?;
    let candidate = dunce::canonicalize(&lexical).map_err(|error| {
        if error.kind() == io::ErrorKind::NotFound {
            ConfineError::NotFound
        } else {
            ConfineError::Io(error)
        }
    })?;
    if candidate.starts_with(&root) { Ok(candidate) } else { Err(ConfineError::Outside) }
}

#[derive(Debug)]
pub(crate) enum ConfineError {
    Outside,
    NotFound,
    Io(io::Error),
}

impl std::fmt::Display for ConfineError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Outside => formatter.write_str("path escapes its allowed root"),
            Self::NotFound => formatter.write_str("file not found"),
            Self::Io(error) => write!(formatter, "{error}"),
        }
    }
}

/// Cut `text` to at most `limit` bytes on a character boundary.
pub(crate) fn truncate_str(text: &str, limit: usize) -> &str {
    if text.len() <= limit {
        return text;
    }
    let mut end = limit;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// Collapse `text` to its first non-empty line, at most `limit` bytes, adding
/// an ellipsis when anything was cut.
pub(crate) fn one_line(text: &str, limit: usize) -> String {
    let line = text.lines().map(str::trim).find(|line| !line.is_empty()).unwrap_or("");
    let collapsed = line.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.len() <= limit {
        return collapsed;
    }
    let mut cut = truncate_str(&collapsed, limit.saturating_sub(3)).trim_end().to_owned();
    cut.push_str("...");
    cut
}

#[cfg(test)]
mod tests {
    use tempfile::tempdir;

    use super::*;

    #[test]
    fn bounded_read_truncates_on_a_character_boundary() {
        let temp = tempdir().unwrap();
        let path = temp.path().join("a.md");
        fs::write(&path, "ab\u{e9}cd").unwrap();
        let read = read_bounded(&path, 3).unwrap();
        assert_eq!(read, BoundedText { text: "ab".into(), truncated: true });
        let read = read_bounded(&path, 64).unwrap();
        assert_eq!(read, BoundedText { text: "ab\u{e9}cd".into(), truncated: false });
    }

    #[test]
    fn bounded_read_rejects_binary_and_directories() {
        let temp = tempdir().unwrap();
        let path = temp.path().join("bin");
        fs::write(&path, [0xff, 0xfe, 0x00, 0x01, 0x02, 0x03, 0x04, 0x05]).unwrap();
        assert_eq!(read_bounded(&path, 4).unwrap_err().kind(), io::ErrorKind::InvalidData);
        assert_eq!(read_bounded(&path, 64).unwrap_err().kind(), io::ErrorKind::InvalidData);
        assert!(read_bounded(temp.path(), 64).is_err());
    }

    #[test]
    fn listing_is_sorted_bounded_and_tolerates_absence() {
        let temp = tempdir().unwrap();
        for name in ["c", "a", "b"] {
            fs::write(temp.path().join(name), "").unwrap();
        }
        let (entries, truncated) = sorted_entries(temp.path(), 2).unwrap();
        assert!(truncated);
        assert_eq!(entries, [temp.path().join("a"), temp.path().join("b")]);
        assert_eq!(sorted_entries(&temp.path().join("missing"), 2).unwrap(), (Vec::new(), false));
    }

    #[test]
    fn confine_rejects_escapes() {
        let temp = tempdir().unwrap();
        let root = temp.path().join("root");
        fs::create_dir_all(root.join("sub")).unwrap();
        fs::write(root.join("ok.md"), "").unwrap();
        fs::write(temp.path().join("secret"), "").unwrap();
        assert!(confine(&root, &root.join("sub"), "../ok.md").is_ok());
        assert!(matches!(confine(&root, &root, "../secret"), Err(ConfineError::Outside)));
        assert!(matches!(confine(&root, &root, "../absent"), Err(ConfineError::Outside)));
        assert!(matches!(
            confine(&root, &root, "sub/../../root/ok.md"),
            Err(ConfineError::Outside)
        ));
        assert!(matches!(confine(&root, &root, "/etc/passwd"), Err(ConfineError::Outside)));
        assert!(matches!(confine(&root, &root, "nope.md"), Err(ConfineError::NotFound)));
        assert!(matches!(confine(&root, &root, ""), Err(ConfineError::Outside)));
    }

    #[cfg(unix)]
    #[test]
    fn confine_rejects_symlink_escapes() {
        let temp = tempdir().unwrap();
        let root = temp.path().join("root");
        fs::create_dir_all(&root).unwrap();
        fs::write(temp.path().join("secret"), "").unwrap();
        std::os::unix::fs::symlink(temp.path().join("secret"), root.join("link")).unwrap();
        assert!(matches!(confine(&root, &root, "link"), Err(ConfineError::Outside)));
    }

    #[test]
    fn one_line_collapses_and_elides() {
        assert_eq!(one_line("\n  first   line \nsecond", 80), "first line");
        assert_eq!(one_line("abcdefghij", 8), "abcde...");
        assert_eq!(one_line("", 8), "");
    }
}
