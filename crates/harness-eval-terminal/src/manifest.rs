use std::{
    path::{Path, PathBuf},
    time::Duration,
};

use serde::{Deserialize, Serialize};

use crate::EvalError;

pub const MANIFEST_FILE: &str = "task.yaml";

/// Agent deadline the original Terminal-Bench harness applies when `task.yaml` sets none.
pub const DEFAULT_MAX_AGENT_TIMEOUT_SEC: f64 = 360.0;
/// Test deadline the original Terminal-Bench harness applies when `task.yaml` sets none.
pub const DEFAULT_MAX_TEST_TIMEOUT_SEC: f64 = 60.0;

/// The `task.yaml` of the original Terminal-Bench task format (the `tasks/` directory of
/// `laude-institute/terminal-bench`, used by the `tb` harness and `terminal-bench-core`).
///
/// Field names, and the two timeout defaults, follow the `Task` model in that repository's
/// `terminal_bench/handlers/trial_handler.py`. Unknown fields are ignored so newer metadata does
/// not prevent loading. Terminal-Bench 2.0 uses a different layout: see [`crate::HarborTask`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TaskManifest {
    pub instruction: String,
    #[serde(default)]
    pub author_name: String,
    #[serde(default)]
    pub author_email: String,
    #[serde(default)]
    pub difficulty: String,
    #[serde(default)]
    pub category: String,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub parser_name: String,
    #[serde(default = "default_agent_timeout")]
    pub max_agent_timeout_sec: f64,
    #[serde(default = "default_test_timeout")]
    pub max_test_timeout_sec: f64,
    #[serde(default)]
    pub run_tests_in_same_shell: bool,
}

const fn default_agent_timeout() -> f64 {
    DEFAULT_MAX_AGENT_TIMEOUT_SEC
}

const fn default_test_timeout() -> f64 {
    DEFAULT_MAX_TEST_TIMEOUT_SEC
}

impl TaskManifest {
    pub fn load(path: impl AsRef<Path>) -> Result<Self, EvalError> {
        let path = path.as_ref();
        let bytes = std::fs::read(path).map_err(|error| EvalError::io(path, error))?;
        let manifest: Self = serde_yaml::from_slice(&bytes)
            .map_err(|source| EvalError::Manifest { path: path.to_path_buf(), source })?;
        manifest.validate(path)?;
        Ok(manifest)
    }

    pub fn validate(&self, path: impl AsRef<Path>) -> Result<(), EvalError> {
        let path = path.as_ref();
        if self.instruction.trim().is_empty() {
            return Err(invalid(path, "instruction must not be empty"));
        }
        validate_timeout(path, "max_agent_timeout_sec", self.max_agent_timeout_sec)?;
        validate_timeout(path, "max_test_timeout_sec", self.max_test_timeout_sec)?;
        if self.tags.iter().any(|tag| tag.trim().is_empty()) {
            return Err(invalid(path, "tags must not contain empty values"));
        }
        Ok(())
    }

    #[must_use]
    pub fn agent_timeout(&self) -> Duration {
        duration(self.max_agent_timeout_sec)
    }

    #[must_use]
    pub fn verifier_timeout(&self) -> Duration {
        duration(self.max_test_timeout_sec)
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TerminalBenchTask {
    pub id: String,
    pub root: PathBuf,
    pub manifest: TaskManifest,
}

impl TerminalBenchTask {
    pub fn load(root: impl AsRef<Path>) -> Result<Self, EvalError> {
        let root = root.as_ref();
        let canonical = std::fs::canonicalize(root).map_err(|error| EvalError::io(root, error))?;
        if !canonical.is_dir() {
            return Err(EvalError::io(
                root,
                std::io::Error::new(
                    std::io::ErrorKind::NotADirectory,
                    "task root is not a directory",
                ),
            ));
        }
        let id = canonical
            .file_name()
            .and_then(|name| name.to_str())
            .filter(|name| !name.is_empty())
            .ok_or_else(|| EvalError::NonUtf8TaskId(canonical.clone()))?
            .to_owned();
        let manifest = TaskManifest::load(canonical.join(MANIFEST_FILE))?;
        Ok(Self { id, root: canonical, manifest })
    }

    #[must_use]
    pub fn manifest_path(&self) -> PathBuf {
        self.root.join(MANIFEST_FILE)
    }
}

/// Load every immediate child containing task.yaml, sorted by task ID.
pub fn load_tasks(root: impl AsRef<Path>) -> Result<Vec<TerminalBenchTask>, EvalError> {
    let root = root.as_ref();
    let directories = std::fs::read_dir(root).map_err(|error| EvalError::io(root, error))?;
    let mut task_roots = Vec::new();
    for entry in directories {
        let entry = entry.map_err(|error| EvalError::io(root, error))?;
        let path = entry.path();
        let file_type = entry.file_type().map_err(|error| EvalError::io(&path, error))?;
        if file_type.is_dir() && path.join(MANIFEST_FILE).is_file() {
            task_roots.push(path);
        }
    }
    task_roots.sort();
    task_roots.into_iter().map(TerminalBenchTask::load).collect()
}

fn validate_timeout(path: &Path, field: &str, seconds: f64) -> Result<(), EvalError> {
    if !seconds.is_finite() || seconds <= 0.0 {
        return Err(invalid(path, format!("{field} must be finite and greater than zero")));
    }
    Duration::try_from_secs_f64(seconds)
        .map(|_| ())
        .map_err(|_| invalid(path, format!("{field} exceeds the supported duration")))
}

fn duration(seconds: f64) -> Duration {
    // Loaded manifests are valid; a manually constructed invalid value fails closed.
    Duration::try_from_secs_f64(seconds).unwrap_or(Duration::ZERO)
}

fn invalid(path: &Path, message: impl Into<String>) -> EvalError {
    EvalError::InvalidManifest { path: path.to_path_buf(), message: message.into() }
}

#[cfg(test)]
mod tests {
    use tempfile::tempdir;

    use super::*;

    fn write_manifest(root: &Path, timeouts: &str) {
        std::fs::write(
            root.join(MANIFEST_FILE),
            format!(
                "instruction: Fix the fixture\nauthor_name: Fixture\ndifficulty: easy\ntags: [local]\n{timeouts}\n"
            ),
        )
        .unwrap();
    }

    #[test]
    fn loads_standard_manifest_and_timeout_fractions() {
        let temp = tempdir().unwrap();
        write_manifest(temp.path(), "max_agent_timeout_sec: 1.5\nmax_test_timeout_sec: 0.025");
        let task = TerminalBenchTask::load(temp.path()).unwrap();
        assert_eq!(task.manifest.instruction, "Fix the fixture");
        assert_eq!(task.manifest.agent_timeout(), Duration::from_millis(1500));
        assert_eq!(task.manifest.verifier_timeout(), Duration::from_millis(25));
    }

    #[test]
    fn missing_timeouts_take_the_upstream_defaults_and_bad_ones_are_rejected() {
        let temp = tempdir().unwrap();
        write_manifest(temp.path(), "max_agent_timeout_sec: 1");
        let task = TerminalBenchTask::load(temp.path()).unwrap();
        assert_eq!(task.manifest.agent_timeout(), Duration::from_secs(1));
        assert_eq!(task.manifest.verifier_timeout(), Duration::from_secs(60));
        write_manifest(temp.path(), "");
        let task = TerminalBenchTask::load(temp.path()).unwrap();
        assert_eq!(task.manifest.agent_timeout(), Duration::from_secs(360));

        write_manifest(temp.path(), "max_agent_timeout_sec: 1\nmax_test_timeout_sec: .nan");
        assert!(TerminalBenchTask::load(temp.path()).is_err());
        write_manifest(temp.path(), "max_agent_timeout_sec: 0");
        assert!(TerminalBenchTask::load(temp.path()).is_err());
        write_manifest(temp.path(), "max_test_timeout_sec: -3");
        assert!(TerminalBenchTask::load(temp.path()).is_err());
    }

    #[test]
    fn discovery_skips_plain_directories_and_is_deterministic() {
        let temp = tempdir().unwrap();
        for name in ["z-last", "a-first"] {
            let root = temp.path().join(name);
            std::fs::create_dir(&root).unwrap();
            write_manifest(&root, "max_agent_timeout_sec: 2\nmax_test_timeout_sec: 1");
        }
        std::fs::create_dir(temp.path().join("not-a-task")).unwrap();
        let tasks = load_tasks(temp.path()).unwrap();
        assert_eq!(
            tasks.iter().map(|task| task.id.as_str()).collect::<Vec<_>>(),
            ["a-first", "z-last"]
        );
    }
}
