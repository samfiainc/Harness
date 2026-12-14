//! SWE-bench records as tasks for the `harness-eval` runner.

use std::path::Path;

use harness_eval::{
    Suite, SuiteManifest, TASK_SCHEMA_VERSION, TaskSpec, Verifier, WorkspaceSource,
};

use crate::{DatasetManifest, EvalError, SweBenchInstance};

/// Agent deadline for SWE-bench tasks unless the run overrides it.
pub const DEFAULT_TASK_TIMEOUT_MS: u64 = 30 * 60 * 1000;

/// Printed at the top of every report for a suite built from SWE-bench.
pub const SUITE_NOTE: &str = "This run only produces patches. \"Passed\" below means the attempt \
    left a non-empty diff, nothing more. Whether an instance is resolved is decided by the \
    official SWE-bench evaluation harness run on the exported predictions; no SWE-bench score \
    can be read from this report.";

impl SweBenchInstance {
    /// The directory name a local clone of this instance's repository is
    /// expected under: `owner__name`, the same convention as instance ids.
    #[must_use]
    pub fn repository_directory_name(&self) -> String {
        self.repo.replace('/', "__")
    }

    /// The instruction given to the agent: the issue text, framed.
    ///
    /// Only `problem_statement` is included. `hints_text` (later discussion
    /// on the issue), the gold `patch`, the `test_patch` and the names of the
    /// tests used for grading are never shown.
    #[must_use]
    pub fn prompt(&self) -> String {
        format!(
            "You are working in a checkout of the repository {repo}. Resolve the issue below by \
             changing the source code in this working directory. Do not modify or add tests; \
             the change is evaluated by tests you cannot see. Do not commit: leave your changes \
             in the working tree.\n\n<issue>\n{issue}\n</issue>\n",
            repo = self.repo,
            issue = self.problem_statement.trim_end(),
        )
    }

    /// Turn the record into a runner task.
    ///
    /// The workspace is a clone of `<repositories>/<owner>__<name>` checked
    /// out at `base_commit`. That directory must be a local clone containing
    /// the commit: nothing is fetched. The verifier only requires a
    /// non-empty diff, because resolving an instance can only be judged by
    /// the official harness (see [`SUITE_NOTE`]).
    pub fn to_task(&self, repositories: impl AsRef<Path>) -> Result<TaskSpec, EvalError> {
        self.validate()?;
        let repositories = std::path::absolute(repositories.as_ref())
            .map_err(|error| EvalError::io(repositories.as_ref(), error))?;
        let mut tags = vec![self.repo.clone()];
        tags.extend(self.difficulty.clone());
        let task = TaskSpec {
            schema_version: TASK_SCHEMA_VERSION,
            id: self.instance_id.clone(),
            title: format!("{} ({})", self.instance_id, self.repo),
            category: "swe-bench".to_owned(),
            tags,
            prompt: self.prompt(),
            workspace: WorkspaceSource::Git {
                repository: repositories.join(self.repository_directory_name()),
                commit: self.base_commit.clone(),
            },
            requires: Vec::new(),
            timeout_ms: None,
            verifier: Verifier::Diff {
                allowed: Vec::new(),
                protected: Vec::new(),
                require_changes: true,
            },
            reference_script: None,
            root: repositories,
        };
        task.validate().map_err(|error| EvalError::InvalidTask(error.to_string()))?;
        Ok(task)
    }
}

impl DatasetManifest {
    /// Turn every instance into a runner task. See
    /// [`SweBenchInstance::to_task`] for what `repositories` must contain.
    pub fn to_suite(&self, repositories: impl AsRef<Path>) -> Result<Suite, EvalError> {
        self.validate()?;
        let tasks = self
            .instances
            .iter()
            .map(|instance| instance.to_task(repositories.as_ref()))
            .collect::<Result<Vec<_>, _>>()?;
        let mut manifest = SuiteManifest::new(self.name.clone());
        manifest.description =
            format!("SWE-bench instances from {} at {}", self.name, self.revision);
        manifest.default_timeout_ms = DEFAULT_TASK_TIMEOUT_MS;
        manifest.note = Some(SUITE_NOTE.to_owned());
        Suite::new(manifest, tasks).map_err(|error| EvalError::InvalidTask(error.to_string()))
    }
}
