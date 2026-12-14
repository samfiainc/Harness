//! The Harbor task format, which Terminal-Bench 2.0 is distributed in.
//!
//! A task is a directory (see <https://harborframework.com/docs/tasks> and the
//! tasks in <https://github.com/laude-institute/terminal-bench-2>):
//!
//! ```text
//! <task>/task.toml          configuration and metadata
//! <task>/instruction.md     what the agent is asked to do
//! <task>/environment/       Dockerfile (or another environment spec)
//! <task>/solution/solve.sh  the reference ("oracle") solution
//! <task>/tests/test.sh      writes a reward to /logs/verifier/reward.txt or reward.json
//! ```
//!
//! This module reads that layout and the reward files. It does not build or
//! run environments: Harbor does that, inside containers.

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    time::Duration,
};

use serde::{Deserialize, Serialize};

use crate::EvalError;

pub const HARBOR_CONFIG_FILE: &str = "task.toml";
pub const HARBOR_INSTRUCTION_FILE: &str = "instruction.md";
/// The test entry point, relative to the task directory.
pub const HARBOR_TEST_SCRIPT: &str = "tests/test.sh";
/// The reference solution, relative to the task directory.
pub const HARBOR_SOLUTION_SCRIPT: &str = "solution/solve.sh";
pub const REWARD_TEXT_FILE: &str = "reward.txt";
pub const REWARD_JSON_FILE: &str = "reward.json";
/// Harbor's default for `[verifier] timeout_sec` (`VerifierConfig` in
/// `src/harbor/models/task/config.py`).
pub const DEFAULT_VERIFIER_TIMEOUT_SEC: f64 = 600.0;
/// Used when `[agent] timeout_sec` is absent. Harbor has no task-level
/// default for it (the job configuration decides), so this value is this
/// adapter's own choice, not Harbor's.
pub const FALLBACK_AGENT_TIMEOUT_SEC: f64 = 600.0;
/// Instructions are prompts; refuse anything implausibly large.
const MAX_INSTRUCTION_BYTES: u64 = 1024 * 1024;

/// `task.toml`. Unknown keys and tables are ignored, so newer schema versions load.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct HarborConfig {
    /// Harbor's own schema version string, for example `"1.1"`.
    #[serde(default, alias = "version")]
    pub schema_version: Option<String>,
    #[serde(default)]
    pub task: HarborTaskInfo,
    /// Free-form metadata: `difficulty`, `category`, `tags`, time estimates.
    #[serde(default)]
    pub metadata: BTreeMap<String, toml::Value>,
    #[serde(default)]
    pub agent: HarborSection,
    #[serde(default)]
    pub verifier: HarborSection,
    #[serde(default)]
    pub environment: HarborEnvironment,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HarborTaskInfo {
    /// The registry name, for example `terminal-bench/fix-git`.
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub keywords: Vec<String>,
}

/// The `[agent]` and `[verifier]` tables.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct HarborSection {
    #[serde(default)]
    pub timeout_sec: Option<f64>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct HarborEnvironment {
    #[serde(default)]
    pub build_timeout_sec: Option<f64>,
    /// A prebuilt image; when absent Harbor builds `environment/Dockerfile`.
    #[serde(default)]
    pub docker_image: Option<String>,
    #[serde(default)]
    pub cpus: Option<f64>,
    #[serde(default)]
    pub memory_mb: Option<u64>,
    #[serde(default)]
    pub storage_mb: Option<u64>,
    #[serde(default)]
    pub gpus: Option<u64>,
    #[serde(default)]
    pub allow_internet: Option<bool>,
}

/// One Harbor task directory.
#[derive(Clone, Debug, PartialEq)]
pub struct HarborTask {
    /// The directory name, which is how datasets identify a task.
    pub id: String,
    pub root: PathBuf,
    pub config: HarborConfig,
    /// The contents of `instruction.md`.
    pub instruction: String,
}

impl HarborSection {
    fn timeout(&self, path: &Path, name: &str, default: f64) -> Result<Duration, EvalError> {
        let seconds = self.timeout_sec.unwrap_or(default);
        let valid = seconds.is_finite() && seconds > 0.0;
        valid
            .then(|| Duration::try_from_secs_f64(seconds).ok())
            .flatten()
            .ok_or_else(|| invalid(path, format!("[{name}] timeout_sec must be a positive number")))
    }
}

impl HarborTask {
    /// Load `<root>/task.toml` and `<root>/instruction.md`.
    pub fn load(root: impl AsRef<Path>) -> Result<Self, EvalError> {
        let root = root.as_ref();
        let canonical = std::fs::canonicalize(root).map_err(|error| EvalError::io(root, error))?;
        let id = canonical
            .file_name()
            .and_then(|name| name.to_str())
            .filter(|name| !name.is_empty())
            .ok_or_else(|| EvalError::NonUtf8TaskId(canonical.clone()))?
            .to_owned();
        let config_path = canonical.join(HARBOR_CONFIG_FILE);
        let text = std::fs::read_to_string(&config_path)
            .map_err(|error| EvalError::io(&config_path, error))?;
        let config: HarborConfig = toml::from_str(&text)
            .map_err(|error| invalid(&config_path, format!("not a valid task.toml: {error}")))?;

        let instruction_path = canonical.join(HARBOR_INSTRUCTION_FILE);
        if !instruction_path.exists() && canonical.join("steps").is_dir() {
            return Err(invalid(
                &config_path,
                "multi-step Harbor tasks (a steps/ directory instead of instruction.md) are not \
                 supported",
            ));
        }
        let size = std::fs::metadata(&instruction_path)
            .map_err(|error| EvalError::io(&instruction_path, error))?
            .len();
        if size > MAX_INSTRUCTION_BYTES {
            return Err(invalid(
                &instruction_path,
                format!("{size} bytes is larger than the {MAX_INSTRUCTION_BYTES} byte limit"),
            ));
        }
        let instruction = std::fs::read_to_string(&instruction_path)
            .map_err(|error| EvalError::io(&instruction_path, error))?;
        let task = Self { id, root: canonical, config, instruction };
        task.validate()?;
        Ok(task)
    }

    pub fn validate(&self) -> Result<(), EvalError> {
        let config_path = self.config_path();
        if self.instruction.trim().is_empty() {
            return Err(invalid(&self.root.join(HARBOR_INSTRUCTION_FILE), "instruction is empty"));
        }
        self.config.agent.timeout(&config_path, "agent", FALLBACK_AGENT_TIMEOUT_SEC)?;
        self.config.verifier.timeout(&config_path, "verifier", DEFAULT_VERIFIER_TIMEOUT_SEC)?;
        Ok(())
    }

    #[must_use]
    pub fn config_path(&self) -> PathBuf {
        self.root.join(HARBOR_CONFIG_FILE)
    }

    #[must_use]
    pub fn test_script(&self) -> PathBuf {
        self.root.join(HARBOR_TEST_SCRIPT)
    }

    #[must_use]
    pub fn solution_script(&self) -> PathBuf {
        self.root.join(HARBOR_SOLUTION_SCRIPT)
    }

    /// The agent deadline: `[agent] timeout_sec`, or
    /// [`FALLBACK_AGENT_TIMEOUT_SEC`] when the task sets none. An invalid
    /// value (rejected by [`Self::validate`]) fails closed to zero.
    #[must_use]
    pub fn agent_timeout(&self) -> Duration {
        self.config
            .agent
            .timeout(&self.config_path(), "agent", FALLBACK_AGENT_TIMEOUT_SEC)
            .unwrap_or(Duration::ZERO)
    }

    /// The test deadline: `[verifier] timeout_sec`, or Harbor's default.
    #[must_use]
    pub fn verifier_timeout(&self) -> Duration {
        self.config
            .verifier
            .timeout(&self.config_path(), "verifier", DEFAULT_VERIFIER_TIMEOUT_SEC)
            .unwrap_or(Duration::ZERO)
    }

    /// A string-valued `[metadata]` entry such as `difficulty` or `category`.
    #[must_use]
    pub fn metadata_text(&self, key: &str) -> Option<&str> {
        self.config.metadata.get(key).and_then(toml::Value::as_str)
    }

    /// The `[metadata] tags` list, or nothing when it is absent or malformed.
    #[must_use]
    pub fn tags(&self) -> Vec<String> {
        self.config
            .metadata
            .get("tags")
            .and_then(toml::Value::as_array)
            .map(|tags| tags.iter().filter_map(toml::Value::as_str).map(str::to_owned).collect())
            .unwrap_or_default()
    }
}

/// Load every immediate child directory containing `task.toml`, sorted by id.
pub fn load_harbor_tasks(root: impl AsRef<Path>) -> Result<Vec<HarborTask>, EvalError> {
    let root = root.as_ref();
    let entries = std::fs::read_dir(root).map_err(|error| EvalError::io(root, error))?;
    let mut roots = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|error| EvalError::io(root, error))?;
        let path = entry.path();
        if path.is_dir() && path.join(HARBOR_CONFIG_FILE).is_file() {
            roots.push(path);
        }
    }
    roots.sort();
    roots.into_iter().map(HarborTask::load).collect()
}

/// What a Harbor test script reported.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Reward {
    /// Named rewards. A `reward.txt` has the single entry `reward`.
    pub values: BTreeMap<String, f64>,
}

impl Reward {
    /// Read `reward.txt` (one number) or, failing that, `reward.json` (an
    /// object of numbers) from a verifier log directory: Harbor's
    /// `/logs/verifier`. Returns `None` when the test script wrote neither.
    pub fn read(verifier_dir: impl AsRef<Path>) -> Result<Option<Self>, EvalError> {
        let directory = verifier_dir.as_ref();
        let text_path = directory.join(REWARD_TEXT_FILE);
        match std::fs::read_to_string(&text_path) {
            Ok(text) => {
                let value: f64 =
                    text.trim().parse().ok().filter(|value: &f64| value.is_finite()).ok_or_else(
                        || invalid(&text_path, "reward.txt must hold one finite number"),
                    )?;
                return Ok(Some(Self { values: BTreeMap::from([("reward".to_owned(), value)]) }));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(EvalError::io(&text_path, error)),
        }
        let json_path = directory.join(REWARD_JSON_FILE);
        let bytes = match std::fs::read(&json_path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(EvalError::io(&json_path, error)),
        };
        let values: BTreeMap<String, f64> = serde_json::from_slice(&bytes)
            .map_err(|error| invalid(&json_path, format!("not an object of numbers: {error}")))?;
        if values.is_empty() || values.values().any(|value| !value.is_finite()) {
            return Err(invalid(&json_path, "reward.json needs at least one finite number"));
        }
        Ok(Some(Self { values }))
    }

    /// Whether every reported reward is at least 1. Terminal-Bench tasks
    /// report 1 for success and 0 for failure.
    #[must_use]
    pub fn is_success(&self) -> bool {
        !self.values.is_empty() && self.values.values().all(|value| *value >= 1.0)
    }

    /// Write a single-valued reward as `reward.txt`, the way a Harbor test
    /// script does: for wrappers that verify with Harness and report to Harbor.
    pub fn write_text(verifier_dir: impl AsRef<Path>, passed: bool) -> Result<PathBuf, EvalError> {
        let directory = verifier_dir.as_ref();
        std::fs::create_dir_all(directory).map_err(|error| EvalError::io(directory, error))?;
        let path = directory.join(REWARD_TEXT_FILE);
        std::fs::write(&path, if passed { "1\n" } else { "0\n" })
            .map_err(|error| EvalError::io(&path, error))?;
        Ok(path)
    }
}

fn invalid(path: &Path, message: impl Into<String>) -> EvalError {
    EvalError::InvalidManifest { path: path.to_path_buf(), message: message.into() }
}

#[cfg(test)]
mod tests {
    use tempfile::tempdir;

    use super::*;

    /// The `task.toml` of `terminal-bench-2/fix-git`, with the author's
    /// details replaced.
    const PUBLISHED_TASK_TOML: &str = r#"schema_version = "1.1"
artifacts = []

[task]
name = "terminal-bench/fix-git"
description = "Evaluates the ability to recover lost Git commits from a detached HEAD state and merge them back into the master branch."
keywords = ["coding", "version-control", "software-engineering"]
[[task.authors]]
name = "Fixture Author"
email = "fixture@example.invalid"

[metadata]
author_name = "Fixture Author"
author_email = "fixture@example.invalid"
difficulty = "easy"
category = "software-engineering"
tags = ["coding", "version-control"]
expert_time_estimate_min = 5.0
junior_time_estimate_min = 20.0

[verifier]
timeout_sec = 900.0

[agent]
timeout_sec = 900.0

[environment]
build_timeout_sec = 600.0
docker_image = "example/fix-git:20251031"
cpus = 1
memory_mb = 2048
storage_mb = 10240
gpus = 0
allow_internet = true
mcp_servers = []

[verifier.env]

[environment.env]

[solution.env]
"#;

    fn write_task(root: &Path, id: &str, config: &str, instruction: &str) -> PathBuf {
        let directory = root.join(id);
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::write(directory.join(HARBOR_CONFIG_FILE), config).unwrap();
        std::fs::write(directory.join(HARBOR_INSTRUCTION_FILE), instruction).unwrap();
        directory
    }

    #[test]
    fn loads_a_published_terminal_bench_2_task() {
        let root = tempdir().unwrap();
        let directory =
            write_task(root.path(), "fix-git", PUBLISHED_TASK_TOML, "Find my lost changes.\n");
        let task = HarborTask::load(&directory).unwrap();
        assert_eq!(task.id, "fix-git");
        assert_eq!(task.instruction, "Find my lost changes.\n");
        assert_eq!(task.config.schema_version.as_deref(), Some("1.1"));
        assert_eq!(task.config.task.name.as_deref(), Some("terminal-bench/fix-git"));
        assert_eq!(task.config.task.keywords.len(), 3);
        assert_eq!(task.agent_timeout(), Duration::from_secs(900));
        assert_eq!(task.verifier_timeout(), Duration::from_secs(900));
        assert_eq!(task.metadata_text("difficulty"), Some("easy"));
        assert_eq!(task.metadata_text("category"), Some("software-engineering"));
        assert_eq!(task.tags(), ["coding", "version-control"]);
        let environment = &task.config.environment;
        assert_eq!(environment.docker_image.as_deref(), Some("example/fix-git:20251031"));
        assert_eq!(environment.cpus, Some(1.0));
        assert_eq!(environment.memory_mb, Some(2048));
        assert_eq!(environment.allow_internet, Some(true));
        assert!(task.test_script().ends_with("fix-git/tests/test.sh"));
        assert!(task.solution_script().ends_with("fix-git/solution/solve.sh"));
    }

    #[test]
    fn minimal_tasks_take_defaults_and_invalid_ones_are_rejected() {
        let root = tempdir().unwrap();
        let minimal = write_task(root.path(), "minimal", "version = \"1.0\"\n", "Do the thing.");
        let task = HarborTask::load(&minimal).unwrap();
        assert_eq!(task.config.schema_version.as_deref(), Some("1.0"), "the older key name");
        assert_eq!(task.agent_timeout(), Duration::from_secs(600));
        assert_eq!(task.verifier_timeout(), Duration::from_secs(600));
        assert!(task.tags().is_empty());
        assert_eq!(task.metadata_text("difficulty"), None);

        for (config, instruction, expected) in [
            ("[agent]\ntimeout_sec = 0", "x", "[agent] timeout_sec"),
            ("[verifier]\ntimeout_sec = -1.5", "x", "[verifier] timeout_sec"),
            ("[agent\n", "x", "not a valid task.toml"),
            ("", "  \n", "instruction is empty"),
        ] {
            let directory = write_task(root.path(), "broken", config, instruction);
            let error = HarborTask::load(&directory).unwrap_err().to_string();
            assert!(error.contains(expected), "{error}");
        }
        std::fs::remove_file(root.path().join("broken").join(HARBOR_INSTRUCTION_FILE)).unwrap();
        assert!(matches!(
            HarborTask::load(root.path().join("broken")).unwrap_err(),
            EvalError::Io { .. }
        ));
        std::fs::create_dir(root.path().join("broken/steps")).unwrap();
        let error = HarborTask::load(root.path().join("broken")).unwrap_err().to_string();
        assert!(error.contains("multi-step"), "{error}");
    }

    #[test]
    fn discovery_is_sorted_and_skips_other_directories() {
        let root = tempdir().unwrap();
        write_task(root.path(), "zeta", "", "z");
        write_task(root.path(), "alpha", "", "a");
        std::fs::create_dir(root.path().join("not-a-task")).unwrap();
        std::fs::write(root.path().join("README.md"), "x").unwrap();
        let ids: Vec<String> =
            load_harbor_tasks(root.path()).unwrap().into_iter().map(|task| task.id).collect();
        assert_eq!(ids, ["alpha", "zeta"]);
    }

    #[test]
    fn rewards_are_read_from_text_or_json() {
        let root = tempdir().unwrap();
        assert_eq!(Reward::read(root.path()).unwrap(), None);

        std::fs::write(root.path().join(REWARD_JSON_FILE), r#"{"tests": 1, "style": 0.5}"#)
            .unwrap();
        let reward = Reward::read(root.path()).unwrap().unwrap();
        assert_eq!(reward.values.len(), 2);
        assert!(!reward.is_success(), "every named reward must reach 1");

        // reward.txt takes precedence, as the simpler and more common form.
        let path = Reward::write_text(root.path(), true).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "1\n");
        assert!(Reward::read(root.path()).unwrap().unwrap().is_success());
        Reward::write_text(root.path(), false).unwrap();
        assert!(!Reward::read(root.path()).unwrap().unwrap().is_success());

        std::fs::write(&path, "pass\n").unwrap();
        assert!(Reward::read(root.path()).unwrap_err().to_string().contains("one finite number"));
        std::fs::remove_file(&path).unwrap();
        std::fs::write(root.path().join(REWARD_JSON_FILE), "{}").unwrap();
        assert!(Reward::read(root.path()).is_err());
        std::fs::write(root.path().join(REWARD_JSON_FILE), r#"{"tests": "yes"}"#).unwrap();
        assert!(Reward::read(root.path()).is_err());
    }
}
