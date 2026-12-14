//! Replacing a file with a freshly written one, the last step of every atomic write.

use std::{io, path::Path, thread, time::Duration};

/// Pauses between attempts to replace a file that another process holds open.
const RETRY_DELAYS: [Duration; 5] = [
    Duration::from_millis(10),
    Duration::from_millis(20),
    Duration::from_millis(40),
    Duration::from_millis(80),
    Duration::from_millis(160),
];

/// Move `temporary` over `destination`, replacing it in one step.
///
/// On Unix this is a plain `rename`. On Windows a rename over an existing file fails while
/// another process (an indexer, a virus scanner, an editor) has the destination open
/// without allowing deletion. Such handles are normally closed within milliseconds, so the
/// rename is retried a few times, for at most about 300 ms, before the error is reported.
/// The wait blocks the calling thread; it only ever happens on Windows, on that failure.
///
/// The caller still owns `temporary` when this fails and should remove it.
pub fn replace_file(temporary: &Path, destination: &Path) -> io::Result<()> {
    replace_with(
        || std::fs::rename(temporary, destination),
        |error| cfg!(windows) && is_sharing_conflict(error),
        thread::sleep,
    )
}

/// Whether `error` is what Windows reports for a file someone else currently has open.
fn is_sharing_conflict(error: &io::Error) -> bool {
    const ERROR_ACCESS_DENIED: i32 = 5;
    const ERROR_SHARING_VIOLATION: i32 = 32;
    const ERROR_LOCK_VIOLATION: i32 = 33;
    matches!(
        error.raw_os_error(),
        Some(ERROR_ACCESS_DENIED | ERROR_SHARING_VIOLATION | ERROR_LOCK_VIOLATION)
    )
}

fn replace_with(
    mut rename: impl FnMut() -> io::Result<()>,
    is_transient: impl Fn(&io::Error) -> bool,
    mut wait: impl FnMut(Duration),
) -> io::Result<()> {
    let mut delays = RETRY_DELAYS.iter();
    loop {
        match rename() {
            Ok(()) => return Ok(()),
            Err(error) => match delays.next() {
                Some(delay) if is_transient(&error) => wait(*delay),
                _ => return Err(error),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{cell::Cell, fs};

    use super::*;

    fn scratch(name: &str) -> std::path::PathBuf {
        let directory = std::env::temp_dir()
            .join(format!("harness-core-replace-{}-{name}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&directory).unwrap();
        directory
    }

    #[test]
    fn replaces_an_existing_file_and_consumes_the_temporary() {
        let directory = scratch("replace");
        let (temporary, destination) = (directory.join("new.tmp"), directory.join("state.json"));
        fs::write(&destination, "old").unwrap();
        fs::write(&temporary, "new").unwrap();

        replace_file(&temporary, &destination).unwrap();
        assert_eq!(fs::read_to_string(&destination).unwrap(), "new");
        assert!(!temporary.exists());

        // A destination that does not exist yet is created.
        let fresh = directory.join("fresh.json");
        fs::write(&temporary, "first").unwrap();
        replace_file(&temporary, &fresh).unwrap();
        assert_eq!(fs::read_to_string(&fresh).unwrap(), "first");
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn a_missing_temporary_fails_at_once_and_leaves_the_destination_alone() {
        let directory = scratch("missing");
        let destination = directory.join("state.json");
        fs::write(&destination, "old").unwrap();

        let error = replace_file(&directory.join("absent.tmp"), &destination).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
        assert_eq!(fs::read_to_string(&destination).unwrap(), "old");
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn transient_failures_are_retried_until_the_rename_succeeds() {
        let attempts = Cell::new(0);
        let mut waited = Vec::new();
        let result = replace_with(
            || {
                attempts.set(attempts.get() + 1);
                if attempts.get() < 4 { Err(io::Error::from_raw_os_error(32)) } else { Ok(()) }
            },
            is_sharing_conflict,
            |delay| waited.push(delay),
        );
        assert!(result.is_ok());
        assert_eq!(attempts.get(), 4);
        assert_eq!(waited, RETRY_DELAYS[..3]);
    }

    #[test]
    fn retries_are_bounded_and_report_the_last_error() {
        let attempts = Cell::new(0);
        let mut waited = Duration::ZERO;
        let error = replace_with(
            || {
                attempts.set(attempts.get() + 1);
                Err(io::Error::from_raw_os_error(5))
            },
            is_sharing_conflict,
            |delay| waited += delay,
        )
        .unwrap_err();
        assert_eq!(error.raw_os_error(), Some(5));
        assert_eq!(attempts.get(), RETRY_DELAYS.len() + 1);
        assert!(waited <= Duration::from_millis(400));
    }

    #[test]
    fn other_errors_are_not_retried() {
        let attempts = Cell::new(0);
        let error = replace_with(
            || {
                attempts.set(attempts.get() + 1);
                Err(io::Error::from(io::ErrorKind::NotFound))
            },
            is_sharing_conflict,
            |_| panic!("a permanent error must not wait"),
        )
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
        assert_eq!(attempts.get(), 1);
    }

    #[test]
    fn only_sharing_conflicts_count_as_transient() {
        for code in [5, 32, 33] {
            assert!(is_sharing_conflict(&io::Error::from_raw_os_error(code)));
        }
        assert!(!is_sharing_conflict(&io::Error::from_raw_os_error(2)));
        assert!(!is_sharing_conflict(&io::Error::other("no code")));
    }
}
