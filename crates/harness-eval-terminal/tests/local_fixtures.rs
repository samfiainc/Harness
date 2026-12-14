#![cfg(unix)]

use std::{path::PathBuf, time::Duration};

use harness_eval_terminal::{
    Attempt, AttemptPhase, AttemptStore, CommandPlan, ResumeClassification, TerminalBenchTask,
    VerifierOutcome,
};
use tempfile::tempdir;
use tokio::fs;

fn fixture_task(name: &str) -> TerminalBenchTask {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/tasks").join(name);
    TerminalBenchTask::load(root).unwrap()
}

fn verifier_plan(attempt: &Attempt) -> CommandPlan {
    attempt
        .verifier_plan("/bin/sh")
        .with_args([attempt.task().root.join("verifier.sh").to_string_lossy()])
        .with_env("PATH", "/usr/bin:/bin")
        .with_env("EXPECTED", "fixture")
}

async fn create_attempt(store: &AttemptStore, task_name: &str) -> Attempt {
    store.create(&fixture_task(task_name)).await.unwrap()
}

async fn write_phase(attempt: &Attempt, phase: AttemptPhase) {
    let mut record = attempt.record().clone();
    record.phase = phase;
    let mut bytes = serde_json::to_vec_pretty(&record).unwrap();
    bytes.push(b'\n');
    fs::write(attempt.directory().join("attempt.json"), bytes).await.unwrap();
}

#[tokio::test]
async fn passing_verifier_persists_complete_artifacts_and_terminal_resume() {
    let temp = tempdir().unwrap();
    let store = AttemptStore::new(temp.path()).await.unwrap();
    let mut attempt = create_attempt(&store, "passing").await;
    let attempt_id = attempt.record().attempt_id.clone();
    assert_eq!(attempt.record().phase, AttemptPhase::AgentRunning);
    assert_eq!(
        fs::read_to_string(attempt.directory().join("instruction.md")).await.unwrap(),
        attempt.task().manifest.instruction
    );
    attempt.record_agent_transcript(b"{\"event\":\"started\"}\n").await.unwrap();
    assert!(matches!(
        store.classify("passing", &attempt_id).await.unwrap(),
        ResumeClassification::ResumeAgent(_)
    ));

    fs::write(attempt.workspace().join("answer.txt"), "fixed\n").await.unwrap();
    attempt.finish_agent().await.unwrap();
    assert!(matches!(
        store.classify("passing", &attempt_id).await.unwrap(),
        ResumeClassification::RunVerifier(_)
    ));
    let result = attempt.run_verifier(&verifier_plan(&attempt)).await.unwrap();
    assert_eq!(result.outcome, VerifierOutcome::Passed);
    assert_eq!(result.exit_code, Some(0));
    assert!(result.stdout.text.contains("verifier passed"));
    assert!(result.stderr.text.contains("fixture stderr"));
    assert!(!result.stdout.truncated);
    assert_eq!(attempt.record().phase, AttemptPhase::VerifierFinished);

    for artifact in [
        "attempt.json",
        "task.json",
        "instruction.md",
        "agent/transcript.jsonl",
        "agent/completed.json",
        "verifier/command.json",
        "verifier/stdout.log",
        "verifier/stderr.log",
        "verifier/result.json",
    ] {
        assert!(attempt.directory().join(artifact).is_file(), "missing {artifact}");
    }
    assert_eq!(
        fs::read_to_string(attempt.directory().join("verifier/stdout.log")).await.unwrap(),
        result.stdout.text
    );
    let command: serde_json::Value = serde_json::from_slice(
        &fs::read(attempt.directory().join("verifier/command.json")).await.unwrap(),
    )
    .unwrap();
    assert_eq!(command["env"]["EXPECTED"], "fixture");
    assert!(command["env"].get("HOME").is_none());
    assert!(attempt.run_verifier(&verifier_plan(&attempt)).await.is_err());

    match store.classify("passing", &attempt_id).await.unwrap() {
        ResumeClassification::Verified { result: resumed, .. } => assert_eq!(resumed, result),
        other => panic!("expected terminal resume, got {other:?}"),
    }
}

#[tokio::test]
async fn failed_verifier_is_a_durable_result_not_an_adapter_error() {
    let temp = tempdir().unwrap();
    let store = AttemptStore::new(temp.path()).await.unwrap();
    let mut attempt = create_attempt(&store, "passing").await;
    let attempt_id = attempt.record().attempt_id.clone();
    attempt.finish_agent().await.unwrap();
    let result = attempt.run_verifier(&verifier_plan(&attempt)).await.unwrap();
    assert_eq!(result.outcome, VerifierOutcome::Failed);
    assert_eq!(result.exit_code, Some(1));
    assert!(result.stderr.text.contains("answer.txt is missing"));
    assert!(matches!(
        store.classify("passing", &attempt_id).await.unwrap(),
        ResumeClassification::Verified { .. }
    ));
}

#[tokio::test]
async fn timeout_kills_the_process_group_and_captures_partial_output() {
    let temp = tempdir().unwrap();
    let store = AttemptStore::new(temp.path()).await.unwrap();
    let mut attempt = create_attempt(&store, "timeout").await;
    let attempt_id = attempt.record().attempt_id.clone();
    attempt.finish_agent().await.unwrap();
    let result = tokio::time::timeout(
        Duration::from_secs(5),
        attempt.run_verifier(&verifier_plan(&attempt)),
    )
    .await
    .expect("descendant kept verifier pipes open")
    .unwrap();
    assert_eq!(result.outcome, VerifierOutcome::TimedOut);
    assert!(result.duration_ms < 5_000);
    assert_eq!(result.stdout.text, "before timeout\n");
    assert_eq!(result.stderr.text, "before timeout stderr\n");
    assert!(!result.stdout.text.contains("unreachable"));
    assert!(attempt.workspace().join("sleep.pid").is_file());
    assert!(matches!(
        store.classify("timeout", &attempt_id).await.unwrap(),
        ResumeClassification::Verified { .. }
    ));
}

#[tokio::test]
async fn verifier_launch_failure_is_retryable_without_a_fabricated_result() {
    let temp = tempdir().unwrap();
    let store = AttemptStore::new(temp.path()).await.unwrap();
    let mut attempt = create_attempt(&store, "passing").await;
    let attempt_id = attempt.record().attempt_id.clone();
    attempt.finish_agent().await.unwrap();
    let missing = attempt.verifier_plan("/definitely/not/a/verifier");
    assert!(attempt.run_verifier(&missing).await.is_err());
    assert_eq!(attempt.record().phase, AttemptPhase::VerifierRunning);
    assert!(attempt.verifier_result().await.unwrap().is_none());
    assert!(matches!(
        store.classify("passing", &attempt_id).await.unwrap(),
        ResumeClassification::RunVerifier(_)
    ));
}

#[tokio::test]
async fn interrupted_verifier_is_rerun_but_a_durable_result_is_not() {
    let temp = tempdir().unwrap();
    let store = AttemptStore::new(temp.path()).await.unwrap();
    let mut attempt = create_attempt(&store, "passing").await;
    let attempt_id = attempt.record().attempt_id.clone();
    fs::write(attempt.workspace().join("answer.txt"), "fixed\n").await.unwrap();
    attempt.finish_agent().await.unwrap();
    write_phase(&attempt, AttemptPhase::VerifierRunning).await;

    let mut resumed = match store.classify("passing", &attempt_id).await.unwrap() {
        ResumeClassification::RunVerifier(attempt) => attempt,
        other => panic!("expected verifier resume, got {other:?}"),
    };
    let result = resumed.run_verifier(&verifier_plan(&resumed)).await.unwrap();
    assert!(result.passed());

    // Simulate a crash after result.json was committed but before attempt.json was updated.
    write_phase(&resumed, AttemptPhase::VerifierRunning).await;
    match store.classify("passing", &attempt_id).await.unwrap() {
        ResumeClassification::Verified { result: resumed_result, .. } => {
            assert_eq!(resumed_result, result);
        }
        other => panic!("valid result must not be rerun, got {other:?}"),
    }
}

#[tokio::test]
async fn output_is_bounded_on_disk_and_in_memory_with_exact_totals() {
    let temp = tempdir().unwrap();
    let store = AttemptStore::new(temp.path()).await.unwrap();
    let mut attempt = create_attempt(&store, "passing").await;
    fs::write(attempt.workspace().join("answer.txt"), "fixed\n").await.unwrap();
    attempt.finish_agent().await.unwrap();
    let script = "i=0; while [ \"$i\" -lt 200 ]; do printf '0123456789abcdef\\n'; i=$((i+1)); done";
    let plan = attempt.verifier_plan("/bin/sh").with_args(["-c", script]).with_output_limit(32);
    let result = attempt.run_verifier(&plan).await.unwrap();
    assert!(result.passed());
    assert_eq!(result.stdout.retained_bytes, 32);
    assert_eq!(result.stdout.total_bytes, 3_400);
    assert!(result.stdout.truncated);
    assert_eq!(result.stdout.text, "0123456789abcdef\n0123456789abcde");
    assert_eq!(
        fs::metadata(attempt.directory().join("verifier/stdout.log")).await.unwrap().len(),
        32
    );
}

#[tokio::test]
async fn corrupt_artifacts_require_repair_instead_of_overwriting() {
    let temp = tempdir().unwrap();
    let store = AttemptStore::new(temp.path()).await.unwrap();
    let attempt = create_attempt(&store, "passing").await;
    let attempt_id = attempt.record().attempt_id.clone();
    fs::write(attempt.directory().join("attempt.json"), b"not json").await.unwrap();
    match store.classify("passing", &attempt_id).await.unwrap() {
        ResumeClassification::Corrupt { reason, .. } => assert!(reason.contains("invalid JSON")),
        other => panic!("expected corrupt resume, got {other:?}"),
    }
}
