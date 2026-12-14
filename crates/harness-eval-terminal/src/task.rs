//! Terminal-Bench tasks as tasks for the `harness-eval` runner.
//!
//! Terminal-Bench tasks are written to run inside their own container: the
//! instruction, the test script and the solution all assume that
//! environment's paths and packages. The runner in `harness-eval` works on
//! the host. A conversion therefore cannot invent a faithful workspace or
//! verifier, and the caller supplies both through [`HostExecution`]. That is
//! appropriate for tasks you have checked to be host-safe (such as local
//! fixtures); it is **not** how a Terminal-Bench score is produced.

use std::{path::Path, time::Duration};

use harness_eval::{
    CommandSpec, Suite, SuiteManifest, TASK_SCHEMA_VERSION, TaskSpec, Verifier, WorkspaceSource,
};

use crate::{EvalError, HARBOR_TEST_SCRIPT, HarborTask, TerminalBenchTask};

/// Printed at the top of every report for a suite built from Terminal-Bench tasks.
pub const SUITE_NOTE: &str = "These tasks were run on the host by the harness-eval runner, not \
    in their Terminal-Bench container environments under the official harness. The results are \
    not Terminal-Bench scores and must not be reported as such.";

/// How to run a container-oriented task on the host.
#[derive(Clone, Debug, PartialEq)]
pub struct HostExecution {
    /// Where the attempt's starting files come from. Relative paths are
    /// resolved against the task directory.
    pub workspace: WorkspaceSource,
    /// What decides success, evaluated in the attempt workspace.
    pub verifier: Verifier,
    /// Programs that must be on `PATH`; the task is skipped otherwise.
    pub requires: Vec<String>,
}

impl HostExecution {
    /// An empty workspace, verified by running a script from the task
    /// directory with `sh`; it passes when the script exits 0.
    ///
    /// The script runs in the attempt workspace and can find the task
    /// directory in `HARNESS_EVAL_TASK_DIR`. Official Terminal-Bench test
    /// scripts install packages and write to `/logs/verifier`; they are not
    /// expected to work this way.
    #[must_use]
    pub fn script(relative_script: &str, timeout: Duration) -> Self {
        Self {
            workspace: WorkspaceSource::Empty,
            verifier: Verifier::Command {
                command: CommandSpec {
                    program: "sh".to_owned(),
                    args: vec![format!("{{task_dir}}/{relative_script}")],
                    cwd: None,
                    env: std::collections::BTreeMap::new(),
                },
                timeout_ms: Some(millis(timeout)),
                max_output_bytes: harness_eval::DEFAULT_OUTPUT_LIMIT_BYTES,
            },
            requires: vec!["sh".to_owned()],
        }
    }
}

fn millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX).max(1)
}

fn build(
    id: &str,
    root: &Path,
    instruction: &str,
    category: &str,
    tags: Vec<String>,
    agent_timeout: Duration,
    host: HostExecution,
) -> Result<TaskSpec, EvalError> {
    let task = TaskSpec {
        schema_version: TASK_SCHEMA_VERSION,
        id: id.to_owned(),
        title: id.to_owned(),
        category: if category.is_empty() {
            "terminal-bench".to_owned()
        } else {
            category.to_owned()
        },
        tags,
        prompt: instruction.to_owned(),
        workspace: host.workspace,
        requires: host.requires,
        timeout_ms: Some(millis(agent_timeout)),
        verifier: host.verifier,
        reference_script: None,
        root: root.to_path_buf(),
    };
    task.validate().map_err(|error| EvalError::InvalidManifest {
        path: root.to_path_buf(),
        message: format!("cannot be run as a harness-eval task: {error}"),
    })?;
    Ok(task)
}

impl HarborTask {
    /// Turn a Harbor (Terminal-Bench 2.0) task into a runner task with the
    /// task's instruction and agent timeout. See the module documentation
    /// for what `host` must provide and what the result does not mean.
    pub fn to_task(&self, host: HostExecution) -> Result<TaskSpec, EvalError> {
        self.validate()?;
        build(
            &self.id,
            &self.root,
            &self.instruction,
            self.metadata_text("category").unwrap_or_default(),
            self.tags(),
            self.agent_timeout(),
            host,
        )
    }

    /// [`HostExecution::script`] for this task's `tests/test.sh` and
    /// verifier timeout.
    #[must_use]
    pub fn host_test_script(&self) -> HostExecution {
        HostExecution::script(HARBOR_TEST_SCRIPT, self.verifier_timeout())
    }
}

impl TerminalBenchTask {
    /// Turn an original-format (`task.yaml`) task into a runner task.
    pub fn to_task(&self, host: HostExecution) -> Result<TaskSpec, EvalError> {
        self.manifest.validate(self.manifest_path())?;
        build(
            &self.id,
            &self.root,
            &self.manifest.instruction,
            &self.manifest.category,
            self.manifest.tags.clone(),
            self.manifest.agent_timeout(),
            host,
        )
    }
}

/// Collect converted tasks into a suite that carries [`SUITE_NOTE`].
pub fn host_suite(name: impl Into<String>, tasks: Vec<TaskSpec>) -> Result<Suite, EvalError> {
    let mut manifest = SuiteManifest::new(name);
    manifest.note = Some(SUITE_NOTE.to_owned());
    let name = manifest.name.clone();
    Suite::new(manifest, tasks).map_err(|error| EvalError::InvalidManifest {
        path: name.into(),
        message: error.to_string(),
    })
}
