use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Component, Path, PathBuf},
};

use serde::{Deserialize, Serialize};

use crate::{EvalError, json};

pub const MANIFEST_SCHEMA_VERSION: u32 = 1;
const DEFAULT_TIMEOUT_MS: u64 = 120_000;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EvaluationManifest {
    pub schema_version: u32,
    pub name: String,
    #[serde(default = "default_timeout_ms")]
    pub default_timeout_ms: u64,
    pub cases: Vec<EvaluationCase>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManifestDescriptor {
    pub schema_version: u32,
    pub name: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EvaluationCase {
    pub id: String,
    pub script: Script,
    pub verifier: VerifierSpec,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Script {
    pub steps: Vec<ScriptStep>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScriptStep {
    pub name: String,
    pub command: CommandSpec,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VerifierSpec {
    pub command: CommandSpec,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommandSpec {
    pub program: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<PathBuf>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
}

impl EvaluationManifest {
    pub async fn load(path: impl AsRef<Path>) -> Result<Self, EvalError> {
        let manifest: Self = json::read(path.as_ref()).await?;
        manifest.validate()?;
        Ok(manifest)
    }

    pub fn from_json_slice(bytes: &[u8]) -> Result<Self, EvalError> {
        let manifest: Self =
            serde_json::from_slice(bytes).map_err(|error| EvalError::json("<memory>", error))?;
        manifest.validate()?;
        Ok(manifest)
    }

    pub async fn save(&self, path: impl AsRef<Path>) -> Result<(), EvalError> {
        self.validate()?;
        json::write(path.as_ref(), self).await
    }

    pub fn validate(&self) -> Result<(), EvalError> {
        if self.schema_version != MANIFEST_SCHEMA_VERSION {
            return Err(EvalError::UnsupportedSchema {
                kind: "evaluation manifest",
                expected: MANIFEST_SCHEMA_VERSION,
                found: self.schema_version,
            });
        }
        if self.name.trim().is_empty() {
            return Err(EvalError::invalid("evaluation manifest", "name must not be empty"));
        }
        validate_timeout(self.default_timeout_ms, "manifest default_timeout_ms")?;
        if self.cases.is_empty() {
            return Err(EvalError::invalid("evaluation manifest", "cases must not be empty"));
        }

        let mut ids = BTreeSet::new();
        for case in &self.cases {
            validate_component(&case.id, "case id")?;
            if !ids.insert(&case.id) {
                return Err(EvalError::invalid(
                    "evaluation manifest",
                    format!("duplicate case id {:?}", case.id),
                ));
            }
            if case.script.steps.is_empty() {
                return Err(EvalError::invalid(
                    "evaluation manifest",
                    format!("case {:?} has no script steps", case.id),
                ));
            }
            let mut step_names = BTreeSet::new();
            for step in &case.script.steps {
                validate_component(&step.name, "script step name")?;
                if !step_names.insert(&step.name) {
                    return Err(EvalError::invalid(
                        "evaluation manifest",
                        format!("duplicate step name {:?} in case {:?}", step.name, case.id),
                    ));
                }
                step.timeout_ms
                    .map(|timeout| validate_timeout(timeout, "script step timeout_ms"))
                    .transpose()?;
                validate_command(&step.command)?;
            }
            case.verifier
                .timeout_ms
                .map(|timeout| validate_timeout(timeout, "verifier timeout_ms"))
                .transpose()?;
            validate_command(&case.verifier.command)?;
        }
        Ok(())
    }

    #[must_use]
    pub fn descriptor(&self) -> ManifestDescriptor {
        ManifestDescriptor { schema_version: self.schema_version, name: self.name.clone() }
    }
}

pub(crate) fn validate_command(command: &CommandSpec) -> Result<(), EvalError> {
    if command.program.trim().is_empty() {
        return Err(EvalError::invalid("command", "program must not be empty"));
    }
    validate_no_nul(&command.program, "program")?;
    for argument in &command.args {
        validate_no_nul(argument, "argument")?;
    }
    if let Some(cwd) = &command.cwd {
        validate_relative_path(cwd, "command cwd")?;
    }
    for (key, value) in &command.env {
        if key.is_empty() || key.contains('=') {
            return Err(EvalError::invalid(
                "command",
                format!("invalid environment variable name {key:?}"),
            ));
        }
        validate_no_nul(key, "environment variable name")?;
        validate_no_nul(value, "environment variable value")?;
    }
    Ok(())
}

fn validate_no_nul(value: &str, field: &str) -> Result<(), EvalError> {
    if value.contains('\0') {
        return Err(EvalError::invalid("command", format!("{field} contains a NUL byte")));
    }
    Ok(())
}

fn validate_timeout(timeout_ms: u64, field: &str) -> Result<(), EvalError> {
    if timeout_ms == 0 {
        return Err(EvalError::invalid(
            "evaluation manifest",
            format!("{field} must be greater than zero"),
        ));
    }
    Ok(())
}

pub(crate) fn validate_component(value: &str, field: &str) -> Result<(), EvalError> {
    let valid = !value.is_empty()
        && value != "."
        && value != ".."
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'));
    if !valid {
        return Err(EvalError::invalid(
            "artifact path",
            format!("{field} {value:?} must be a non-empty portable path component"),
        ));
    }
    Ok(())
}

pub(crate) fn validate_relative_path(path: &Path, field: &str) -> Result<(), EvalError> {
    if path.as_os_str().is_empty()
        || path.is_absolute()
        || !path.components().all(|component| matches!(component, Component::Normal(_)))
    {
        return Err(EvalError::invalid(
            "artifact path",
            format!("{field} {} must be a normalized relative path", path.display()),
        ));
    }
    Ok(())
}

const fn default_timeout_ms() -> u64 {
    DEFAULT_TIMEOUT_MS
}

#[cfg(test)]
mod tests {
    use super::*;

    fn manifest_json() -> Vec<u8> {
        br#"{
            "schema_version": 1,
            "name": "scripted-smoke",
            "default_timeout_ms": 5000,
            "cases": [{
                "id": "hello",
                "script": {"steps": [{
                    "name": "print",
                    "command": {"program": "sh", "args": ["-c", "printf hello"]}
                }]},
                "verifier": {"command": {"program": "sh", "args": ["-c", "exit 0"]}}
            }]
        }"#
        .to_vec()
    }

    #[test]
    fn manifest_round_trip_preserves_explicit_version_and_defaults() {
        let manifest = EvaluationManifest::from_json_slice(&manifest_json()).unwrap();
        assert_eq!(manifest.schema_version, MANIFEST_SCHEMA_VERSION);
        assert_eq!(manifest.cases[0].script.steps[0].timeout_ms, None);
        let encoded = serde_json::to_vec(&manifest).unwrap();
        assert_eq!(EvaluationManifest::from_json_slice(&encoded).unwrap(), manifest);
    }

    #[test]
    fn unsupported_versions_are_rejected() {
        let bytes = manifest_json();
        let mut value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        value["schema_version"] = 2.into();
        let error =
            EvaluationManifest::from_json_slice(&serde_json::to_vec(&value).unwrap()).unwrap_err();
        assert!(matches!(
            error,
            EvalError::UnsupportedSchema { expected: MANIFEST_SCHEMA_VERSION, found: 2, .. }
        ));
    }

    #[test]
    fn duplicate_cases_and_escaping_paths_are_rejected() {
        let mut manifest = EvaluationManifest::from_json_slice(&manifest_json()).unwrap();
        manifest.cases.push(manifest.cases[0].clone());
        assert!(manifest.validate().is_err());

        let mut manifest = EvaluationManifest::from_json_slice(&manifest_json()).unwrap();
        manifest.cases[0].script.steps[0].command.cwd = Some("../outside".into());
        assert!(manifest.validate().is_err());
    }
}
