use std::{
    fs,
    path::{Path, PathBuf},
};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::{
    ArtifactManifest, EvalError, artifact::write_json_atomic, dataset::validate_instance_id,
};

pub const ATTEMPT_SCHEMA_VERSION: u32 = 1;
pub const ATTEMPT_MANIFEST_FILE: &str = "attempt.json";

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttemptStatus {
    Running,
    Succeeded,
    Failed,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AttemptManifest {
    pub schema_version: u32,
    pub instance_id: String,
    pub attempt: u32,
    pub status: AttemptStatus,
    pub started_at: DateTime<Utc>,
    pub finished_at: Option<DateTime<Utc>>,
}

impl AttemptManifest {
    pub fn new(instance_id: impl Into<String>, attempt: u32) -> Result<Self, EvalError> {
        let manifest = Self {
            schema_version: ATTEMPT_SCHEMA_VERSION,
            instance_id: instance_id.into(),
            attempt,
            status: AttemptStatus::Running,
            started_at: Utc::now(),
            finished_at: None,
        };
        manifest.validate()?;
        Ok(manifest)
    }

    pub fn validate(&self) -> Result<(), EvalError> {
        if self.schema_version != ATTEMPT_SCHEMA_VERSION {
            return Err(invalid(format!(
                "unsupported schema_version {}; expected {ATTEMPT_SCHEMA_VERSION}",
                self.schema_version
            )));
        }
        validate_instance_id(&self.instance_id).map_err(EvalError::InvalidAttempt)?;
        if self.attempt == 0 {
            return Err(invalid("attempt numbers start at 1"));
        }
        match self.status {
            AttemptStatus::Running if self.finished_at.is_some() => {
                return Err(invalid("running attempts must not have finished_at"));
            }
            AttemptStatus::Succeeded | AttemptStatus::Failed if self.finished_at.is_none() => {
                return Err(invalid("terminal attempts must have finished_at"));
            }
            _ => {}
        }
        if self.finished_at.is_some_and(|finished| finished < self.started_at) {
            return Err(invalid("finished_at must not precede started_at"));
        }
        Ok(())
    }
}

/// The runner's next action for a durable attempt directory.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum AttemptAction {
    /// No attempt directory exists; create it before doing any work.
    Start,
    /// A nonterminal attempt exists; resume without discarding its evidence.
    Resume(AttemptManifest),
    /// A terminal attempt and all required digest-verified artifacts exist.
    Skip(AttemptManifest),
}

#[derive(Clone, Debug)]
pub struct AttemptStore {
    root: PathBuf,
}

impl AttemptStore {
    #[must_use]
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn attempt_dir(&self, instance_id: &str, attempt: u32) -> Result<PathBuf, EvalError> {
        validate_coordinates(instance_id, attempt)?;
        Ok(self.root.join(instance_id).join(format!("attempt-{attempt}")))
    }

    /// Inspect an attempt without changing it. Existing directories without a
    /// valid manifest are errors so unrelated or partially initialized data is
    /// never silently overwritten.
    pub fn prepare(&self, instance_id: &str, attempt: u32) -> Result<AttemptAction, EvalError> {
        let directory = self.attempt_dir(instance_id, attempt)?;
        match fs::metadata(&directory) {
            Ok(metadata) if metadata.is_dir() => {}
            Ok(_) => return Err(invalid(format!("{} is not a directory", directory.display()))),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(AttemptAction::Start);
            }
            Err(error) => return Err(EvalError::io(&directory, error)),
        }

        let manifest = self.load(instance_id, attempt)?;
        match manifest.status {
            AttemptStatus::Running => Ok(AttemptAction::Resume(manifest)),
            AttemptStatus::Succeeded | AttemptStatus::Failed => {
                let artifacts = ArtifactManifest::load(&directory)?;
                artifacts.verify_files(&directory)?;
                Ok(AttemptAction::Skip(manifest))
            }
        }
    }

    /// Atomically claim a new attempt directory and persist its running state.
    pub fn start(&self, instance_id: &str, attempt: u32) -> Result<AttemptManifest, EvalError> {
        if self.prepare(instance_id, attempt)? != AttemptAction::Start {
            return Err(invalid(format!("attempt {attempt} for {instance_id:?} already exists")));
        }
        let directory = self.attempt_dir(instance_id, attempt)?;
        let parent =
            directory.parent().ok_or_else(|| invalid("attempt directory has no parent"))?;
        fs::create_dir_all(parent).map_err(|error| EvalError::io(parent, error))?;
        fs::create_dir(&directory).map_err(|error| EvalError::io(&directory, error))?;
        let manifest = AttemptManifest::new(instance_id, attempt)?;
        write_json_atomic(&directory.join(ATTEMPT_MANIFEST_FILE), &manifest)?;
        Ok(manifest)
    }

    pub fn load(&self, instance_id: &str, attempt: u32) -> Result<AttemptManifest, EvalError> {
        let directory = self.attempt_dir(instance_id, attempt)?;
        let path = directory.join(ATTEMPT_MANIFEST_FILE);
        let bytes = fs::read(&path).map_err(|error| EvalError::io(&path, error))?;
        let manifest: AttemptManifest =
            serde_json::from_slice(&bytes).map_err(|error| EvalError::json(&path, error))?;
        manifest.validate()?;
        if manifest.instance_id != instance_id || manifest.attempt != attempt {
            return Err(invalid(format!(
                "manifest identity does not match {instance_id:?} attempt {attempt}"
            )));
        }
        Ok(manifest)
    }

    /// Persist the complete evidence before marking an attempt terminal. A
    /// crash between these writes leaves a resumable running attempt.
    pub fn complete(
        &self,
        instance_id: &str,
        attempt: u32,
        status: AttemptStatus,
        artifacts: &ArtifactManifest,
    ) -> Result<AttemptManifest, EvalError> {
        if status == AttemptStatus::Running {
            return Err(invalid("complete requires a terminal status"));
        }
        let mut manifest = self.load(instance_id, attempt)?;
        if manifest.status != AttemptStatus::Running {
            return Err(invalid(format!(
                "attempt {attempt} for {instance_id:?} is already terminal"
            )));
        }
        let directory = self.attempt_dir(instance_id, attempt)?;
        artifacts.save(&directory)?;
        manifest.status = status;
        manifest.finished_at = Some(std::cmp::max(Utc::now(), manifest.started_at));
        manifest.validate()?;
        write_json_atomic(&directory.join(ATTEMPT_MANIFEST_FILE), &manifest)?;
        Ok(manifest)
    }
}

fn validate_coordinates(instance_id: &str, attempt: u32) -> Result<(), EvalError> {
    validate_instance_id(instance_id).map_err(EvalError::InvalidAttempt)?;
    if attempt == 0 {
        return Err(invalid("attempt numbers start at 1"));
    }
    Ok(())
}

fn invalid(message: impl Into<String>) -> EvalError {
    EvalError::InvalidAttempt(message.into())
}
