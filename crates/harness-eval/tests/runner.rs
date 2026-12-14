//! The suite runner, driven by in-process fake agents.

#![cfg(unix)]

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use async_trait::async_trait;
use harness_eval::{
    ATTEMPT_RESULT_FILE, AgentError, AgentFactory, AgentOutcome, AgentRequest, AgentStatus,
    AttemptResult, ChangeKind, EvalAgent, FINAL_DIFF_FILE, KeepWorkspaces, Outcome, REPORT_FILE,
    RESPONSE_FILE, RESULTS_FILE, RunConfig, RunOutput, SharedAgent, Suite, SuiteManifest,
    SuiteResults, TASK_SCHEMA_VERSION, TaskSpec, TokenUsage, Verifier, WorkspaceSource,
    attempt_directory, run_suite,
};
use serde_json::json;
use tempfile::{TempDir, tempdir};

/// What the fake agent does for one task.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Behaviour {
    /// Write `answer.txt` with the right content.
    Solve,
    /// Write `answer.txt` with the wrong content.
    WrongAnswer,
    /// Solve, but also edit the protected file.
    TouchProtected,
    /// Write a partial file, then never return unless cancelled.
    Hang,
    Fail,
    Panic,
    /// Solve, but report that the run stopped early.
    SolveIncomplete,
}

#[derive(Default)]
struct Recorder {
    calls: Mutex<Vec<(String, u32)>>,
    workspaces: Mutex<Vec<PathBuf>>,
    running: AtomicUsize,
    peak: AtomicUsize,
    cancellations_seen: AtomicUsize,
}

struct FakeAgent {
    behaviours: BTreeMap<String, Behaviour>,
    recorder: Arc<Recorder>,
    delay: Duration,
}

#[async_trait]
impl EvalAgent for FakeAgent {
    async fn run(&self, request: AgentRequest<'_>) -> Result<AgentOutcome, AgentError> {
        let recorder = &self.recorder;
        recorder.calls.lock().unwrap().push((request.task.id.clone(), request.attempt));
        recorder.workspaces.lock().unwrap().push(request.workspace.to_path_buf());
        let running = recorder.running.fetch_add(1, Ordering::SeqCst) + 1;
        recorder.peak.fetch_max(running, Ordering::SeqCst);
        tokio::time::sleep(self.delay).await;
        recorder.running.fetch_sub(1, Ordering::SeqCst);

        std::fs::write(request.attempt_dir.join("transcript.jsonl"), "{}\n").unwrap();
        let write = |name: &str, contents: &str| {
            std::fs::write(request.workspace.join(name), contents).unwrap();
        };
        let behaviour = self.behaviours.get(&request.task.id).copied().unwrap_or(Behaviour::Solve);
        let mut outcome = AgentOutcome::completed(format!("answer for {}", request.task.id));
        outcome.usage =
            TokenUsage { input_tokens: 100, output_tokens: 20, ..TokenUsage::default() };
        outcome.cost_usd = Some(0.25);
        outcome.steps = Some(2);
        outcome.transcript = Some("transcript.jsonl".into());
        match behaviour {
            Behaviour::Solve => write("answer.txt", "42\n"),
            Behaviour::SolveIncomplete => {
                write("answer.txt", "42\n");
                outcome.status = AgentStatus::Incomplete;
                outcome.detail = Some("step limit".into());
            }
            Behaviour::WrongAnswer => write("answer.txt", "41\n"),
            Behaviour::TouchProtected => {
                write("answer.txt", "42\n");
                write("protected.txt", "tampered\n");
            }
            Behaviour::Hang => {
                write("partial.txt", "started\n");
                request.cancellation.cancelled().await;
                recorder.cancellations_seen.fetch_add(1, Ordering::SeqCst);
                std::future::pending::<()>().await;
            }
            Behaviour::Fail => return Err(AgentError::new("the model endpoint refused")),
            Behaviour::Panic => panic!("fake agent panic"),
        }
        Ok(outcome)
    }
}

struct Harness {
    root: TempDir,
    recorder: Arc<Recorder>,
}

impl Harness {
    fn new() -> Self {
        Self { root: tempdir().unwrap(), recorder: Arc::new(Recorder::default()) }
    }

    fn run_dir(&self) -> PathBuf {
        self.root.path().join("run")
    }

    /// A task whose fixture has a protected file and whose verifier wants
    /// `answer.txt` to contain 42 with nothing else changed.
    fn task(&self, id: &str) -> TaskSpec {
        let root = self.root.path().join("suite").join(id);
        std::fs::create_dir_all(root.join("fixture")).unwrap();
        std::fs::write(root.join("fixture/protected.txt"), "original\n").unwrap();
        TaskSpec {
            schema_version: TASK_SCHEMA_VERSION,
            id: id.into(),
            title: format!("Task {id}"),
            category: "unit".into(),
            tags: Vec::new(),
            prompt: format!("Solve {id}."),
            workspace: WorkspaceSource::Fixture { path: "fixture".into(), init_git: false },
            requires: Vec::new(),
            timeout_ms: None,
            verifier: serde_json::from_value(json!({
                "type": "all",
                "verifiers": [
                    {"type": "file", "path": "answer.txt",
                     "matcher": {"type": "exact", "text": "42", "trim": true}},
                    {"type": "diff", "allowed": ["answer.txt"]}
                ]
            }))
            .unwrap(),
            reference_script: None,
            root,
        }
    }

    fn suite(&self, ids: &[&str]) -> Suite {
        Suite::new(SuiteManifest::new("runner-tests"), ids.iter().map(|id| self.task(id)).collect())
            .unwrap()
    }

    fn agent(&self, behaviours: &[(&str, Behaviour)], delay: Duration) -> Arc<dyn AgentFactory> {
        Arc::new(SharedAgent(Arc::new(FakeAgent {
            behaviours: behaviours.iter().map(|(id, b)| ((*id).to_owned(), *b)).collect(),
            recorder: Arc::clone(&self.recorder),
            delay,
        })))
    }

    fn config(&self) -> RunConfig {
        let mut config = RunConfig::new(self.run_dir(), "fake");
        config.workspace_root = Some(self.root.path().join("work"));
        config.grace_period = Duration::from_millis(200);
        config
    }

    async fn run(&self, suite: &Suite, behaviours: &[(&str, Behaviour)]) -> RunOutput {
        run_suite(suite, self.agent(behaviours, Duration::ZERO), self.config()).await.unwrap()
    }

    fn calls(&self) -> Vec<(String, u32)> {
        let mut calls = self.recorder.calls.lock().unwrap().clone();
        calls.sort();
        calls
    }
}

fn attempt<'a>(results: &'a SuiteResults, task: &str, number: u32) -> &'a AttemptResult {
    results.task(task).unwrap().attempts.iter().find(|attempt| attempt.attempt == number).unwrap()
}

#[tokio::test]
async fn outcomes_artifacts_and_reports_are_written() {
    let harness = Harness::new();
    let suite = harness.suite(&["solve", "wrong", "protected", "incomplete"]);
    let output = harness
        .run(
            &suite,
            &[
                ("wrong", Behaviour::WrongAnswer),
                ("protected", Behaviour::TouchProtected),
                ("incomplete", Behaviour::SolveIncomplete),
            ],
        )
        .await;
    let results = &output.results;
    assert!(results.complete);
    assert_eq!((output.executed, output.resumed), (4, 0));
    assert_eq!(attempt(results, "solve", 1).outcome, Outcome::Passed);
    assert_eq!(attempt(results, "wrong", 1).outcome, Outcome::VerifierFailed);
    assert!(attempt(results, "wrong", 1).detail.contains("file check"));
    assert_eq!(attempt(results, "protected", 1).outcome, Outcome::ProtectedFileViolation);
    assert!(attempt(results, "protected", 1).detail.contains("protected.txt"));
    let incomplete = attempt(results, "incomplete", 1);
    assert_eq!(incomplete.outcome, Outcome::Passed, "an early stop is still verified");
    assert!(incomplete.detail.contains("stopped before finishing"));
    assert_eq!(incomplete.agent.as_ref().unwrap().status, AgentStatus::Incomplete);
    assert_eq!(results.summary.strict_pass_rate, Some(0.5));
    assert_eq!(results.summary.cost_usd.unwrap().total, 1.0);
    assert_eq!(results.summary.tokens.input_tokens, 400);

    let solved = attempt(results, "solve", 1);
    let agent = solved.agent.as_ref().unwrap();
    assert_eq!(agent.transcript.as_deref(), Some("transcript.jsonl"));
    assert_eq!(agent.steps, Some(2));
    let diff = solved.diff.as_ref().unwrap();
    assert_eq!(diff.changed_files.len(), 1);
    assert_eq!(diff.changed_files[0].path, "answer.txt");
    assert_eq!(diff.changed_files[0].change, ChangeKind::Added);
    assert!(solved.timings.started_at_unix_ms > 0);
    assert!(solved.verification.as_ref().unwrap().passed());

    let directory = attempt_directory(&harness.run_dir(), "solve", 1);
    assert!(std::fs::read_to_string(directory.join(FINAL_DIFF_FILE)).unwrap().contains("+42"));
    assert_eq!(std::fs::read_to_string(directory.join(RESPONSE_FILE)).unwrap(), "answer for solve");
    assert!(directory.join("transcript.jsonl").is_file(), "agent artifacts survive");
    let stored: AttemptResult =
        serde_json::from_slice(&std::fs::read(directory.join(ATTEMPT_RESULT_FILE)).unwrap())
            .unwrap();
    assert_eq!(&stored, solved);

    let loaded = SuiteResults::load(harness.run_dir().join(RESULTS_FILE)).await.unwrap();
    assert_eq!(&loaded, results);
    let report = std::fs::read_to_string(harness.run_dir().join(REPORT_FILE)).unwrap();
    assert!(report.contains("| Pass rate | 50.0% (2 of 4 evaluated tasks passed every attempt) |"));
    assert!(report.contains("`protected_file_violation` | 1 |"));

    // Workspaces are temporary, isolated from each other, and the fixture is untouched.
    let workspaces = harness.recorder.workspaces.lock().unwrap().clone();
    assert_eq!(workspaces.len(), 4);
    assert!(workspaces.iter().all(|workspace| !workspace.exists()));
    let unique: std::collections::BTreeSet<_> = workspaces.iter().collect();
    assert_eq!(unique.len(), 4);
    let fixture = harness.root.path().join("suite/protected/fixture");
    assert_eq!(std::fs::read_to_string(fixture.join("protected.txt")).unwrap(), "original\n");
    assert!(!fixture.join("answer.txt").exists());
    assert!(std::fs::read_dir(harness.root.path().join("work")).unwrap().next().is_none());
}

#[tokio::test]
async fn deadlines_cancel_the_agent_and_keep_its_partial_diff() {
    let harness = Harness::new();
    let suite = harness.suite(&["hang", "solve"]);
    let mut config = harness.config();
    config.timeout = Some(Duration::from_millis(150));
    config.parallelism = 2;
    let factory = harness.agent(&[("hang", Behaviour::Hang)], Duration::ZERO);
    let started = std::time::Instant::now();
    let output = run_suite(&suite, factory, config).await.unwrap();
    assert!(started.elapsed() < Duration::from_secs(20));
    let hung = attempt(&output.results, "hang", 1);
    assert_eq!(hung.outcome, Outcome::Timeout);
    assert!(hung.detail.contains("150 ms"));
    assert!(hung.agent.is_none());
    assert!(hung.verification.is_none(), "a timed-out attempt is not verified");
    assert_eq!(hung.diff.as_ref().unwrap().changed_files[0].path, "partial.txt");
    assert_eq!(harness.recorder.cancellations_seen.load(Ordering::SeqCst), 1);
    assert_eq!(attempt(&output.results, "solve", 1).outcome, Outcome::Passed);
    assert_eq!(output.results.summary.outcomes["timeout"], 1);
}

#[tokio::test]
async fn per_task_timeouts_apply_when_the_run_sets_none() {
    let harness = Harness::new();
    let mut slow = harness.task("slow");
    slow.timeout_ms = Some(100);
    let suite = Suite::new(SuiteManifest::new("runner-tests"), vec![slow]).unwrap();
    let output = harness.run(&suite, &[("slow", Behaviour::Hang)]).await;
    assert_eq!(attempt(&output.results, "slow", 1).outcome, Outcome::Timeout);
}

#[tokio::test]
async fn agent_errors_panics_and_factory_failures_are_attempt_outcomes() {
    let harness = Harness::new();
    let suite = harness.suite(&["fail", "panic", "solve"]);
    let output =
        harness.run(&suite, &[("fail", Behaviour::Fail), ("panic", Behaviour::Panic)]).await;
    let failed = attempt(&output.results, "fail", 1);
    assert_eq!(failed.outcome, Outcome::AgentError);
    assert!(failed.detail.contains("the model endpoint refused"));
    let panicked = attempt(&output.results, "panic", 1);
    assert_eq!(panicked.outcome, Outcome::AgentError);
    assert!(panicked.detail.contains("panicked"));
    assert_eq!(attempt(&output.results, "solve", 1).outcome, Outcome::Passed);
    assert!(output.results.complete);

    let harness = Harness::new();
    let suite = harness.suite(&["any"]);
    let factory: Arc<dyn AgentFactory> =
        Arc::new(|_task: &TaskSpec, _workspace: &Path| -> Result<Box<dyn EvalAgent>, AgentError> {
            Err(AgentError::new("no credentials configured"))
        });
    let output = run_suite(&suite, factory, harness.config()).await.unwrap();
    let result = attempt(&output.results, "any", 1);
    assert_eq!(result.outcome, Outcome::AgentError);
    assert!(result.detail.contains("no credentials configured"));
}

#[tokio::test]
async fn attempts_multiply_tasks_and_parallelism_is_bounded() {
    let harness = Harness::new();
    let suite = harness.suite(&["a", "b", "c", "d"]);
    let mut config = harness.config();
    config.attempts = 3;
    config.parallelism = 3;
    let factory = harness.agent(&[("b", Behaviour::WrongAnswer)], Duration::from_millis(60));
    let output = run_suite(&suite, factory, config).await.unwrap();
    assert_eq!(output.executed, 12);
    assert_eq!(harness.calls().len(), 12);
    let peak = harness.recorder.peak.load(Ordering::SeqCst);
    assert!((2..=3).contains(&peak), "peak concurrency was {peak}");
    let summary = &output.results.summary;
    assert_eq!((summary.attempts, summary.attempts_passed), (12, 9));
    assert_eq!((summary.tasks_passed_all, summary.tasks_passed_any), (3, 3));
    assert_eq!(output.results.task("a").unwrap().attempts.len(), 3);
    for number in 1..=3 {
        assert!(attempt_directory(&harness.run_dir(), "b", number).join("result.json").is_file());
    }

    let serial = Harness::new();
    let suite = serial.suite(&["a", "b", "c"]);
    let factory = serial.agent(&[], Duration::from_millis(20));
    run_suite(&suite, factory, serial.config()).await.unwrap();
    assert_eq!(serial.recorder.peak.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn finished_attempts_are_reused_and_changed_tasks_rerun() {
    let harness = Harness::new();
    let suite = harness.suite(&["a", "b"]);
    let first = harness.run(&suite, &[("b", Behaviour::WrongAnswer)]).await;
    assert_eq!((first.executed, first.resumed), (2, 0));

    // Same run directory: nothing runs again, failures included.
    let second = harness.run(&suite, &[]).await;
    assert_eq!((second.executed, second.resumed), (0, 2));
    assert_eq!(second.results, first.results);
    assert_eq!(harness.calls().len(), 2);

    // More attempts: only the new ones run.
    let mut config = harness.config();
    config.attempts = 2;
    let third = run_suite(&suite, harness.agent(&[], Duration::ZERO), config).await.unwrap();
    assert_eq!((third.executed, third.resumed), (2, 2));
    assert_eq!(attempt(&third.results, "b", 1).outcome, Outcome::VerifierFailed);
    assert_eq!(attempt(&third.results, "b", 2).outcome, Outcome::Passed);

    // Editing a task invalidates its stored attempts, and only its own.
    let mut edited = harness.suite(&["a", "b"]);
    edited.tasks[1].prompt = "Solve b, carefully.".into();
    let fourth = harness.run(&edited, &[]).await;
    assert_eq!((fourth.executed, fourth.resumed), (1, 1));
    assert_eq!(attempt(&fourth.results, "b", 1).outcome, Outcome::Passed);

    // A corrupt result file is treated as an unfinished attempt.
    let path = attempt_directory(&harness.run_dir(), "a", 1).join(ATTEMPT_RESULT_FILE);
    std::fs::write(&path, "{ truncated").unwrap();
    let fifth = harness.run(&edited, &[]).await;
    assert_eq!((fifth.executed, fifth.resumed), (1, 1));
    assert!(AttemptResult::load(&path).await.is_ok());
}

#[tokio::test]
async fn cancellation_stores_nothing_for_unfinished_attempts_and_resume_completes() {
    let harness = Harness::new();
    let suite = harness.suite(&["a", "b", "c"]);
    let config = harness.config();
    let cancellation = config.cancellation.clone();
    let recorder = Arc::clone(&harness.recorder);
    tokio::spawn(async move {
        // Cancel once the hanging task has started; "a" has finished by then.
        while recorder.calls.lock().unwrap().len() < 2 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
        cancellation.cancel();
    });
    let factory = harness.agent(&[("b", Behaviour::Hang)], Duration::ZERO);
    let started = std::time::Instant::now();
    let output = run_suite(&suite, factory, config).await.unwrap();
    assert!(started.elapsed() < Duration::from_secs(20));
    assert!(!output.results.complete);
    assert_eq!(output.executed, 1);
    assert_eq!(output.results.tasks.len(), 1, "only the finished task is reported");
    assert!(!attempt_directory(&harness.run_dir(), "b", 1).join(ATTEMPT_RESULT_FILE).exists());
    assert!(!attempt_directory(&harness.run_dir(), "c", 1).join(ATTEMPT_RESULT_FILE).exists());
    let report = std::fs::read_to_string(harness.run_dir().join(REPORT_FILE)).unwrap();
    assert!(report.contains("**Incomplete run.**"));

    let resumed = harness.run(&suite, &[]).await;
    assert!(resumed.results.complete);
    assert_eq!((resumed.executed, resumed.resumed), (2, 1));
    assert_eq!(resumed.results.summary.attempts_passed, 3);
}

#[tokio::test]
async fn missing_toolchains_skip_and_are_retried_on_resume() {
    let harness = Harness::new();
    let mut needs = harness.task("needs-tool");
    needs.requires = vec!["harness-eval-missing-toolchain".into()];
    let suite =
        Suite::new(SuiteManifest::new("runner-tests"), vec![needs, harness.task("plain")]).unwrap();
    let output = harness.run(&suite, &[]).await;
    let skipped = attempt(&output.results, "needs-tool", 1);
    assert_eq!(skipped.outcome, Outcome::Skipped);
    assert!(skipped.detail.contains("harness-eval-missing-toolchain"));
    assert!(skipped.agent.is_none());
    assert_eq!(harness.calls(), [("plain".to_owned(), 1)]);
    let summary = &output.results.summary;
    assert_eq!((summary.tasks_evaluated, summary.tasks_skipped), (1, 1));
    assert_eq!(summary.strict_pass_rate, Some(1.0), "skips are excluded from the rate");

    let again = harness.run(&suite, &[]).await;
    assert_eq!((again.executed, again.resumed), (1, 1), "the skip is re-evaluated");
}

#[tokio::test]
async fn broken_fixtures_are_infrastructure_errors_not_agent_failures() {
    let harness = Harness::new();
    let mut broken = harness.task("broken");
    broken.workspace = WorkspaceSource::Fixture { path: "no-such-dir".into(), init_git: false };
    let mut unverifiable = harness.task("unverifiable");
    unverifiable.verifier = serde_json::from_value::<Verifier>(json!({
        "type": "command", "command": {"program": "harness-eval-no-such-verifier"}
    }))
    .unwrap();
    let suite = Suite::new(SuiteManifest::new("runner-tests"), vec![broken, unverifiable]).unwrap();
    let output = harness.run(&suite, &[]).await;
    let broken = attempt(&output.results, "broken", 1);
    assert_eq!(broken.outcome, Outcome::InfrastructureError);
    assert!(broken.detail.contains("no-such-dir"), "{}", broken.detail);
    let unverifiable = attempt(&output.results, "unverifiable", 1);
    assert_eq!(unverifiable.outcome, Outcome::InfrastructureError);
    assert!(unverifiable.detail.contains("could not decide"));
    assert_eq!(harness.calls(), [("unverifiable".to_owned(), 1)]);

    // Infrastructure errors are retried on resume rather than kept.
    let again = harness.run(&suite, &[]).await;
    assert_eq!((again.executed, again.resumed), (2, 0));
}

#[tokio::test]
async fn failed_workspaces_can_be_kept_for_debugging() {
    let harness = Harness::new();
    let suite = harness.suite(&["good", "bad"]);
    let mut config = harness.config();
    config.keep_workspaces = KeepWorkspaces::OnFailure;
    let factory = harness.agent(&[("bad", Behaviour::WrongAnswer)], Duration::ZERO);
    let output = run_suite(&suite, factory, config).await.unwrap();
    let kept: Vec<PathBuf> = harness
        .recorder
        .workspaces
        .lock()
        .unwrap()
        .iter()
        .filter(|workspace| workspace.exists())
        .cloned()
        .collect();
    assert_eq!(kept.len(), 1);
    assert_eq!(std::fs::read_to_string(kept[0].join("answer.txt")).unwrap(), "41\n");
    assert!(attempt(&output.results, "bad", 1).detail.contains("workspace kept at"));
    assert!(!attempt(&output.results, "good", 1).detail.contains("workspace kept"));
}

#[tokio::test]
async fn task_filters_and_invalid_configurations() {
    let harness = Harness::new();
    let suite = harness.suite(&["a", "b", "c"]);
    let mut config = harness.config();
    config.tasks = Some(vec!["c".into(), "a".into()]);
    let output = run_suite(&suite, harness.agent(&[], Duration::ZERO), config).await.unwrap();
    assert_eq!(
        output.results.tasks.iter().map(|task| task.task_id.as_str()).collect::<Vec<_>>(),
        ["a", "c"]
    );

    type Mutation = Box<dyn Fn(&mut RunConfig)>;
    let invalid: Vec<Mutation> = vec![
        Box::new(|config| config.tasks = Some(vec!["missing".into()])),
        Box::new(|config| config.tasks = Some(Vec::new())),
        Box::new(|config| config.attempts = 0),
        Box::new(|config| config.parallelism = 0),
        Box::new(|config| config.timeout = Some(Duration::ZERO)),
        Box::new(|config| config.subject = "has/slash".into()),
    ];
    for mutate in invalid {
        let mut config = harness.config();
        mutate(&mut config);
        let factory = harness.agent(&[], Duration::ZERO);
        assert!(run_suite(&suite, factory, config).await.is_err());
    }
}

#[tokio::test]
async fn progress_reports_every_attempt_once() {
    let harness = Harness::new();
    let suite = harness.suite(&["a", "b"]);
    type Seen = Vec<(String, bool, usize, usize)>;
    let seen: Arc<Mutex<Seen>> = Arc::default();
    let sink = Arc::clone(&seen);
    let mut config = harness.config();
    config.progress = Some(Arc::new(move |progress| {
        sink.lock().unwrap().push((
            progress.result.task_id.clone(),
            progress.resumed,
            progress.finished,
            progress.total,
        ));
    }));
    run_suite(&suite, harness.agent(&[], Duration::ZERO), config).await.unwrap();
    let mut seen = seen.lock().unwrap().clone();
    seen.sort();
    assert_eq!(seen.len(), 2);
    assert!(seen.iter().all(|(_, resumed, _, total)| !resumed && *total == 2));
    assert_eq!(seen.iter().map(|entry| entry.2).max(), Some(2));
}
