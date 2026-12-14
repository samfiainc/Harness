//! Agent task suites: the runner's task type and its on-disk layout.
//!
//! ```text
//! <suite>/suite.json                 name, defaults
//! <suite>/tasks/<id>/task.json       prompt, workspace source, verifier
//! <suite>/tasks/<id>/fixture/...     starting files (when the source is a fixture)
//! <suite>/tasks/<id>/reference.json  optional scripted reference solution
//! ```
//!
//! Benchmark adapters build [`TaskSpec`] values directly instead of loading
//! them from disk.

use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::{
    EvalError, ManifestDescriptor, Verifier, WorkspaceSource,
    manifest::{validate_component, validate_relative_path},
};

pub const SUITE_SCHEMA_VERSION: u32 = 1;
pub const TASK_SCHEMA_VERSION: u32 = 1;
pub const SUITE_MANIFEST_FILE: &str = "suite.json";
pub const TASK_MANIFEST_FILE: &str = "task.json";
pub const TASKS_DIRECTORY: &str = "tasks";
const DEFAULT_TASK_TIMEOUT_MS: u64 = 300_000;
const KIND: &str = "task";

/// One thing to ask the agent to do, and how to check that it did.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TaskSpec {
    pub schema_version: u32,
    /// A portable path component, unique within the suite.
    pub id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub title: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub category: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    /// The instruction given to the agent, verbatim.
    pub prompt: String,
    #[serde(default)]
    pub workspace: WorkspaceSource,
    /// Programs that must be on `PATH` for the task to be attempted and
    /// verified (for example `cargo`). When one is missing the task is
    /// skipped with a reason instead of being counted as a failure.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub requires: Vec<String>,
    /// Deadline for the agent. Falls back to the suite default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
    pub verifier: Verifier,
    /// A scripted reference solution (see [`crate::ReferenceScript`]),
    /// relative to the task directory.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reference_script: Option<PathBuf>,
    /// The directory relative paths are resolved against. Set by the loader;
    /// adapters set it to wherever their paths are rooted.
    #[serde(skip)]
    pub root: PathBuf,
}

/// Suite-wide settings stored in `suite.json`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SuiteManifest {
    pub schema_version: u32,
    pub name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    /// Agent deadline for tasks that do not set their own.
    #[serde(default = "default_task_timeout_ms")]
    pub default_timeout_ms: u64,
    /// A caveat printed at the top of every report for this suite, for
    /// example that passing means only "produced a patch".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// A validated set of tasks.
#[derive(Clone, Debug, PartialEq)]
pub struct Suite {
    pub manifest: SuiteManifest,
    /// Sorted by id.
    pub tasks: Vec<TaskSpec>,
}

impl TaskSpec {
    /// Load `<directory>/task.json`. The task id must equal the directory
    /// name, and every path in the manifest must stay inside the directory.
    pub fn load(directory: impl AsRef<Path>) -> Result<Self, EvalError> {
        let directory = directory.as_ref();
        let path = directory.join(TASK_MANIFEST_FILE);
        let bytes = std::fs::read(&path).map_err(|error| EvalError::io(&path, error))?;
        let mut task: Self =
            serde_json::from_slice(&bytes).map_err(|error| EvalError::json(&path, error))?;
        task.root =
            std::path::absolute(directory).map_err(|error| EvalError::io(directory, error))?;
        task.validate().and_then(|()| task.validate_on_disk()).map_err(|error| match error {
            EvalError::Invalid { kind, message } => {
                EvalError::Invalid { kind, message: format!("{}: {message}", path.display()) }
            }
            other => other,
        })?;
        Ok(task)
    }

    /// Check the task's structure without touching the filesystem.
    pub fn validate(&self) -> Result<(), EvalError> {
        if self.schema_version != TASK_SCHEMA_VERSION {
            return Err(EvalError::UnsupportedSchema {
                kind: KIND,
                expected: TASK_SCHEMA_VERSION,
                found: self.schema_version,
            });
        }
        validate_component(&self.id, "task id")?;
        if self.prompt.trim().is_empty() {
            return Err(EvalError::invalid(
                KIND,
                format!("task {:?} has an empty prompt", self.id),
            ));
        }
        if self.timeout_ms == Some(0) {
            return Err(EvalError::invalid(KIND, "timeout_ms must be greater than zero"));
        }
        for program in &self.requires {
            let plain = !program.is_empty()
                && program.bytes().all(|byte| {
                    byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-' | b'+')
                });
            if !plain {
                return Err(EvalError::invalid(
                    KIND,
                    format!("requirement {program:?} must be a plain program name"),
                ));
            }
        }
        self.workspace.validate(false)?;
        self.verifier.validate()
    }

    /// The stricter rules for manifests loaded from a suite directory.
    fn validate_on_disk(&self) -> Result<(), EvalError> {
        let directory_name = self.root.file_name().and_then(|name| name.to_str());
        if directory_name != Some(self.id.as_str()) {
            return Err(EvalError::invalid(
                KIND,
                format!("id {:?} does not match its directory name", self.id),
            ));
        }
        // A `git` source names an external local repository; everything else
        // must live inside the task directory.
        if !matches!(self.workspace, WorkspaceSource::Git { .. }) {
            self.workspace.validate(true)?;
        }
        if let Some(script) = &self.reference_script {
            validate_relative_path(script, "reference_script")?;
        }
        Ok(())
    }

    /// The absolute path of the reference script, when the task has one.
    #[must_use]
    pub fn reference_script_path(&self) -> Option<PathBuf> {
        self.reference_script.as_ref().map(|script| self.root.join(script))
    }

    /// Required programs that are not on `PATH`, in a stable order.
    ///
    /// `git` is always required: the runner snapshots and diffs every
    /// workspace with it, whatever the task's own source is.
    #[must_use]
    pub fn missing_requirements(&self) -> Vec<String> {
        let mut required: BTreeSet<&str> = self.requires.iter().map(String::as_str).collect();
        required.insert("git");
        required.extend(self.workspace.required_programs());
        required
            .into_iter()
            .filter(|program| find_program(program).is_none())
            .map(str::to_owned)
            .collect()
    }

    /// A SHA-256 over the task definition and the files its workspace is
    /// built from. A resumed run reuses a stored attempt only when this
    /// still matches, so editing a task invalidates its old results.
    pub fn fingerprint(&self) -> Result<String, EvalError> {
        let mut hasher = Sha256::new();
        let definition =
            serde_json::to_vec(self).map_err(|error| EvalError::json(&self.root, error))?;
        hash_field(&mut hasher, b"task", &definition);
        match &self.workspace {
            WorkspaceSource::Empty => {}
            WorkspaceSource::Fixture { path, .. } => hash_tree(&mut hasher, &self.root.join(path))?,
            WorkspaceSource::Tarball { path } | WorkspaceSource::Patch { path } => {
                let path = self.root.join(path);
                let bytes = std::fs::read(&path).map_err(|error| EvalError::io(&path, error))?;
                hash_field(&mut hasher, b"file", &bytes);
            }
            // The commit already identifies the content.
            WorkspaceSource::Git { .. } => {}
        }
        Ok(hex(&hasher.finalize()))
    }
}

impl SuiteManifest {
    #[must_use]
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            schema_version: SUITE_SCHEMA_VERSION,
            name: name.into(),
            description: String::new(),
            default_timeout_ms: DEFAULT_TASK_TIMEOUT_MS,
            note: None,
        }
    }

    pub fn validate(&self) -> Result<(), EvalError> {
        if self.schema_version != SUITE_SCHEMA_VERSION {
            return Err(EvalError::UnsupportedSchema {
                kind: "suite",
                expected: SUITE_SCHEMA_VERSION,
                found: self.schema_version,
            });
        }
        if self.name.trim().is_empty() {
            return Err(EvalError::invalid("suite", "name must not be empty"));
        }
        if self.default_timeout_ms == 0 {
            return Err(EvalError::invalid(
                "suite",
                "default_timeout_ms must be greater than zero",
            ));
        }
        Ok(())
    }
}

impl Suite {
    /// Build a suite from tasks an adapter produced.
    pub fn new(manifest: SuiteManifest, mut tasks: Vec<TaskSpec>) -> Result<Self, EvalError> {
        manifest.validate()?;
        tasks.sort_by(|left, right| left.id.cmp(&right.id));
        let mut ids = BTreeSet::new();
        for task in &tasks {
            task.validate()?;
            if !ids.insert(task.id.as_str()) {
                return Err(EvalError::invalid(
                    "suite",
                    format!("duplicate task id {:?}", task.id),
                ));
            }
        }
        if tasks.is_empty() {
            return Err(EvalError::invalid("suite", "a suite needs at least one task"));
        }
        Ok(Self { manifest, tasks })
    }

    /// Load `<directory>/suite.json` and every `<directory>/tasks/*/task.json`.
    pub fn load(directory: impl AsRef<Path>) -> Result<Self, EvalError> {
        let directory = directory.as_ref();
        let path = directory.join(SUITE_MANIFEST_FILE);
        let bytes = std::fs::read(&path).map_err(|error| EvalError::io(&path, error))?;
        let manifest: SuiteManifest =
            serde_json::from_slice(&bytes).map_err(|error| EvalError::json(&path, error))?;
        let tasks_directory = directory.join(TASKS_DIRECTORY);
        let entries = std::fs::read_dir(&tasks_directory)
            .map_err(|error| EvalError::io(&tasks_directory, error))?;
        let mut tasks = Vec::new();
        for entry in entries {
            let entry = entry.map_err(|error| EvalError::io(&tasks_directory, error))?;
            let task_directory = entry.path();
            if task_directory.join(TASK_MANIFEST_FILE).is_file() {
                tasks.push(TaskSpec::load(&task_directory)?);
            }
        }
        Self::new(manifest, tasks)
    }

    /// The identity recorded in results so two runs can be compared.
    #[must_use]
    pub fn descriptor(&self) -> ManifestDescriptor {
        ManifestDescriptor {
            schema_version: self.manifest.schema_version,
            name: self.manifest.name.clone(),
        }
    }

    #[must_use]
    pub fn task(&self, id: &str) -> Option<&TaskSpec> {
        self.tasks.iter().find(|task| task.id == id)
    }
}

/// Find an executable named `program` on `PATH`.
#[must_use]
pub fn find_program(program: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    let extensions: Vec<String> = if cfg!(windows) {
        std::env::var("PATHEXT")
            .unwrap_or_else(|_| ".EXE;.CMD;.BAT".to_owned())
            .split(';')
            .map(str::to_owned)
            .collect()
    } else {
        vec![String::new()]
    };
    std::env::split_paths(&path).find_map(|directory| {
        extensions.iter().find_map(|extension| {
            let candidate = directory.join(format!("{program}{extension}"));
            is_executable(&candidate).then_some(candidate)
        })
    })
}

#[cfg(unix)]
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path)
        .is_ok_and(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn is_executable(path: &Path) -> bool {
    path.is_file()
}

/// Length-prefix each field so adjacent fields cannot be confused.
fn hash_field(hasher: &mut Sha256, label: &[u8], bytes: &[u8]) {
    hasher.update(label);
    hasher.update((bytes.len() as u64).to_le_bytes());
    hasher.update(bytes);
}

/// Hash a directory tree: sorted relative paths, link targets and contents.
fn hash_tree(hasher: &mut Sha256, root: &Path) -> Result<(), EvalError> {
    let mut pending = vec![root.to_path_buf()];
    let mut files = Vec::new();
    while let Some(directory) = pending.pop() {
        let entries =
            std::fs::read_dir(&directory).map_err(|error| EvalError::io(&directory, error))?;
        for entry in entries {
            let entry = entry.map_err(|error| EvalError::io(&directory, error))?;
            let file_type =
                entry.file_type().map_err(|error| EvalError::io(entry.path(), error))?;
            if file_type.is_dir() {
                pending.push(entry.path());
            } else {
                files.push((entry.path(), file_type.is_symlink()));
            }
        }
    }
    files.sort();
    for (path, is_link) in files {
        let relative = path.strip_prefix(root).unwrap_or(&path);
        hash_field(hasher, b"path", relative.to_string_lossy().as_bytes());
        let contents = if is_link {
            std::fs::read_link(&path)
                .map(|target| target.to_string_lossy().into_owned().into_bytes())
        } else {
            std::fs::read(&path)
        }
        .map_err(|error| EvalError::io(&path, error))?;
        hash_field(hasher, if is_link { b"link" } else { b"data" }, &contents);
    }
    Ok(())
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    bytes.iter().fold(String::with_capacity(bytes.len() * 2), |mut text, byte| {
        let _ = write!(text, "{byte:02x}");
        text
    })
}

const fn default_task_timeout_ms() -> u64 {
    DEFAULT_TASK_TIMEOUT_MS
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};
    use tempfile::{TempDir, tempdir};

    use super::*;

    fn task_json(id: &str) -> Value {
        json!({
            "schema_version": 1,
            "id": id,
            "title": "Fix it",
            "prompt": "Make the check pass.",
            "workspace": {"type": "fixture", "path": "fixture"},
            "verifier": {"type": "path", "path": "done.txt", "exists": true},
            "reference_script": "reference.json"
        })
    }

    fn write_task(suite: &Path, id: &str, manifest: &Value) -> PathBuf {
        let directory = suite.join(TASKS_DIRECTORY).join(id);
        std::fs::create_dir_all(directory.join("fixture")).unwrap();
        std::fs::write(directory.join("fixture/a.txt"), "a\n").unwrap();
        std::fs::write(directory.join(TASK_MANIFEST_FILE), manifest.to_string()).unwrap();
        directory
    }

    fn suite_directory() -> TempDir {
        let directory = tempdir().unwrap();
        std::fs::write(
            directory.path().join(SUITE_MANIFEST_FILE),
            json!({"schema_version": 1, "name": "unit"}).to_string(),
        )
        .unwrap();
        directory
    }

    #[test]
    fn suites_load_sorted_tasks_with_defaults() {
        let directory = suite_directory();
        write_task(directory.path(), "b-task", &task_json("b-task"));
        write_task(directory.path(), "a-task", &task_json("a-task"));
        std::fs::create_dir(directory.path().join(TASKS_DIRECTORY).join("not-a-task")).unwrap();
        let suite = Suite::load(directory.path()).unwrap();
        assert_eq!(suite.manifest.default_timeout_ms, DEFAULT_TASK_TIMEOUT_MS);
        assert_eq!(
            suite.tasks.iter().map(|task| task.id.as_str()).collect::<Vec<_>>(),
            ["a-task", "b-task"]
        );
        let task = suite.task("a-task").unwrap();
        assert!(task.root.is_absolute());
        assert_eq!(task.reference_script_path().unwrap(), task.root.join("reference.json"));
        assert_eq!(suite.descriptor().name, "unit");
        assert!(suite.task("missing").is_none());
    }

    #[test]
    fn invalid_manifests_name_the_file_and_the_problem() {
        type Mutation = Box<dyn Fn(&mut Value)>;
        let cases: Vec<(&str, Mutation)> = vec![
            ("does not match its directory", Box::new(|task| task["id"] = json!("other"))),
            ("empty prompt", Box::new(|task| task["prompt"] = json!("  "))),
            (
                "normalized relative path",
                Box::new(|task| {
                    task["workspace"]["path"] = json!("../../elsewhere");
                }),
            ),
            (
                "normalized relative path",
                Box::new(|task| {
                    task["reference_script"] = json!("/etc/passwd");
                }),
            ),
            ("plain program name", Box::new(|task| task["requires"] = json!(["bash -c x"]))),
            ("greater than zero", Box::new(|task| task["timeout_ms"] = json!(0))),
            (
                "needs children",
                Box::new(|task| {
                    task["verifier"] = json!({"type": "all", "verifiers": []});
                }),
            ),
        ];
        for (expected, mutate) in cases {
            let directory = suite_directory();
            let mut manifest = task_json("task");
            mutate(&mut manifest);
            write_task(directory.path(), "task", &manifest);
            let error = Suite::load(directory.path()).unwrap_err().to_string();
            assert!(error.contains(expected), "{error} should mention {expected:?}");
            assert!(error.contains("task.json"), "{error} should name the manifest");
        }

        let directory = suite_directory();
        let mut manifest = task_json("task");
        manifest["schema_version"] = json!(9);
        write_task(directory.path(), "task", &manifest);
        assert!(matches!(
            Suite::load(directory.path()).unwrap_err(),
            EvalError::UnsupportedSchema { found: 9, .. }
        ));

        let directory = suite_directory();
        let mut manifest = task_json("task");
        manifest["unknown_field"] = json!(true);
        write_task(directory.path(), "task", &manifest);
        assert!(matches!(Suite::load(directory.path()).unwrap_err(), EvalError::Json { .. }));
    }

    #[test]
    fn empty_and_duplicate_suites_are_rejected() {
        let directory = suite_directory();
        std::fs::create_dir(directory.path().join(TASKS_DIRECTORY)).unwrap();
        assert!(Suite::load(directory.path()).unwrap_err().to_string().contains("at least one"));

        let mut task: TaskSpec = serde_json::from_value(task_json("same")).unwrap();
        task.root = PathBuf::from("/nowhere");
        let error = Suite::new(SuiteManifest::new("dup"), vec![task.clone(), task]).unwrap_err();
        assert!(error.to_string().contains("duplicate task id"));
        assert!(SuiteManifest::new(" ").validate().is_err());
    }

    #[test]
    fn fingerprints_track_the_definition_and_the_fixture() {
        let directory = suite_directory();
        let task_directory = write_task(directory.path(), "task", &task_json("task"));
        let original = TaskSpec::load(&task_directory).unwrap().fingerprint().unwrap();
        assert_eq!(original.len(), 64);
        assert_eq!(TaskSpec::load(&task_directory).unwrap().fingerprint().unwrap(), original);

        std::fs::write(task_directory.join("fixture/a.txt"), "changed\n").unwrap();
        let fixture_changed = TaskSpec::load(&task_directory).unwrap().fingerprint().unwrap();
        assert_ne!(fixture_changed, original);

        let mut manifest = task_json("task");
        manifest["prompt"] = json!("A different instruction.");
        write_task(directory.path(), "task", &manifest);
        assert_ne!(TaskSpec::load(&task_directory).unwrap().fingerprint().unwrap(), original);

        std::fs::remove_dir_all(task_directory.join("fixture")).unwrap();
        assert!(TaskSpec::load(&task_directory).unwrap().fingerprint().is_err());
    }

    #[test]
    fn missing_requirements_are_reported_by_name() {
        let mut task: TaskSpec = serde_json::from_value(task_json("task")).unwrap();
        assert!(task.missing_requirements().is_empty());
        task.requires = vec!["sh".into(), "harness-eval-no-such-toolchain".into()];
        assert_eq!(task.missing_requirements(), ["harness-eval-no-such-toolchain"]);
        assert!(find_program("sh").is_some());
    }
}
