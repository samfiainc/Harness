use std::{
    collections::BTreeSet,
    fs::{self, File},
    io::{Read, Write},
    path::{Component, Path, PathBuf},
};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::EvalError;

pub const ARTIFACT_SCHEMA_VERSION: u32 = 1;
pub const ARTIFACT_MANIFEST_FILE: &str = "artifacts.json";

/// Evidence required before any terminal attempt can be skipped.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ArtifactRole {
    Instance,
    Prompt,
    Transcript,
    Patch,
    CommandLog,
    TestOutput,
    Evaluation,
}

impl ArtifactRole {
    pub const ALL: [Self; 7] = [
        Self::Instance,
        Self::Prompt,
        Self::Transcript,
        Self::Patch,
        Self::CommandLog,
        Self::TestOutput,
        Self::Evaluation,
    ];

    #[must_use]
    pub const fn default_path(self) -> &'static str {
        match self {
            Self::Instance => "instance.json",
            Self::Prompt => "prompt.txt",
            Self::Transcript => "transcript.jsonl",
            Self::Patch => "patch.diff",
            Self::CommandLog => "commands.jsonl",
            Self::TestOutput => "test_output.txt",
            Self::Evaluation => "evaluation.json",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArtifactDescriptor {
    pub role: ArtifactRole,
    pub path: PathBuf,
    pub bytes: u64,
    pub sha256: String,
}

/// A complete, deterministic inventory of the evidence for one attempt.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArtifactManifest {
    pub schema_version: u32,
    pub artifacts: Vec<ArtifactDescriptor>,
}

impl ArtifactManifest {
    /// Hash regular files below `root`. Every required role and a unique path
    /// for each role are mandatory.
    pub fn build(root: &Path, files: &[(ArtifactRole, PathBuf)]) -> Result<Self, EvalError> {
        let mut artifacts = Vec::with_capacity(files.len());
        for (role, relative) in files {
            validate_artifact_path(relative)?;
            let (bytes, sha256) = hash_artifact(root, relative)?;
            artifacts.push(ArtifactDescriptor {
                role: *role,
                path: relative.clone(),
                bytes,
                sha256,
            });
        }
        artifacts.sort_by_key(|artifact| artifact.role);
        let manifest = Self { schema_version: ARTIFACT_SCHEMA_VERSION, artifacts };
        manifest.validate()?;
        Ok(manifest)
    }

    pub fn load(root: &Path) -> Result<Self, EvalError> {
        let path = root.join(ARTIFACT_MANIFEST_FILE);
        let bytes = fs::read(&path).map_err(|error| EvalError::io(&path, error))?;
        let manifest: Self =
            serde_json::from_slice(&bytes).map_err(|error| EvalError::json(&path, error))?;
        manifest.validate()?;
        Ok(manifest)
    }

    /// Verify both manifest structure and every file's current size and digest.
    pub fn verify_files(&self, root: &Path) -> Result<(), EvalError> {
        self.validate()?;
        for artifact in &self.artifacts {
            let (bytes, sha256) = hash_artifact(root, &artifact.path)?;
            if bytes != artifact.bytes || sha256 != artifact.sha256 {
                return Err(invalid(format!(
                    "{} does not match the recorded size and SHA-256 digest",
                    artifact.path.display()
                )));
            }
        }
        Ok(())
    }

    /// Verify and atomically persist `artifacts.json` below `root`.
    pub fn save(&self, root: &Path) -> Result<(), EvalError> {
        self.verify_files(root)?;
        write_json_atomic(&root.join(ARTIFACT_MANIFEST_FILE), self)
    }

    pub fn validate(&self) -> Result<(), EvalError> {
        if self.schema_version != ARTIFACT_SCHEMA_VERSION {
            return Err(invalid(format!(
                "unsupported schema_version {}; expected {ARTIFACT_SCHEMA_VERSION}",
                self.schema_version
            )));
        }
        if self.artifacts.len() != ArtifactRole::ALL.len() {
            return Err(invalid(format!(
                "expected {} artifacts, found {}",
                ArtifactRole::ALL.len(),
                self.artifacts.len()
            )));
        }

        let mut roles = BTreeSet::new();
        let mut paths = BTreeSet::new();
        for artifact in &self.artifacts {
            validate_artifact_path(&artifact.path)?;
            if !roles.insert(artifact.role) {
                return Err(invalid(format!("duplicate {:?} artifact", artifact.role)));
            }
            if !paths.insert(&artifact.path) {
                return Err(invalid(format!(
                    "artifact path {} is used more than once",
                    artifact.path.display()
                )));
            }
            if artifact.sha256.len() != 64
                || !artifact
                    .sha256
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
            {
                return Err(invalid(format!(
                    "artifact {} has an invalid lowercase SHA-256 digest",
                    artifact.path.display()
                )));
            }
        }
        for role in ArtifactRole::ALL {
            if !roles.contains(&role) {
                return Err(invalid(format!("missing required {role:?} artifact")));
            }
        }
        Ok(())
    }
}

fn validate_artifact_path(path: &Path) -> Result<(), EvalError> {
    let valid = !path.as_os_str().is_empty()
        && path.is_relative()
        && path.components().all(|component| matches!(component, Component::Normal(_)));
    if !valid || path.to_str().is_none() {
        return Err(invalid(format!(
            "artifact path {} must be a normalized UTF-8 relative path",
            path.display()
        )));
    }
    if path == Path::new(ARTIFACT_MANIFEST_FILE) || path == Path::new("attempt.json") {
        return Err(invalid(format!(
            "artifact path {} is reserved for attempt metadata",
            path.display()
        )));
    }
    Ok(())
}

fn hash_artifact(root: &Path, relative: &Path) -> Result<(u64, String), EvalError> {
    let path = root.join(relative);
    let root = dunce::canonicalize(root).map_err(|error| EvalError::io(root, error))?;
    let canonical = dunce::canonicalize(&path).map_err(|error| EvalError::io(&path, error))?;
    if !canonical.starts_with(&root) {
        return Err(invalid(format!(
            "artifact {} resolves outside the attempt directory",
            relative.display()
        )));
    }
    let metadata = fs::symlink_metadata(&path).map_err(|error| EvalError::io(&path, error))?;
    if !metadata.file_type().is_file() || metadata.file_type().is_symlink() {
        return Err(invalid(format!(
            "artifact {} must be a regular file, not a symlink",
            relative.display()
        )));
    }

    let mut file = File::open(&path).map_err(|error| EvalError::io(&path, error))?;
    let mut hasher = Sha256::new();
    let mut bytes = 0_u64;
    let mut buffer = [0_u8; 16 * 1024];
    loop {
        let read = file.read(&mut buffer).map_err(|error| EvalError::io(&path, error))?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
        bytes = bytes.saturating_add(read as u64);
    }
    Ok((bytes, format!("{:x}", hasher.finalize())))
}

fn invalid(message: impl Into<String>) -> EvalError {
    EvalError::InvalidArtifact(message.into())
}

pub(crate) fn write_json_atomic<T: Serialize>(path: &Path, value: &T) -> Result<(), EvalError> {
    let mut bytes =
        serde_json::to_vec_pretty(value).map_err(|error| EvalError::json(path, error))?;
    bytes.push(b'\n');
    let temporary = path.with_extension("json.tmp");
    let mut file = File::create(&temporary).map_err(|error| EvalError::io(&temporary, error))?;
    file.write_all(&bytes).map_err(|error| EvalError::io(&temporary, error))?;
    file.sync_all().map_err(|error| EvalError::io(&temporary, error))?;
    drop(file);
    fs::rename(&temporary, path).map_err(|error| EvalError::io(path, error))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use tempfile::tempdir;

    use super::*;

    fn files(root: &Path) -> Vec<(ArtifactRole, PathBuf)> {
        ArtifactRole::ALL
            .into_iter()
            .map(|role| {
                let path = PathBuf::from(role.default_path());
                fs::write(root.join(&path), role.default_path()).unwrap();
                (role, path)
            })
            .collect()
    }

    #[test]
    fn builds_loads_and_verifies_complete_inventory() {
        let temp = tempdir().unwrap();
        let manifest = ArtifactManifest::build(temp.path(), &files(temp.path())).unwrap();
        manifest.save(temp.path()).unwrap();
        let loaded = ArtifactManifest::load(temp.path()).unwrap();
        assert_eq!(loaded, manifest);
        loaded.verify_files(temp.path()).unwrap();
        assert!(loaded.artifacts.windows(2).all(|pair| pair[0].role < pair[1].role));
    }

    #[test]
    fn rejects_missing_roles_and_unsafe_paths() {
        let temp = tempdir().unwrap();
        let mut files = files(temp.path());
        files.pop();
        assert!(
            ArtifactManifest::build(temp.path(), &files)
                .unwrap_err()
                .to_string()
                .contains("expected 7 artifacts")
        );

        let files = vec![(ArtifactRole::Patch, PathBuf::from("../patch.diff"))];
        assert!(ArtifactManifest::build(temp.path(), &files).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn rejects_artifact_symlinks_that_escape_the_attempt() {
        use std::os::unix::fs::symlink;

        let temp = tempdir().unwrap();
        let outside = tempdir().unwrap();
        let files = files(temp.path());
        let patch = temp.path().join(ArtifactRole::Patch.default_path());
        fs::remove_file(&patch).unwrap();
        let external = outside.path().join("patch.diff");
        fs::write(&external, "outside").unwrap();
        symlink(external, patch).unwrap();
        assert!(ArtifactManifest::build(temp.path(), &files).is_err());
    }

    #[test]
    fn detects_content_changes_after_manifest_creation() {
        let temp = tempdir().unwrap();
        let files = files(temp.path());
        let manifest = ArtifactManifest::build(temp.path(), &files).unwrap();
        fs::write(temp.path().join(ArtifactRole::Patch.default_path()), "tampered").unwrap();
        assert!(manifest.verify_files(temp.path()).unwrap_err().to_string().contains("digest"));
    }
}
