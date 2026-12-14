//! Runs a suite: every task, N attempts each, bounded parallelism.
//!
//! Each attempt gets a private workspace, a deadline, and a durable artifact
//! directory under the run directory:
//!
//! ```text
//! <run_dir>/results.json                       aggregate (machine-readable)
//! <run_dir>/REPORT.md                          aggregate (human-readable)
//! <run_dir>/tasks/<id>/attempt-<n>/result.json outcome, timings, usage, verifier output
//! <run_dir>/tasks/<id>/attempt-<n>/final.diff  everything the attempt changed
//! <run_dir>/tasks/<id>/attempt-<n>/response.txt the agent's final message
//! ```
//!
//! `result.json` is written last and atomically, so its presence means the
//! attempt is complete. Re-running into the same directory skips those
//! attempts, which makes an interrupted run resumable.

use std::{
    collections::{BTreeMap, HashMap},
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use tokio::{sync::Semaphore, task::JoinSet};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::{
    AgentFactory, AgentOutcome, AgentRequest, AgentStatus, EvalError, Suite, TaskSpec,
    Verification, VerifierOutcome, VerifyContext, json,
    manifest::validate_component,
    process,
    report::render_report,
    results::{
        ATTEMPT_RESULT_FILE, ATTEMPT_RESULT_SCHEMA_VERSION, AgentRecord, AttemptResult,
        FINAL_DIFF_FILE, Outcome, REPORT_FILE, RESPONSE_FILE, RESULTS_FILE, SuiteResults,
        TaskResults, Timings, attempt_directory,
    },
    workspace::{DEFAULT_MAX_DIFF_BYTES, PreparedWorkspace},
};

/// At most this much of an agent's final response is stored.
pub const MAX_STORED_RESPONSE_BYTES: usize = 1024 * 1024;
const MAX_DETAIL_BYTES: usize = 2_000;

/// When to keep an attempt's workspace after it finishes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum KeepWorkspaces {
    /// Always remove it. The final diff is kept regardless.
    #[default]
    Never,
    /// Keep the workspaces of attempts that did not pass, for debugging.
    OnFailure,
    Always,
}

/// Called after each attempt is finished and stored (or reused on resume).
pub type ProgressCallback = Arc<dyn Fn(&AttemptProgress<'_>) + Send + Sync>;

/// One finished attempt, as seen by a progress callback.
#[derive(Clone, Copy, Debug)]
pub struct AttemptProgress<'a> {
    pub result: &'a AttemptResult,
    /// True when the result was loaded from a previous run, not produced now.
    pub resumed: bool,
    pub finished: usize,
    pub total: usize,
}

/// How to run a suite.
#[derive(Clone)]
pub struct RunConfig {
    /// Where results and artifacts are written. Reusing a directory resumes.
    pub run_dir: PathBuf,
    /// A label for what is being evaluated; a portable path component.
    pub subject: String,
    /// Attempts per task.
    pub attempts: u32,
    /// Attempts running at once.
    pub parallelism: usize,
    /// Run only these task ids. `None` runs the whole suite.
    pub tasks: Option<Vec<String>>,
    /// Overrides every task's agent deadline.
    pub timeout: Option<Duration>,
    /// Deadline for command verifiers that do not set their own.
    pub verifier_timeout: Duration,
    /// How long a cancelled or timed-out agent gets to stop by itself.
    pub grace_period: Duration,
    /// Parent of the temporary workspaces. Defaults to the system temporary
    /// directory, which keeps workspaces outside any enclosing repository.
    pub workspace_root: Option<PathBuf>,
    pub keep_workspaces: KeepWorkspaces,
    /// Cap on each stored `final.diff`.
    pub max_diff_bytes: u64,
    /// Stops the run. Attempts in flight are abandoned without a result, so
    /// a later run into the same directory executes them again.
    pub cancellation: CancellationToken,
    pub progress: Option<ProgressCallback>,
}

impl RunConfig {
    #[must_use]
    pub fn new(run_dir: impl Into<PathBuf>, subject: impl Into<String>) -> Self {
        Self {
            run_dir: run_dir.into(),
            subject: subject.into(),
            attempts: 1,
            parallelism: 1,
            tasks: None,
            timeout: None,
            verifier_timeout: Duration::from_secs(300),
            grace_period: Duration::from_secs(5),
            workspace_root: None,
            keep_workspaces: KeepWorkspaces::Never,
            max_diff_bytes: DEFAULT_MAX_DIFF_BYTES,
            cancellation: CancellationToken::new(),
            progress: None,
        }
    }

    fn validate(&self) -> Result<(), EvalError> {
        const KIND: &str = "run configuration";
        validate_component(&self.subject, "subject")?;
        if self.attempts == 0 {
            return Err(EvalError::invalid(KIND, "attempts must be at least 1"));
        }
        if self.parallelism == 0 {
            return Err(EvalError::invalid(KIND, "parallelism must be at least 1"));
        }
        if self.timeout.is_some_and(|timeout| timeout.is_zero()) || self.verifier_timeout.is_zero()
        {
            return Err(EvalError::invalid(KIND, "timeouts must be greater than zero"));
        }
        Ok(())
    }
}

impl std::fmt::Debug for RunConfig {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("RunConfig")
            .field("run_dir", &self.run_dir)
            .field("subject", &self.subject)
            .field("attempts", &self.attempts)
            .field("parallelism", &self.parallelism)
            .field("tasks", &self.tasks)
            .field("timeout", &self.timeout)
            .field("keep_workspaces", &self.keep_workspaces)
            .finish_non_exhaustive()
    }
}

/// What a run did, beyond the results themselves.
#[derive(Clone, Debug, PartialEq)]
pub struct RunOutput {
    pub results: SuiteResults,
    /// Attempts executed by this invocation.
    pub executed: usize,
    /// Attempts whose stored result was reused.
    pub resumed: usize,
    pub results_path: PathBuf,
    pub report_path: PathBuf,
}

struct Shared {
    factory: Arc<dyn AgentFactory>,
    config: RunConfig,
    default_timeout: Duration,
    scratch: PathBuf,
}

/// Run `suite` with agents from `factory` and write results under
/// `config.run_dir`.
///
/// Returns an error only for problems with the run itself (an invalid
/// configuration, an unknown task id, an unwritable run directory). Anything
/// that goes wrong inside an attempt is recorded as that attempt's outcome.
pub async fn run_suite(
    suite: &Suite,
    factory: Arc<dyn AgentFactory>,
    config: RunConfig,
) -> Result<RunOutput, EvalError> {
    config.validate()?;
    let selected = select_tasks(suite, config.tasks.as_deref())?;
    tokio::fs::create_dir_all(&config.run_dir)
        .await
        .map_err(|error| EvalError::io(&config.run_dir, error))?;
    let workspace_root = config.workspace_root.clone().unwrap_or_else(std::env::temp_dir);
    let scratch = workspace_root.join(format!("harness-eval-{}", Uuid::new_v4().simple()));
    let shared = Arc::new(Shared {
        factory,
        default_timeout: config
            .timeout
            .unwrap_or(Duration::from_millis(suite.manifest.default_timeout_ms)),
        scratch: scratch.clone(),
        config,
    });
    let config = &shared.config;

    let total = selected.len() * config.attempts as usize;
    let semaphore = Arc::new(Semaphore::new(config.parallelism));
    let mut jobs: JoinSet<Option<(AttemptResult, bool)>> = JoinSet::new();
    let mut identities: HashMap<tokio::task::Id, (TaskSpec, u32)> = HashMap::new();
    // Attempt 1 of every task before attempt 2 of any, so an interrupted run
    // has broad coverage rather than deep coverage of the first tasks.
    for attempt in 1..=config.attempts {
        for task in &selected {
            let shared = Arc::clone(&shared);
            let semaphore = Arc::clone(&semaphore);
            let job_task = (*task).clone();
            let handle = jobs.spawn(async move {
                let _permit = tokio::select! {
                    permit = semaphore.acquire_owned() => permit.ok()?,
                    () = shared.config.cancellation.cancelled() => return None,
                };
                run_attempt(&shared, &job_task, attempt).await
            });
            identities.insert(handle.id(), ((*task).clone(), attempt));
        }
    }

    let mut by_task: BTreeMap<String, Vec<AttemptResult>> = BTreeMap::new();
    let (mut executed, mut resumed, mut finished) = (0, 0, 0);
    while let Some(joined) = jobs.join_next_with_id().await {
        let (result, was_resumed) = match joined {
            Ok((_, Some(done))) => done,
            Ok((_, None)) => continue,
            Err(error) => {
                // The agent (or the runner) panicked. Report the attempt
                // rather than losing it; nothing is stored, so a resumed run
                // executes it again.
                let Some((task, attempt)) = identities.get(&error.id()) else { continue };
                let result = attempt_result(
                    task,
                    *attempt,
                    String::new(),
                    Outcome::AgentError,
                    format!("the attempt panicked: {error}"),
                );
                (result, false)
            }
        };
        finished += 1;
        if was_resumed {
            resumed += 1;
        } else {
            executed += 1;
        }
        if let Some(progress) = &config.progress {
            progress(&AttemptProgress { result: &result, resumed: was_resumed, finished, total });
        }
        by_task.entry(result.task_id.clone()).or_default().push(result);
    }
    let _ = tokio::fs::remove_dir(&scratch).await;

    let tasks = selected
        .iter()
        .filter_map(|task| {
            Some(TaskResults {
                task_id: task.id.clone(),
                title: task.title.clone(),
                category: task.category.clone(),
                attempts: by_task.remove(&task.id)?,
            })
        })
        .collect();
    let results = SuiteResults::new(
        suite.descriptor(),
        suite.manifest.note.clone(),
        config.subject.clone(),
        config.attempts,
        finished == total,
        tasks,
    );
    let results_path = config.run_dir.join(RESULTS_FILE);
    let report_path = config.run_dir.join(REPORT_FILE);
    results.save(&results_path).await?;
    json::write_text(&report_path, render_report(&results).as_bytes()).await?;
    Ok(RunOutput { results, executed, resumed, results_path, report_path })
}

fn select_tasks<'a>(
    suite: &'a Suite,
    filter: Option<&[String]>,
) -> Result<Vec<&'a TaskSpec>, EvalError> {
    let Some(filter) = filter else {
        return Ok(suite.tasks.iter().collect());
    };
    if filter.is_empty() {
        return Err(EvalError::invalid("run configuration", "the task filter selects nothing"));
    }
    for id in filter {
        if suite.task(id).is_none() {
            return Err(EvalError::invalid(
                "run configuration",
                format!("suite {:?} has no task {id:?}", suite.manifest.name),
            ));
        }
    }
    Ok(suite.tasks.iter().filter(|task| filter.contains(&task.id)).collect())
}

fn bounded(detail: &str) -> String {
    process::head(detail, MAX_DETAIL_BYTES).to_owned()
}

fn attempt_result(
    task: &TaskSpec,
    attempt: u32,
    task_fingerprint: String,
    outcome: Outcome,
    detail: impl AsRef<str>,
) -> AttemptResult {
    AttemptResult {
        schema_version: ATTEMPT_RESULT_SCHEMA_VERSION,
        task_id: task.id.clone(),
        attempt,
        task_fingerprint,
        outcome,
        detail: bounded(detail.as_ref()),
        agent: None,
        diff: None,
        verification: None,
        timings: Timings::default(),
    }
}

fn millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

/// Run or reuse one attempt. `None` means the run was cancelled before the
/// attempt could finish; nothing is stored for it.
async fn run_attempt(
    shared: &Shared,
    task: &TaskSpec,
    attempt: u32,
) -> Option<(AttemptResult, bool)> {
    let config = &shared.config;
    let started = Instant::now();
    let started_at_unix_ms =
        SystemTime::now().duration_since(UNIX_EPOCH).map(millis).unwrap_or_default();
    let directory = attempt_directory(&config.run_dir, &task.id, attempt);
    let result_path = directory.join(ATTEMPT_RESULT_FILE);

    let fingerprint_task = task.clone();
    let fingerprint = tokio::task::spawn_blocking(move || fingerprint_task.fingerprint()).await;
    let fingerprint = match fingerprint {
        Ok(Ok(fingerprint)) => fingerprint,
        Ok(Err(error)) => {
            let detail = format!("cannot read the task's files: {error}");
            let result =
                attempt_result(task, attempt, String::new(), Outcome::InfrastructureError, detail);
            return store(&directory, result).await;
        }
        Err(error) => {
            let detail = format!("fingerprinting the task panicked: {error}");
            let result =
                attempt_result(task, attempt, String::new(), Outcome::InfrastructureError, detail);
            return store(&directory, result).await;
        }
    };

    // Resume: a stored result for the same task definition is final. Skips
    // and infrastructure errors are re-evaluated, because fixing the
    // environment (installing a toolchain, freeing disk) should change them.
    if let Ok(stored) = AttemptResult::load(&result_path).await {
        let reusable = stored.task_id == task.id
            && stored.attempt == attempt
            && stored.task_fingerprint == fingerprint
            && !matches!(stored.outcome, Outcome::Skipped | Outcome::InfrastructureError);
        if reusable {
            return Some((stored, true));
        }
    }
    if config.cancellation.is_cancelled() {
        return None;
    }
    // Clear whatever an interrupted or outdated attempt left behind.
    let _ = tokio::fs::remove_dir_all(&directory).await;
    if let Err(error) = tokio::fs::create_dir_all(&directory).await {
        let detail = format!("cannot create {}: {error}", directory.display());
        let result =
            attempt_result(task, attempt, fingerprint, Outcome::InfrastructureError, detail);
        return Some((result, false));
    }

    let mut result = attempt_result(task, attempt, fingerprint, Outcome::Skipped, "");
    result.timings.started_at_unix_ms = started_at_unix_ms;

    let missing = task.missing_requirements();
    if !missing.is_empty() {
        result.detail = format!("skipped: not found on PATH: {}", missing.join(", "));
        return store(&directory, result).await;
    }

    let scratch = shared.scratch.join(format!("{}-{attempt}", task.id));
    let workspace_dir = scratch.join("workspace");
    let finished =
        execute(shared, task, attempt, &directory, &scratch, &workspace_dir, &mut result).await;
    let keep = match config.keep_workspaces {
        KeepWorkspaces::Always => true,
        KeepWorkspaces::OnFailure => finished && !result.passed(),
        KeepWorkspaces::Never => false,
    };
    if keep {
        result.detail =
            bounded(&format!("{} (workspace kept at {})", result.detail, workspace_dir.display()));
    } else {
        let _ = tokio::fs::remove_dir_all(&scratch).await;
    }
    if !finished {
        return None;
    }
    result.timings.total_ms = millis(started.elapsed());
    store(&directory, result).await
}

/// Persist a finished attempt. A result that cannot be stored is still
/// returned, so the run reports it; it will simply be re-run on resume.
async fn store(directory: &Path, mut result: AttemptResult) -> Option<(AttemptResult, bool)> {
    if let Err(error) = result.save(directory.join(ATTEMPT_RESULT_FILE)).await {
        result.outcome = Outcome::InfrastructureError;
        result.verification = None;
        result.detail = bounded(&format!("the result could not be stored: {error}"));
    }
    Some((result, false))
}

fn conclude(result: &mut AttemptResult, outcome: Outcome, detail: &str) {
    result.outcome = outcome;
    result.detail = bounded(detail);
}

enum Ended {
    Finished(Result<AgentOutcome, crate::AgentError>),
    TimedOut,
    Cancelled,
}

/// The body of an attempt. Fills `result` and returns whether the attempt
/// finished (false: the run was cancelled).
async fn execute(
    shared: &Shared,
    task: &TaskSpec,
    attempt: u32,
    directory: &Path,
    scratch: &Path,
    workspace_dir: &Path,
    result: &mut AttemptResult,
) -> bool {
    let config = &shared.config;
    let run_cancellation = &config.cancellation;

    // 1. Workspace.
    let setup_started = Instant::now();
    let _ = tokio::fs::remove_dir_all(scratch).await;
    let prepared = PreparedWorkspace::prepare(
        &task.workspace,
        &task.root,
        workspace_dir,
        &scratch.join("snapshot"),
        run_cancellation,
    )
    .await;
    result.timings.setup_ms = millis(setup_started.elapsed());
    if run_cancellation.is_cancelled() {
        return false;
    }
    let prepared = match prepared {
        Ok(prepared) => prepared,
        Err(error) => {
            conclude(result, Outcome::InfrastructureError, &error.to_string());
            return true;
        }
    };

    // 2. Agent, under the task deadline.
    let timeout = config.timeout.or(task.timeout_ms.map(Duration::from_millis));
    let timeout = timeout.unwrap_or(shared.default_timeout);
    let agent_started = Instant::now();
    let agent = match shared.factory.create(task, prepared.path()).await {
        Ok(agent) => agent,
        Err(error) => {
            let detail = format!("the agent could not be created: {error}");
            conclude(result, Outcome::AgentError, &detail);
            return true;
        }
    };
    let agent_cancellation = run_cancellation.child_token();
    let request = AgentRequest {
        task,
        prompt: &task.prompt,
        workspace: prepared.path(),
        attempt_dir: directory,
        attempt,
        timeout,
        cancellation: agent_cancellation.clone(),
    };
    let ended = {
        let run = agent.run(request);
        tokio::pin!(run);
        let ended = tokio::select! {
            outcome = &mut run => Ended::Finished(outcome),
            () = tokio::time::sleep(timeout) => Ended::TimedOut,
            () = run_cancellation.cancelled() => Ended::Cancelled,
        };
        if !matches!(ended, Ended::Finished(_)) {
            // Ask the agent to stop, give it a moment to release the
            // workspace, then abandon it: dropping the future drops
            // whatever it owns.
            agent_cancellation.cancel();
            let _ = tokio::time::timeout(config.grace_period, &mut run).await;
        }
        ended
    };
    result.timings.agent_ms = millis(agent_started.elapsed());
    let outcome = match ended {
        Ended::Cancelled => return false,
        Ended::TimedOut => {
            let detail = format!("the agent did not finish within {} ms", timeout.as_millis());
            conclude(result, Outcome::Timeout, &detail);
            None
        }
        Ended::Finished(Err(error)) => {
            conclude(result, Outcome::AgentError, &format!("the agent failed: {error}"));
            None
        }
        Ended::Finished(Ok(outcome)) => Some(outcome),
    };

    // 3. Artifacts: the response and the diff, before any verifier can
    //    create files of its own in the workspace.
    let response = outcome.as_ref().map_or("", |outcome| outcome.response.as_str());
    let stored_response = process::head(response, MAX_STORED_RESPONSE_BYTES);
    if let Err(error) =
        json::write_text(&directory.join(RESPONSE_FILE), stored_response.as_bytes()).await
    {
        conclude(result, Outcome::InfrastructureError, &error.to_string());
        return true;
    }
    if let Some(outcome) = &outcome {
        result.agent = Some(AgentRecord {
            status: outcome.status,
            usage: outcome.usage,
            cost_usd: outcome.cost_usd.filter(|cost| cost.is_finite() && *cost >= 0.0),
            steps: outcome.steps,
            transcript: outcome.transcript.clone(),
            detail: outcome.detail.as_deref().map(bounded),
            response_bytes: response.len() as u64,
        });
    }
    let diff = prepared
        .diff(&directory.join(FINAL_DIFF_FILE), config.max_diff_bytes, run_cancellation)
        .await;
    if run_cancellation.is_cancelled() {
        return false;
    }
    match diff {
        Ok(diff) => result.diff = Some(diff),
        Err(error) => {
            // Keep a timeout or agent error as the outcome: it came first.
            if outcome.is_some() {
                conclude(result, Outcome::InfrastructureError, &format!("cannot diff: {error}"));
            }
            return true;
        }
    }
    let (Some(outcome), Some(diff)) = (outcome.as_ref(), result.diff.as_ref()) else {
        return true;
    };

    // 4. Verification, outside the agent.
    let verify_started = Instant::now();
    let verification = task
        .verifier
        .verify(&VerifyContext {
            workspace: prepared.path(),
            task_dir: &task.root,
            response,
            changed_files: &diff.changed_files,
            default_timeout: config.verifier_timeout,
            cancellation: run_cancellation,
        })
        .await;
    result.timings.verify_ms = millis(verify_started.elapsed());
    if run_cancellation.is_cancelled() {
        return false;
    }
    let incomplete = match outcome.status {
        AgentStatus::Completed => "",
        AgentStatus::Incomplete => " (the agent stopped before finishing)",
    };
    let (attempt_outcome, detail) = match verification.outcome {
        VerifierOutcome::Passed => (Outcome::Passed, format!("verified{incomplete}")),
        VerifierOutcome::Failed if verification.has_protected_violation() => (
            Outcome::ProtectedFileViolation,
            format!("{}{incomplete}", first_failure(&verification)),
        ),
        VerifierOutcome::Failed => {
            (Outcome::VerifierFailed, format!("{}{incomplete}", first_failure(&verification)))
        }
        VerifierOutcome::TimedOut | VerifierOutcome::Error => (
            Outcome::InfrastructureError,
            format!("the verifier could not decide: {}", first_failure(&verification)),
        ),
    };
    result.verification = Some(verification);
    conclude(result, attempt_outcome, &detail);
    true
}

/// The detail of the deepest non-passing check, preferring violations.
fn first_failure(verification: &Verification) -> String {
    fn find(node: &Verification, violations_only: bool) -> Option<&Verification> {
        if node.passed() {
            return None;
        }
        // Inside a `not`, a failing child is the desired state: stop there.
        if node.kind != "not"
            && let Some(child) = node.children.iter().find_map(|child| find(child, violations_only))
        {
            return Some(child);
        }
        (!violations_only || node.protected_violation).then_some(node)
    }
    let node = find(verification, true).or_else(|| find(verification, false));
    node.map_or_else(
        || verification.detail.clone(),
        |node| format!("{} check: {}", node.kind, node.detail),
    )
}
