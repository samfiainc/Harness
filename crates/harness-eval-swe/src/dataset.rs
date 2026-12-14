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

/// One SWE-bench record.
///
/// The field names and types follow the published datasets
/// (`SWE-bench/SWE-bench`, `SWE-bench_Lite`, `SWE-bench_Verified`). Two
/// details of that format matter here:
///
/// * `FAIL_TO_PASS` and `PASS_TO_PASS` are stored as *strings holding a JSON
///   list*, not as lists. Both encodings are accepted; lists are written.
/// * Records carry fields this adapter does not use, and the set differs
///   between variants (Verified adds `difficulty`). Unknown fields are
///   ignored rather than rejected.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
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
    /// The human difficulty estimate SWE-bench Verified adds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub difficulty: Option<String>,
    /// The gold patch. Never shown to the agent.
    #[serde(default)]
    pub patch: String,
    #[serde(default)]
    pub test_patch: String,
    #[serde(
        default,
        rename = "FAIL_TO_PASS",
        alias = "fail_to_pass",
        deserialize_with = "test_list"
    )]
    pub fail_to_pass: Vec<String>,
    #[serde(
        default,
        rename = "PASS_TO_PASS",
        alias = "pass_to_pass",
        deserialize_with = "test_list"
    )]
    pub pass_to_pass: Vec<String>,
}

/// Accept a list of test names, or a string containing a JSON list of them.
fn test_list<'de, D>(deserializer: D) -> Result<Vec<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Encoded {
        List(Vec<String>),
        Text(String),
    }
    match Encoded::deserialize(deserializer)? {
        Encoded::List(tests) => Ok(tests),
        Encoded::Text(text) if text.trim().is_empty() => Ok(Vec::new()),
        Encoded::Text(text) => serde_json::from_str(&text).map_err(|error| {
            serde::de::Error::custom(format!("test list is not a JSON array of strings: {error}"))
        }),
    }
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

    /// Build a manifest from a file of native SWE-bench records: a `.jsonl`
    /// file with one record per line, or a `.json` file holding an array.
    /// These are the two local formats the official harness reads.
    ///
    /// `name` and `revision` identify what was loaded (for example
    /// `SWE-bench_Verified` and the dataset commit); nothing is downloaded.
    pub fn from_records(
        name: impl Into<String>,
        revision: impl Into<String>,
        path: impl AsRef<Path>,
    ) -> Result<Self, EvalError> {
        let manifest = Self {
            schema_version: DATASET_SCHEMA_VERSION,
            name: name.into(),
            revision: revision.into(),
            instances: SweBenchInstance::load_records(path)?,
        };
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
    /// Read native records from a `.jsonl` or `.json` file.
    ///
    /// Test names repeated within a record are kept once, in their first
    /// position, so that an upstream duplicate cannot fail validation.
    pub fn load_records(path: impl AsRef<Path>) -> Result<Vec<Self>, EvalError> {
        let path = path.as_ref();
        let text = fs::read_to_string(path).map_err(|error| EvalError::io(path, error))?;
        let extension = path.extension().and_then(|extension| extension.to_str());
        let mut records: Vec<Self> = match extension {
            Some("jsonl") => text
                .lines()
                .filter(|line| !line.trim().is_empty())
                .map(serde_json::from_str)
                .collect::<Result<_, _>>()
                .map_err(|error| EvalError::json(path, error))?,
            Some("json") => {
                serde_json::from_str(&text).map_err(|error| EvalError::json(path, error))?
            }
            _ => {
                return Err(invalid(format!(
                    "{} must be a .jsonl or .json file of SWE-bench records",
                    path.display()
                )));
            }
        };
        for record in &mut records {
            for tests in [&mut record.fail_to_pass, &mut record.pass_to_pass] {
                let mut seen = HashSet::with_capacity(tests.len());
                tests.retain(|test| seen.insert(test.clone()));
            }
        }
        Ok(records)
    }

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

    /// A record shaped like the published SWE-bench Verified rows: string
    /// encoded test lists, `difficulty`, and fields this crate does not model.
    fn native_record(id: &str) -> serde_json::Value {
        json!({
            "repo": "astropy/astropy",
            "instance_id": id,
            "base_commit": "d16bfe05a744909de4b27f5875fe0d4ed41ce607",
            "patch": "diff --git a/astropy/x.py b/astropy/x.py\n",
            "test_patch": "diff --git a/astropy/tests/test_x.py b/astropy/tests/test_x.py\n",
            "problem_statement": "Nested models compute separability wrongly.",
            "hints_text": "",
            "created_at": "2022-03-03T15:14:54Z",
            "version": "4.3",
            "FAIL_TO_PASS": "[\"astropy/tests/test_x.py::test_a[1]\", \"astropy/tests/test_x.py::test_b\"]",
            "PASS_TO_PASS": "[]",
            "environment_setup_commit": "298ccb478e6bf092953bca67a3d29dc6c35f6752",
            "difficulty": "15 min - 1 hour",
            "issue_url": "https://example.invalid/issues/1",
            "some_future_field": {"nested": true}
        })
    }

    #[test]
    fn reads_published_records_with_string_encoded_test_lists() {
        let instance: SweBenchInstance =
            serde_json::from_value(native_record("astropy__astropy-12907")).unwrap();
        instance.validate().unwrap();
        assert_eq!(
            instance.fail_to_pass,
            ["astropy/tests/test_x.py::test_a[1]", "astropy/tests/test_x.py::test_b"]
        );
        assert!(instance.pass_to_pass.is_empty());
        assert_eq!(instance.difficulty.as_deref(), Some("15 min - 1 hour"));

        // Written back as lists, and readable again.
        let encoded = serde_json::to_value(&instance).unwrap();
        assert!(encoded["FAIL_TO_PASS"].is_array());
        assert_eq!(serde_json::from_value::<SweBenchInstance>(encoded).unwrap(), instance);

        let mut broken = native_record("astropy__astropy-1");
        broken["FAIL_TO_PASS"] = json!("not a list");
        let error = serde_json::from_value::<SweBenchInstance>(broken).unwrap_err().to_string();
        assert!(error.contains("not a JSON array"), "{error}");
    }

    #[test]
    fn loads_jsonl_and_json_record_files_without_downloading_anything() {
        let directory = tempfile::tempdir().unwrap();
        let mut duplicated = native_record("astropy__astropy-2");
        duplicated["PASS_TO_PASS"] = json!("[\"t::a\", \"t::b\", \"t::a\"]");
        let records = [native_record("astropy__astropy-1"), duplicated];

        let jsonl = directory.path().join("verified.jsonl");
        let lines: Vec<String> = records.iter().map(serde_json::Value::to_string).collect();
        std::fs::write(&jsonl, format!("{}\n\n{}\n", lines[0], lines[1])).unwrap();
        let manifest =
            DatasetManifest::from_records("SWE-bench_Verified", "rev-1", &jsonl).unwrap();
        assert_eq!(manifest.instances.len(), 2);
        assert_eq!(manifest.instances[1].pass_to_pass, ["t::a", "t::b"], "duplicates collapse");

        let array = directory.path().join("verified.json");
        std::fs::write(&array, serde_json::to_string(&records).unwrap()).unwrap();
        assert_eq!(SweBenchInstance::load_records(&array).unwrap(), manifest.instances);

        let other = directory.path().join("verified.parquet");
        std::fs::write(&other, "x").unwrap();
        let error = SweBenchInstance::load_records(&other).unwrap_err().to_string();
        assert!(error.contains(".jsonl or .json"), "{error}");

        std::fs::write(&jsonl, "{\"instance_id\": \"x\"}\n").unwrap();
        assert!(DatasetManifest::from_records("n", "r", &jsonl).is_err());
        std::fs::write(&jsonl, "").unwrap();
        assert!(DatasetManifest::from_records("n", "r", &jsonl).is_err(), "no instances");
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
