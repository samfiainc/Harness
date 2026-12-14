//! Terminal-Bench task directories run on the host through `harness-eval`.

#![cfg(unix)]

use std::{path::PathBuf, sync::Arc, time::Duration};

use async_trait::async_trait;
use harness_eval::{
    AgentError, AgentOutcome, AgentRequest, EvalAgent, Outcome, REPORT_FILE, RunConfig,
    SharedAgent, Verifier, WorkspaceSource, run_suite,
};
use harness_eval_terminal::{
    HarborTask, HostExecution, SUITE_NOTE, TerminalBenchTask, host_suite, load_harbor_tasks,
};
use tempfile::tempdir;

fn fixtures() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures")
}

/// Writes whatever answer it was constructed with.
struct Writer(&'static str);

#[async_trait]
impl EvalAgent for Writer {
    async fn run(&self, request: AgentRequest<'_>) -> Result<AgentOutcome, AgentError> {
        assert!(request.prompt.contains("answer.txt"), "the instruction is the prompt");
        std::fs::write(request.workspace.join("answer.txt"), self.0)
            .map_err(|error| AgentError::new(error.to_string()))?;
        Ok(AgentOutcome::completed("written"))
    }
}

#[tokio::test]
async fn a_harbor_task_runs_on_the_host_with_its_own_test_script() {
    let tasks = load_harbor_tasks(fixtures().join("harbor")).unwrap();
    assert_eq!(tasks.len(), 1);
    let harbor = &tasks[0];
    assert_eq!(harbor.id, "write-answer");
    assert!(harbor.test_script().is_file());
    assert!(harbor.solution_script().is_file());

    let task = harbor.to_task(harbor.host_test_script()).unwrap();
    assert_eq!(task.prompt, harbor.instruction);
    assert_eq!(task.timeout_ms, Some(30_000));
    assert_eq!(task.category, "fixture");
    assert_eq!(task.tags, ["local", "host-safe"]);
    assert_eq!(task.requires, ["sh"]);
    let suite = host_suite("terminal-fixtures", vec![task]).unwrap();

    for (answer, expected) in [("fixed\n", Outcome::Passed), ("broken\n", Outcome::VerifierFailed)]
    {
        let root = tempdir().unwrap();
        let mut config = RunConfig::new(root.path().join("run"), "writer");
        config.workspace_root = Some(root.path().join("work"));
        let factory = Arc::new(SharedAgent(Arc::new(Writer(answer))));
        let output = run_suite(&suite, factory, config).await.unwrap();
        let attempt = &output.results.tasks[0].attempts[0];
        assert_eq!(attempt.outcome, expected, "{}", attempt.detail);
        let report = std::fs::read_to_string(root.path().join("run").join(REPORT_FILE)).unwrap();
        assert!(report.contains("not Terminal-Bench scores"), "{report}");
    }
    assert_eq!(suite.manifest.note.as_deref(), Some(SUITE_NOTE));
}

#[tokio::test]
async fn an_original_format_task_converts_with_a_caller_supplied_verifier() {
    let legacy = TerminalBenchTask::load(fixtures().join("tasks/passing")).unwrap();
    let host = HostExecution {
        workspace: WorkspaceSource::Empty,
        verifier: serde_json::from_value::<Verifier>(serde_json::json!({
            "type": "file", "path": "answer.txt",
            "matcher": {"type": "exact", "text": "fixed", "trim": true}
        }))
        .unwrap(),
        requires: Vec::new(),
    };
    let task = legacy.to_task(host).unwrap();
    assert_eq!(task.id, "passing");
    assert_eq!(task.timeout_ms, Some(2_000));
    assert_eq!(task.category, "regression");
    assert_eq!(task.prompt, legacy.manifest.instruction);

    let root = tempdir().unwrap();
    let mut config = RunConfig::new(root.path().join("run"), "writer");
    config.workspace_root = Some(root.path().join("work"));
    let suite = host_suite("legacy-fixtures", vec![task]).unwrap();
    let factory = Arc::new(SharedAgent(Arc::new(Writer("fixed"))));
    let output = run_suite(&suite, factory, config).await.unwrap();
    assert_eq!(output.results.tasks[0].attempts[0].outcome, Outcome::Passed);
}

#[test]
fn conversions_reject_unusable_host_plans() {
    let harbor = HarborTask::load(fixtures().join("harbor/write-answer")).unwrap();
    let mut host = HostExecution::script("tests/test.sh", Duration::from_secs(1));
    host.requires = vec!["not a program name".into()];
    let error = harbor.to_task(host).unwrap_err().to_string();
    assert!(error.contains("cannot be run as a harness-eval task"), "{error}");
    assert!(host_suite("empty", Vec::new()).is_err());
}
