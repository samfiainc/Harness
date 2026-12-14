//! Explicit, on-disk storage schema migrations.
//!
//! Legacy records without a `schema_version` field are version 0. Version 1 adds
//! that field without changing the shape of the session or event payload. These
//! functions must run while the corresponding store is not being written to.
//!
//! [`crate::FileSessionStore`] reads records of either version (it ignores the
//! marker) but does not write the marker itself: everything it writes today,
//! including snapshots with `parent_id`, compaction-marker metadata and
//! approval events, is detected as version 0, and a snapshot it rewrites after
//! a migration is version 0 again. `tests/store_migration.rs` pins the current
//! on-disk shape with fixtures and checks that it survives these functions
//! field for field.

use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

use harness_core::{Event, Session};
use serde_json::Value;
use thiserror::Error;

/// The schema version written by these migration primitives.
pub const CURRENT_SCHEMA_VERSION: u64 = 1;
/// The implicit version of records that predate explicit schema versions.
pub const LEGACY_SCHEMA_VERSION: u64 = 0;

static TEMP_FILE_SEQUENCE: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MigrationReport {
    pub path: PathBuf,
    pub previous_version: u64,
    pub current_version: u64,
    pub records_migrated: usize,
    pub backup_path: Option<PathBuf>,
}

impl MigrationReport {
    #[must_use]
    pub fn is_migrated(&self) -> bool {
        self.records_migrated != 0
    }
}

#[derive(Clone, Copy, Debug, Eq, Error, PartialEq)]
pub enum VersionError {
    #[error("storage record must be a JSON object")]
    ExpectedObject,
    #[error("schema_version must be a non-negative integer")]
    InvalidSchemaVersion,
}

/// Detects a record's schema version. Missing versions denote legacy version 0.
///
/// This only inspects the version marker; it does not establish that the record
/// is a valid session or event, or that this build supports the version.
pub fn detect_schema_version(record: &Value) -> Result<u64, VersionError> {
    let object = record.as_object().ok_or(VersionError::ExpectedObject)?;
    match object.get("schema_version") {
        None => Ok(LEGACY_SCHEMA_VERSION),
        Some(version) => version.as_u64().ok_or(VersionError::InvalidSchemaVersion),
    }
}

#[derive(Debug, Error)]
pub enum MigrationError {
    #[error("storage migration failed to {action} {path}: {source}")]
    Io {
        action: &'static str,
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("refusing to overwrite existing migration backup: {0}")]
    BackupExists(PathBuf),
    #[error("malformed JSON in {path} (record {record}): {source}")]
    MalformedJson {
        path: PathBuf,
        record: usize,
        #[source]
        source: serde_json::Error,
    },
    #[error("invalid schema version in {path} (record {record}): {source}")]
    Version {
        path: PathBuf,
        record: usize,
        #[source]
        source: VersionError,
    },
    #[error(
        "storage schema version {found} in {path} (record {record}) is newer than supported version {supported}"
    )]
    UnsupportedVersion { path: PathBuf, record: usize, found: u64, supported: u64 },
    #[error("invalid session snapshot in {path}: {source}")]
    InvalidSession {
        path: PathBuf,
        #[source]
        source: serde_json::Error,
    },
    #[error("invalid event in {path} (record {record}): {source}")]
    InvalidEvent {
        path: PathBuf,
        record: usize,
        #[source]
        source: serde_json::Error,
    },
}

/// Migrates one `session.json` snapshot, creating a byte-for-byte backup first.
///
/// A current snapshot is returned unchanged. Legacy snapshots are validated as
/// [`Session`], marked with the current version, and atomically replaced.
pub fn migrate_session_file(path: impl AsRef<Path>) -> Result<MigrationReport, MigrationError> {
    let path = path.as_ref();
    let bytes = read(path)?;
    let record = parse_json(path, &bytes, 1)?;
    let (record, version) = migrate_record(path, record, 1)?;
    let report = MigrationReport {
        path: path.to_owned(),
        previous_version: version,
        current_version: CURRENT_SCHEMA_VERSION,
        records_migrated: usize::from(version != CURRENT_SCHEMA_VERSION),
        backup_path: None,
    };
    if !report.is_migrated() {
        serde_json::from_value::<Session>(record)
            .map_err(|source| MigrationError::InvalidSession { path: path.to_owned(), source })?;
        return Ok(report);
    }

    serde_json::from_value::<Session>(record.clone())
        .map_err(|source| MigrationError::InvalidSession { path: path.to_owned(), source })?;
    let mut output = serde_json::to_vec_pretty(&record)
        .map_err(|source| MigrationError::InvalidSession { path: path.to_owned(), source })?;
    output.push(b'\n');
    replace_with_backup(path, &output, version)?;
    Ok(MigrationReport { backup_path: Some(backup_path(path, version)), ..report })
}

/// Migrates every record in an `events.jsonl` file as one atomic replacement.
///
/// Mixed legacy and current logs are supported, but any malformed or newer
/// record aborts the entire migration before a backup or output is created.
pub fn migrate_events_file(path: impl AsRef<Path>) -> Result<MigrationReport, MigrationError> {
    let path = path.as_ref();
    let bytes = read(path)?;
    let mut records = Vec::new();
    let mut previous_version = CURRENT_SCHEMA_VERSION;
    let mut records_migrated = 0;

    for (index, line) in bytes.split(|byte| *byte == b'\n').enumerate() {
        if line.is_empty() {
            continue;
        }
        let record_number = index + 1;
        let record = parse_json(path, line, record_number)?;
        let (record, version) = migrate_record(path, record, record_number)?;
        serde_json::from_value::<Event>(record.clone()).map_err(|source| {
            MigrationError::InvalidEvent { path: path.to_owned(), record: record_number, source }
        })?;
        previous_version = previous_version.min(version);
        if version != CURRENT_SCHEMA_VERSION {
            records_migrated += 1;
        }
        records.push(record);
    }

    let report = MigrationReport {
        path: path.to_owned(),
        previous_version,
        current_version: CURRENT_SCHEMA_VERSION,
        records_migrated,
        backup_path: None,
    };
    if !report.is_migrated() {
        return Ok(report);
    }

    let mut output = Vec::new();
    for record in records {
        serde_json::to_writer(&mut output, &record).map_err(|source| {
            MigrationError::InvalidEvent { path: path.to_owned(), record: 1, source }
        })?;
        output.push(b'\n');
    }
    replace_with_backup(path, &output, previous_version)?;
    Ok(MigrationReport { backup_path: Some(backup_path(path, previous_version)), ..report })
}

fn read(path: &Path) -> Result<Vec<u8>, MigrationError> {
    fs::read(path).map_err(|source| MigrationError::Io {
        action: "read",
        path: path.to_owned(),
        source,
    })
}

fn parse_json(path: &Path, bytes: &[u8], record: usize) -> Result<Value, MigrationError> {
    serde_json::from_slice(bytes).map_err(|source| MigrationError::MalformedJson {
        path: path.to_owned(),
        record,
        source,
    })
}

fn migrate_record(
    path: &Path,
    mut record: Value,
    record_number: usize,
) -> Result<(Value, u64), MigrationError> {
    let version = detect_schema_version(&record).map_err(|source| MigrationError::Version {
        path: path.to_owned(),
        record: record_number,
        source,
    })?;
    match version {
        LEGACY_SCHEMA_VERSION => {
            record
                .as_object_mut()
                .expect("version detection established that the record is an object")
                .insert("schema_version".into(), CURRENT_SCHEMA_VERSION.into());
        }
        CURRENT_SCHEMA_VERSION => {}
        found => {
            return Err(MigrationError::UnsupportedVersion {
                path: path.to_owned(),
                record: record_number,
                found,
                supported: CURRENT_SCHEMA_VERSION,
            });
        }
    }
    Ok((record, version))
}

fn backup_path(path: &Path, version: u64) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(format!(".v{version}.backup"));
    PathBuf::from(name)
}

fn replace_with_backup(
    path: &Path,
    output: &[u8],
    previous_version: u64,
) -> Result<(), MigrationError> {
    let backup = backup_path(path, previous_version);
    if backup.try_exists().map_err(|source| MigrationError::Io {
        action: "inspect backup",
        path: backup.clone(),
        source,
    })? {
        return Err(MigrationError::BackupExists(backup));
    }

    // A hard link atomically captures the original inode and cannot overwrite an
    // existing backup. Renaming the new inode leaves the backup bytes untouched.
    fs::hard_link(path, &backup).map_err(|source| {
        if source.kind() == std::io::ErrorKind::AlreadyExists {
            MigrationError::BackupExists(backup.clone())
        } else {
            MigrationError::Io { action: "create backup", path: backup.clone(), source }
        }
    })?;

    let temporary = temporary_path(path);
    let result = write_temporary(path, &temporary, output).and_then(|()| {
        harness_core::replace_file(&temporary, path).map_err(|source| MigrationError::Io {
            action: "replace",
            path: path.to_owned(),
            source,
        })
    });
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}

fn temporary_path(path: &Path) -> PathBuf {
    let sequence = TEMP_FILE_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let mut name = path.as_os_str().to_owned();
    name.push(format!(".{}.{}.migration.tmp", std::process::id(), sequence));
    PathBuf::from(name)
}

fn write_temporary(path: &Path, temporary: &Path, output: &[u8]) -> Result<(), MigrationError> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    let mut file = options.open(temporary).map_err(|source| MigrationError::Io {
        action: "create temporary file",
        path: temporary.to_owned(),
        source,
    })?;
    file.write_all(output).map_err(|source| MigrationError::Io {
        action: "write temporary file",
        path: temporary.to_owned(),
        source,
    })?;
    let permissions = fs::metadata(path)
        .map_err(|source| MigrationError::Io {
            action: "read permissions from",
            path: path.to_owned(),
            source,
        })?
        .permissions();
    fs::set_permissions(temporary, permissions).map_err(|source| MigrationError::Io {
        action: "preserve permissions on",
        path: temporary.to_owned(),
        source,
    })?;
    file.sync_all().map_err(|source| MigrationError::Io {
        action: "sync temporary file",
        path: temporary.to_owned(),
        source,
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use harness_core::{EventKind, FinishReason};
    use serde_json::json;
    use tempfile::tempdir;

    use super::*;

    fn session_json() -> (Session, Vec<u8>) {
        let session = Session::new("/workspace".into(), "mock");
        let mut bytes = serde_json::to_vec_pretty(&session).unwrap();
        bytes.push(b'\n');
        (session, bytes)
    }

    fn event_log_json() -> (Vec<Event>, Vec<u8>) {
        let session_id = harness_core::SessionId::new();
        let events = vec![
            Event::new(session_id, 1, EventKind::RunStarted { model: "mock".into() }),
            Event::new(
                session_id,
                2,
                EventKind::RunFinished {
                    reason: FinishReason::Completed,
                    usage: harness_core::Usage::default(),
                },
            ),
        ];
        let mut bytes = Vec::new();
        for event in &events {
            serde_json::to_writer(&mut bytes, event).unwrap();
            bytes.push(b'\n');
        }
        (events, bytes)
    }

    #[test]
    fn detects_legacy_current_future_and_invalid_versions() {
        assert_eq!(detect_schema_version(&json!({"id": 1})), Ok(LEGACY_SCHEMA_VERSION));
        assert_eq!(
            detect_schema_version(&json!({"schema_version": CURRENT_SCHEMA_VERSION})),
            Ok(CURRENT_SCHEMA_VERSION)
        );
        assert_eq!(detect_schema_version(&json!({"schema_version": 99})), Ok(99));

        for invalid in [
            json!(null),
            json!([]),
            json!({"schema_version": null}),
            json!({"schema_version": -1}),
            json!({"schema_version": 1.5}),
            json!({"schema_version": "1"}),
        ] {
            assert!(detect_schema_version(&invalid).is_err(), "accepted {invalid}");
        }
    }

    #[test]
    fn migrates_current_session_json_and_is_idempotent() {
        let temp = tempdir().unwrap();
        let path = temp.path().join("session.json");
        let (session, original) = session_json();
        fs::write(&path, &original).unwrap();

        let report = migrate_session_file(&path).unwrap();
        assert_eq!(report.previous_version, LEGACY_SCHEMA_VERSION);
        assert_eq!(report.current_version, CURRENT_SCHEMA_VERSION);
        assert_eq!(report.records_migrated, 1);
        assert!(report.is_migrated());

        let backup = report.backup_path.unwrap();
        assert_eq!(fs::read(backup).unwrap(), original);
        let migrated = fs::read(&path).unwrap();
        let value: Value = serde_json::from_slice(&migrated).unwrap();
        assert_eq!(value["schema_version"], CURRENT_SCHEMA_VERSION);
        assert_eq!(serde_json::from_value::<Session>(value).unwrap(), session);

        let second = migrate_session_file(&path).unwrap();
        assert_eq!(second.previous_version, CURRENT_SCHEMA_VERSION);
        assert_eq!(second.records_migrated, 0);
        assert!(!second.is_migrated());
        assert_eq!(second.backup_path, None);
        assert_eq!(fs::read(&path).unwrap(), migrated);
    }

    #[test]
    fn migrates_current_event_json_lines_and_is_idempotent() {
        let temp = tempdir().unwrap();
        let path = temp.path().join("events.jsonl");
        let (events, original) = event_log_json();
        fs::write(&path, &original).unwrap();

        let report = migrate_events_file(&path).unwrap();
        assert_eq!(report.previous_version, LEGACY_SCHEMA_VERSION);
        assert_eq!(report.records_migrated, 2);
        assert_eq!(fs::read(report.backup_path.unwrap()).unwrap(), original);

        let migrated = fs::read(&path).unwrap();
        let decoded = migrated
            .split(|byte| *byte == b'\n')
            .filter(|line| !line.is_empty())
            .map(|line| {
                let value: Value = serde_json::from_slice(line).unwrap();
                assert_eq!(value["schema_version"], CURRENT_SCHEMA_VERSION);
                serde_json::from_value::<Event>(value).unwrap()
            })
            .collect::<Vec<_>>();
        assert_eq!(decoded, events);

        let second = migrate_events_file(&path).unwrap();
        assert_eq!(second.previous_version, CURRENT_SCHEMA_VERSION);
        assert_eq!(second.records_migrated, 0);
        assert_eq!(second.backup_path, None);
        assert_eq!(fs::read(&path).unwrap(), migrated);
    }

    #[test]
    fn current_files_and_empty_event_logs_are_not_rewritten() {
        let temp = tempdir().unwrap();
        let session_path = temp.path().join("session.json");
        let (_, mut session_bytes) = session_json();
        let mut session: Value = serde_json::from_slice(&session_bytes).unwrap();
        session["schema_version"] = CURRENT_SCHEMA_VERSION.into();
        session_bytes = serde_json::to_vec_pretty(&session).unwrap();
        session_bytes.push(b'\n');
        fs::write(&session_path, &session_bytes).unwrap();

        let report = migrate_session_file(&session_path).unwrap();
        assert_eq!(report.records_migrated, 0);
        assert_eq!(report.backup_path, None);
        assert_eq!(fs::read(&session_path).unwrap(), session_bytes);
        assert!(!backup_path(&session_path, LEGACY_SCHEMA_VERSION).exists());

        let events_path = temp.path().join("events.jsonl");
        fs::write(&events_path, b"").unwrap();
        let report = migrate_events_file(&events_path).unwrap();
        assert_eq!(report.previous_version, CURRENT_SCHEMA_VERSION);
        assert_eq!(report.records_migrated, 0);
        assert_eq!(report.backup_path, None);
        assert_eq!(fs::read(&events_path).unwrap(), b"");
    }

    #[test]
    fn migrates_mixed_event_versions_without_downgrading_current_records() {
        let temp = tempdir().unwrap();
        let path = temp.path().join("events.jsonl");
        let (events, _) = event_log_json();
        let current = serde_json::to_vec(&events[0]).unwrap();
        let mut current: Value = serde_json::from_slice(&current).unwrap();
        current["schema_version"] = CURRENT_SCHEMA_VERSION.into();
        let mut original = serde_json::to_vec(&current).unwrap();
        original.push(b'\n');
        original.extend(serde_json::to_vec(&events[1]).unwrap());
        original.push(b'\n');
        fs::write(&path, &original).unwrap();

        let report = migrate_events_file(&path).unwrap();
        assert_eq!(report.previous_version, LEGACY_SCHEMA_VERSION);
        assert_eq!(report.records_migrated, 1);
        assert_eq!(fs::read(report.backup_path.unwrap()).unwrap(), original);
        for line in fs::read(&path).unwrap().split(|byte| *byte == b'\n') {
            if !line.is_empty() {
                let value: Value = serde_json::from_slice(line).unwrap();
                assert_eq!(value["schema_version"], CURRENT_SCHEMA_VERSION);
            }
        }
    }

    #[test]
    fn malformed_session_fails_without_modifying_or_backing_up_input() {
        let temp = tempdir().unwrap();
        let path = temp.path().join("session.json");
        let original = b"{not json\n";
        fs::write(&path, original).unwrap();

        assert!(matches!(
            migrate_session_file(&path),
            Err(MigrationError::MalformedJson { record: 1, .. })
        ));
        assert_eq!(fs::read(&path).unwrap(), original);
        assert!(!backup_path(&path, LEGACY_SCHEMA_VERSION).exists());
    }

    #[test]
    fn malformed_event_aborts_the_whole_log_before_writing() {
        let temp = tempdir().unwrap();
        let path = temp.path().join("events.jsonl");
        let (_, valid) = event_log_json();
        let first_line = valid.split(|byte| *byte == b'\n').next().unwrap();
        let mut original = first_line.to_vec();
        original.extend(b"\n{not json}\n");
        fs::write(&path, &original).unwrap();

        assert!(matches!(
            migrate_events_file(&path),
            Err(MigrationError::MalformedJson { record: 2, .. })
        ));
        assert_eq!(fs::read(&path).unwrap(), original);
        assert!(!backup_path(&path, LEGACY_SCHEMA_VERSION).exists());
    }

    #[test]
    fn invalid_domain_records_fail_even_when_their_json_is_valid() {
        let temp = tempdir().unwrap();
        let session_path = temp.path().join("session.json");
        let session_original = b"{\"schema_version\":1}\n";
        fs::write(&session_path, session_original).unwrap();
        assert!(matches!(
            migrate_session_file(&session_path),
            Err(MigrationError::InvalidSession { .. })
        ));
        assert_eq!(fs::read(&session_path).unwrap(), session_original);

        let events_path = temp.path().join("events.jsonl");
        let events_original = b"{\"schema_version\":1}\n";
        fs::write(&events_path, events_original).unwrap();
        assert!(matches!(
            migrate_events_file(&events_path),
            Err(MigrationError::InvalidEvent { record: 1, .. })
        ));
        assert_eq!(fs::read(&events_path).unwrap(), events_original);
        assert!(!backup_path(&session_path, LEGACY_SCHEMA_VERSION).exists());
        assert!(!backup_path(&events_path, LEGACY_SCHEMA_VERSION).exists());
    }

    #[test]
    fn newer_session_and_event_versions_are_never_silently_downgraded() {
        let temp = tempdir().unwrap();
        let session_path = temp.path().join("session.json");
        let (_, session_bytes) = session_json();
        let mut session: Value = serde_json::from_slice(&session_bytes).unwrap();
        session["schema_version"] = (CURRENT_SCHEMA_VERSION + 1).into();
        let session_original = serde_json::to_vec(&session).unwrap();
        fs::write(&session_path, &session_original).unwrap();
        assert!(matches!(
            migrate_session_file(&session_path),
            Err(MigrationError::UnsupportedVersion {
                found: 2,
                supported: CURRENT_SCHEMA_VERSION,
                ..
            })
        ));
        assert_eq!(fs::read(&session_path).unwrap(), session_original);

        let events_path = temp.path().join("events.jsonl");
        let (events, _) = event_log_json();
        let mut event = serde_json::to_value(&events[0]).unwrap();
        event["schema_version"] = (CURRENT_SCHEMA_VERSION + 1).into();
        let mut events_original = serde_json::to_vec(&events[0]).unwrap();
        events_original.push(b'\n');
        events_original.extend(serde_json::to_vec(&event).unwrap());
        events_original.push(b'\n');
        fs::write(&events_path, &events_original).unwrap();
        assert!(matches!(
            migrate_events_file(&events_path),
            Err(MigrationError::UnsupportedVersion { record: 2, found: 2, .. })
        ));
        assert_eq!(fs::read(&events_path).unwrap(), events_original);
        assert!(!backup_path(&session_path, LEGACY_SCHEMA_VERSION).exists());
        assert!(!backup_path(&events_path, LEGACY_SCHEMA_VERSION).exists());
    }

    #[test]
    fn invalid_version_markers_fail_before_writing() {
        let temp = tempdir().unwrap();
        let path = temp.path().join("session.json");
        let original = b"{\"schema_version\":\"1\"}\n";
        fs::write(&path, original).unwrap();

        assert!(matches!(
            migrate_session_file(&path),
            Err(MigrationError::Version { source: VersionError::InvalidSchemaVersion, .. })
        ));
        assert_eq!(fs::read(&path).unwrap(), original);
        assert!(!backup_path(&path, LEGACY_SCHEMA_VERSION).exists());
    }

    #[test]
    fn existing_backups_are_never_overwritten() {
        let temp = tempdir().unwrap();
        let path = temp.path().join("session.json");
        let (_, original) = session_json();
        fs::write(&path, &original).unwrap();
        let backup = backup_path(&path, LEGACY_SCHEMA_VERSION);
        fs::write(&backup, b"existing backup").unwrap();

        assert!(matches!(
            migrate_session_file(&path),
            Err(MigrationError::BackupExists(error_path)) if error_path == backup
        ));
        assert_eq!(fs::read(&path).unwrap(), original);
        assert_eq!(fs::read(&backup).unwrap(), b"existing backup");
    }
}
