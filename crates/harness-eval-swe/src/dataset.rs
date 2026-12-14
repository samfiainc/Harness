use std::{collections::HashSet, fs, path::Path};

use serde::{Deserialize, Serialize};

use crate::EvalError;

pub const DATASET_SCHEMA_VERSION: u32 = 1;

/// A versioned, self-contained SWE-bench evaluation selection.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DatasetManifest {
    pub schema_version: u32,
    pub name: String,
    /// Immutable source revision or digest used to produce this selection.
    pub revision: String,
    pub instances: Vec<SweBenchInstance>,
}

/// The SWE-bench fields needed to reproduce and independently evaluate a task.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SweBenchInstance {
    pub instance_id: String,
    pub repo: String,
    pub base_commit: String,
    pub problem_statement: String,
    #[serde(default)]
    pub hints_text: String,
    #[serde(default)]
    pub created_at: Option<String>,
    #[serde(default)]
    pub version: Option<String>,
    #[serde(default)]
    pub environment_setup_commit: Option<String>,
    #[serde(default)]
    pub patch: String,
    #[serde(default)]
    pub test_patch: String,
    #[serde(default, rename = "FAIL_TO_PASS", alias = "fail_to_pass")]
    pub fail_to_pass: Vec<String>,
    #[serde(default, rename = "PASS_TO_PASS", alias = "pass_to_pass")]
    pub pass_to_pass: Vec<String>,
}

impl DatasetManifest {
    pub fn load(path: impl AsRef<Path>) -> Result<Self, EvalError> {
        let path = path.as_ref();
        let bytes = fs::read(path).map_err(|error| EvalError::io(path, error))?;
        let manifest: Self =
            serde_json::from_slice(&bytes).map_err(|error| EvalError::json(path, error))?;
        manifest.validate()?;
        Ok(manifest)
    }

    pub fn validate(&self) -> Result<(), EvalError> {
        if self.schema_version != DATASET_SCHEMA_VERSION {
            return Err(invalid(format!(
                "unsupported schema_version {}; expected {DATASET_SCHEMA_VERSION}",
                self.schema_version
            )));
        }
        require_text(&self.name, "name")?;
        require_text(&self.revision, "revision")?;
        if self.instances.is_empty() {
            return Err(invalid("instances must not be empty"));
        }

        let mut ids = HashSet::with_capacity(self.instances.len());
        for instance in &self.instances {
            instance.validate()?;
            if !ids.insert(&instance.instance_id) {
                return Err(invalid(format!("duplicate instance_id {:?}", instance.instance_id)));
            }
        }
        Ok(())
    }
}

impl SweBenchInstance {
    pub fn validate(&self) -> Result<(), EvalError> {
        validate_instance_id(&self.instance_id).map_err(EvalError::InvalidDataset)?;
        require_text(&self.repo, "instance repo")?;
        let mut repo_parts = self.repo.split('/');
        let valid_repo = matches!(
            (repo_parts.next(), repo_parts.next(), repo_parts.next()),
            (Some(owner), Some(repository), None) if !owner.is_empty() && !repository.is_empty()
        );
        if !valid_repo || self.repo.chars().any(char::is_whitespace) {
            return Err(invalid(format!(
                "instance {:?} repo must have the form owner/repository",
                self.instance_id
            )));
        }
        validate_commit(&self.base_commit, "base_commit", &self.instance_id)?;
        if let Some(commit) = &self.environment_setup_commit {
            validate_commit(commit, "environment_setup_commit", &self.instance_id)?;
        }
        require_text(&self.problem_statement, "instance problem_statement")?;
        validate_optional_text(&self.created_at, "created_at", &self.instance_id)?;
        validate_optional_text(&self.version, "version", &self.instance_id)?;
        validate_tests(&self.fail_to_pass, "FAIL_TO_PASS", &self.instance_id)?;
        validate_tests(&self.pass_to_pass, "PASS_TO_PASS", &self.instance_id)?;
        Ok(())
    }
}

pub(crate) fn validate_instance_id(id: &str) -> Result<(), String> {
    let safe = !id.is_empty()
        && id != "."
        && id != ".."
        && id.bytes().all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte));
    if safe {
        Ok(())
    } else {
        Err(format!("instance_id {id:?} must contain only ASCII alphanumerics, '.', '_', or '-'"))
    }
}

fn validate_commit(commit: &str, field: &str, id: &str) -> Result<(), EvalError> {
    if !matches!(commit.len(), 40 | 64) || !commit.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(invalid(format!(
            "instance {id:?} {field} must be a full hexadecimal Git commit"
        )));
    }
    Ok(())
}

fn validate_tests(tests: &[String], field: &str, id: &str) -> Result<(), EvalError> {
    let mut unique = HashSet::with_capacity(tests.len());
    for test in tests {
        if test.trim().is_empty() {
            return Err(invalid(format!("instance {id:?} {field} contains an empty test")));
        }
        if !unique.insert(test) {
            return Err(invalid(format!("instance {id:?} {field} contains duplicate {test:?}")));
        }
    }
    Ok(())
}

fn validate_optional_text(value: &Option<String>, field: &str, id: &str) -> Result<(), EvalError> {
    if value.as_ref().is_some_and(|value| value.trim().is_empty()) {
        return Err(invalid(format!("instance {id:?} {field} must not be blank")));
    }
    Ok(())
}

fn require_text(value: &str, field: &str) -> Result<(), EvalError> {
    if value.trim().is_empty() {
        Err(invalid(format!("{field} must not be blank")))
    } else {
        Ok(())
    }
}

fn invalid(message: impl Into<String>) -> EvalError {
    EvalError::InvalidDataset(message.into())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn instance(id: &str) -> SweBenchInstance {
        serde_json::from_value(json!({
            "instance_id": id,
            "repo": "psf/requests",
            "base_commit": "0123456789abcdef0123456789abcdef01234567",
            "problem_statement": "Fix the request handling",
            "FAIL_TO_PASS": ["tests/test_requests.py::test_example"],
            "PASS_TO_PASS": []
        }))
        .unwrap()
    }

    fn valid_manifest() -> DatasetManifest {
        DatasetManifest {
            schema_version: DATASET_SCHEMA_VERSION,
            name: "fixture".into(),
            revision: "sha256:0123456789abcdef".into(),
            instances: vec![instance("psf__requests-1")],
        }
    }

    #[test]
    fn accepts_native_swe_bench_field_names() {
        let manifest = valid_manifest();
        manifest.validate().unwrap();
        assert_eq!(manifest.instances[0].fail_to_pass.len(), 1);
    }

    #[test]
    fn rejects_duplicate_instance_ids() {
        let mut manifest = valid_manifest();
        manifest.instances.push(instance("psf__requests-1"));
        assert!(manifest.validate().unwrap_err().to_string().contains("duplicate instance_id"));
    }

    #[test]
    fn rejects_unsafe_ids_and_abbreviated_commits() {
        let mut manifest = valid_manifest();
        manifest.instances[0].instance_id = "../escape".into();
        assert!(manifest.validate().is_err());

        let mut manifest = valid_manifest();
        manifest.instances[0].base_commit = "0123456".into();
        assert!(manifest.validate().is_err());
    }

    #[test]
    fn rejects_unknown_schema_and_duplicate_tests() {
        let mut manifest = valid_manifest();
        manifest.schema_version += 1;
        assert!(manifest.validate().is_err());

        let mut manifest = valid_manifest();
        let test = manifest.instances[0].fail_to_pass[0].clone();
        manifest.instances[0].fail_to_pass.push(test);
        assert!(manifest.validate().unwrap_err().to_string().contains("duplicate"));
    }
}
