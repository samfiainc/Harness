use std::path::{Component, Path, PathBuf};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use tokio::fs;
use uuid::Uuid;

use crate::{
    EvalError, TerminalBenchTask,
    fs::{atomic_write, write_json},
    verifier::VerifierResult,
};

pub const ATTEMPT_SCHEMA_VERSION: u32 = 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttemptPhase {
    AgentRunning,
    AgentFinished,
    VerifierRunning,
    VerifierFinished,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AttemptRecord {
    pub schema_version: u32,
    pub attempt_id: String,
    pub task_id: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub phase: AttemptPhase,
}

#[derive(Clone, Debug)]
pub struct Attempt {
    pub(crate) record: AttemptRecord,
    pub(crate) task: TerminalBenchTask,
    pub(crate) directory: PathBuf,
}

impl Attempt {
    #[must_use]
    pub fn record(&self) -> &AttemptRecord {
        &self.record
    }

    #[must_use]
    pub fn task(&self) -> &TerminalBenchTask {
        &self.task
    }

    #[must_use]
    pub fn directory(&self) -> &Path {
        &self.directory
    }

    #[must_use]
    pub fn workspace(&self) -> PathBuf {
        self.directory.join("workspace")
    }

    #[must_use]
    pub fn verifier_directory(&self) -> PathBuf {
        self.directory.join("verifier")
    }

    #[must_use]
    pub(crate) fn result_path(&self) -> PathBuf {
        self.verifier_directory().join("result.json")
    }

    #[must_use]
    pub(crate) fn command_path(&self) -> PathBuf {
        self.verifier_directory().join("command.json")
    }

    /// Persist the caller's JSONL transcript without interpreting or truncating it.
    pub async fn record_agent_transcript(&self, contents: &[u8]) -> Result<(), EvalError> {
        atomic_write(&self.directory.join("agent/transcript.jsonl"), contents).await
    }

    pub async fn finish_agent(&mut self) -> Result<(), EvalError> {
        self.require_phase(&[AttemptPhase::AgentRunning], "finish agent")?;
        let completed_at = Utc::now();
        write_json(&self.directory.join("agent/completed.json"), &PhaseMarker { completed_at })
            .await?;
        self.set_phase(AttemptPhase::AgentFinished).await
    }

    pub async fn verifier_result(&self) -> Result<Option<VerifierResult>, EvalError> {
        match fs::read(self.result_path()).await {
            Ok(bytes) => Ok(Some(serde_json::from_slice(&bytes)?)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(EvalError::io(self.result_path(), error)),
        }
    }

    pub(crate) fn require_phase(
        &self,
        allowed: &[AttemptPhase],
        operation: &'static str,
    ) -> Result<(), EvalError> {
        if allowed.contains(&self.record.phase) {
            return Ok(());
        }
        Err(EvalError::InvalidAttemptState {
            attempt_id: self.record.attempt_id.clone(),
            operation,
            phase: format!("{:?}", self.record.phase),
        })
    }

    pub(crate) async fn set_phase(&mut self, phase: AttemptPhase) -> Result<(), EvalError> {
        let mut updated = self.record.clone();
        updated.phase = phase;
        updated.updated_at = Utc::now();
        write_json(&self.directory.join("attempt.json"), &updated).await?;
        self.record = updated;
        Ok(())
    }
}

#[derive(Clone, Debug)]
pub struct AttemptStore {
    root: PathBuf,
}

impl AttemptStore {
    pub async fn new(root: impl Into<PathBuf>) -> Result<Self, EvalError> {
        let root = root.into();
        fs::create_dir_all(&root).await.map_err(|error| EvalError::io(&root, error))?;
        let root = fs::canonicalize(&root).await.map_err(|error| EvalError::io(&root, error))?;
        Ok(Self { root })
    }

    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    pub async fn create(&self, task: &TerminalBenchTask) -> Result<Attempt, EvalError> {
        validate_component(&task.id)?;
        task.manifest.validate(task.manifest_path())?;
        let parent = self.root.join(&task.id);
        fs::create_dir_all(&parent).await.map_err(|error| EvalError::io(&parent, error))?;
        let (attempt_id, directory) = self.create_unique_directory(&parent).await?;
        fs::create_dir(directory.join("workspace"))
            .await
            .map_err(|error| EvalError::io(directory.join("workspace"), error))?;
        fs::create_dir(directory.join("agent"))
            .await
            .map_err(|error| EvalError::io(directory.join("agent"), error))?;
        fs::create_dir(directory.join("verifier"))
            .await
            .map_err(|error| EvalError::io(directory.join("verifier"), error))?;
        write_json(&directory.join("task.json"), task).await?;
        atomic_write(&directory.join("instruction.md"), task.manifest.instruction.as_bytes())
            .await?;
        let now = Utc::now();
        let record = AttemptRecord {
            schema_version: ATTEMPT_SCHEMA_VERSION,
            attempt_id,
            task_id: task.id.clone(),
            created_at: now,
            updated_at: now,
            phase: AttemptPhase::AgentRunning,
        };
        write_json(&directory.join("attempt.json"), &record).await?;
        Ok(Attempt { record, task: task.clone(), directory })
    }

    /// Classify durable artifacts. A single writer must own an attempt while it is running.
    ///
    /// An interrupted verifier is rerun; a syntactically valid terminal result is never rerun.
    /// Malformed or inconsistent artifacts require manual repair instead of being overwritten.
    pub async fn classify(
        &self,
        task_id: &str,
        attempt_id: &str,
    ) -> Result<ResumeClassification, EvalError> {
        validate_component(task_id)?;
        validate_component(attempt_id)?;
        let directory = self.root.join(task_id).join(attempt_id);
        let record_path = directory.join("attempt.json");
        let record: AttemptRecord = match read_for_resume(&record_path).await {
            Ok(record) => record,
            Err(ResumeRead::NotFound) => {
                if directory.is_dir() {
                    return Ok(corrupt(attempt_id, "attempt record is missing"));
                }
                return Err(EvalError::AttemptNotFound {
                    task_id: task_id.to_owned(),
                    attempt_id: attempt_id.to_owned(),
                });
            }
            Err(ResumeRead::Io(error)) => return Err(error),
            Err(ResumeRead::Corrupt(reason)) => {
                return Ok(corrupt(attempt_id, reason));
            }
        };
        if record.schema_version != ATTEMPT_SCHEMA_VERSION
            || record.attempt_id != attempt_id
            || record.task_id != task_id
        {
            return Ok(corrupt(attempt_id, "attempt identity or schema version does not match"));
        }
        let task: TerminalBenchTask = match read_for_resume(&directory.join("task.json")).await {
            Ok(task) => task,
            Err(ResumeRead::NotFound) => {
                return Ok(corrupt(attempt_id, "task snapshot is missing"));
            }
            Err(ResumeRead::Io(error)) => return Err(error),
            Err(ResumeRead::Corrupt(reason)) => return Ok(corrupt(attempt_id, reason)),
        };
        if task.id != task_id {
            return Ok(corrupt(attempt_id, "task snapshot identity does not match"));
        }
        let attempt = Attempt { record, task, directory };
        let result: Option<VerifierResult> = match read_for_resume(&attempt.result_path()).await {
            Ok(result) => Some(result),
            Err(ResumeRead::NotFound) => None,
            Err(ResumeRead::Io(error)) => return Err(error),
            Err(ResumeRead::Corrupt(reason)) => return Ok(corrupt(attempt_id, reason)),
        };
        if let Some(result) = &result {
            if result.schema_version != ATTEMPT_SCHEMA_VERSION
                || result.attempt_id != attempt_id
                || result.task_id != task_id
            {
                return Ok(corrupt(
                    attempt_id,
                    "verifier result identity or schema does not match",
                ));
            }
        }
        Ok(match (attempt.record.phase, result) {
            (AttemptPhase::AgentRunning, None) => ResumeClassification::ResumeAgent(attempt),
            (AttemptPhase::AgentFinished | AttemptPhase::VerifierRunning, None) => {
                ResumeClassification::RunVerifier(attempt)
            }
            (AttemptPhase::VerifierRunning | AttemptPhase::VerifierFinished, Some(result)) => {
                ResumeClassification::Verified { attempt, result }
            }
            (AttemptPhase::VerifierFinished, None) => {
                corrupt(attempt_id, "attempt is marked verified but its result is missing")
            }
            (AttemptPhase::AgentRunning | AttemptPhase::AgentFinished, Some(_)) => {
                corrupt(attempt_id, "verifier result exists before verification started")
            }
        })
    }

    async fn create_unique_directory(&self, parent: &Path) -> Result<(String, PathBuf), EvalError> {
        for _ in 0..8 {
            let attempt_id = Uuid::new_v4().simple().to_string();
            let directory = parent.join(&attempt_id);
            match fs::create_dir(&directory).await {
                Ok(()) => return Ok((attempt_id, directory)),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(EvalError::io(directory, error)),
            }
        }
        Err(EvalError::io(
            parent,
            std::io::Error::other("could not allocate a unique attempt directory"),
        ))
    }
}

#[derive(Debug)]
pub enum ResumeClassification {
    ResumeAgent(Attempt),
    RunVerifier(Attempt),
    Verified { attempt: Attempt, result: VerifierResult },
    Corrupt { attempt_id: String, reason: String },
}

impl ResumeClassification {
    #[must_use]
    pub fn attempt(&self) -> Option<&Attempt> {
        match self {
            Self::ResumeAgent(attempt) | Self::RunVerifier(attempt) => Some(attempt),
            Self::Verified { attempt, .. } => Some(attempt),
            Self::Corrupt { .. } => None,
        }
    }
}

#[derive(Serialize)]
struct PhaseMarker {
    completed_at: DateTime<Utc>,
}

enum ResumeRead {
    NotFound,
    Io(EvalError),
    Corrupt(String),
}

async fn read_for_resume<T: for<'de> Deserialize<'de>>(path: &Path) -> Result<T, ResumeRead> {
    let bytes = match fs::read(path).await {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(ResumeRead::NotFound);
        }
        Err(error) => return Err(ResumeRead::Io(EvalError::io(path, error))),
    };
    serde_json::from_slice(&bytes).map_err(|error| {
        ResumeRead::Corrupt(format!("invalid JSON in {}: {error}", path.display()))
    })
}

fn corrupt(attempt_id: &str, reason: impl Into<String>) -> ResumeClassification {
    ResumeClassification::Corrupt { attempt_id: attempt_id.to_owned(), reason: reason.into() }
}

pub(crate) fn validate_component(value: &str) -> Result<(), EvalError> {
    let mut components = Path::new(value).components();
    if !value.is_empty()
        && matches!(components.next(), Some(Component::Normal(_)))
        && components.next().is_none()
    {
        return Ok(());
    }
    Err(EvalError::InvalidAttemptId(value.to_owned()))
}
