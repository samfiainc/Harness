//! Durable per-attempt results and their aggregation into `results.json`.

use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};

use crate::{
    AgentStatus, DiffSummary, EvalError, ManifestDescriptor, TokenUsage, Verification, json,
    manifest::validate_component,
    stats::{Distribution, Interval, Z_95, wilson_interval},
};

pub const ATTEMPT_RESULT_SCHEMA_VERSION: u32 = 1;
pub const SUITE_RESULTS_SCHEMA_VERSION: u32 = 1;
/// The completion marker of an attempt: written last, atomically.
pub const ATTEMPT_RESULT_FILE: &str = "result.json";
pub const FINAL_DIFF_FILE: &str = "final.diff";
pub const RESPONSE_FILE: &str = "response.txt";
pub const RESULTS_FILE: &str = "results.json";
pub const REPORT_FILE: &str = "REPORT.md";

/// How an attempt ended. Exactly one applies.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    /// The agent finished and the verifier passed.
    Passed,
    /// The agent finished but the verifier did not pass.
    VerifierFailed,
    /// The verifier failed because files outside the task's allow-list, or
    /// inside its protected list, were changed.
    ProtectedFileViolation,
    /// The agent did not finish before the task deadline.
    Timeout,
    /// The agent could not be created or reported an error.
    AgentError,
    /// The harness around the agent failed: the workspace could not be
    /// prepared or diffed, or the verifier itself could not run. Says
    /// nothing about the agent.
    InfrastructureError,
    /// Not attempted because a required program is missing. Excluded from
    /// every pass rate.
    Skipped,
}

impl Outcome {
    pub const ALL: [Self; 7] = [
        Self::Passed,
        Self::VerifierFailed,
        Self::ProtectedFileViolation,
        Self::Timeout,
        Self::AgentError,
        Self::InfrastructureError,
        Self::Skipped,
    ];

    /// The snake_case name used in JSON and reports.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Passed => "passed",
            Self::VerifierFailed => "verifier_failed",
            Self::ProtectedFileViolation => "protected_file_violation",
            Self::Timeout => "timeout",
            Self::AgentError => "agent_error",
            Self::InfrastructureError => "infrastructure_error",
            Self::Skipped => "skipped",
        }
    }
}

/// What the agent reported, minus the response text (stored in a file).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentRecord {
    pub status: AgentStatus,
    pub usage: TokenUsage,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_usd: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub steps: Option<u64>,
    /// Where the full transcript is: a session id or a path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transcript: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// Size of the full response; the stored file may be shorter.
    pub response_bytes: u64,
}

/// Wall-clock measurements for one attempt, in milliseconds.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Timings {
    /// When the attempt started, as milliseconds since the Unix epoch.
    pub started_at_unix_ms: u64,
    pub setup_ms: u64,
    pub agent_ms: u64,
    pub verify_ms: u64,
    pub total_ms: u64,
}

/// The durable record of one attempt, stored as `result.json`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AttemptResult {
    pub schema_version: u32,
    pub task_id: String,
    /// One-based.
    pub attempt: u32,
    /// [`crate::TaskSpec::fingerprint`] at the time of the attempt.
    pub task_fingerprint: String,
    pub outcome: Outcome,
    /// A bounded, human-readable explanation of the outcome.
    pub detail: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<AgentRecord>,
    /// What the attempt changed; the full diff is in `final.diff`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diff: Option<DiffSummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verification: Option<Verification>,
    pub timings: Timings,
}

impl AttemptResult {
    #[must_use]
    pub fn passed(&self) -> bool {
        self.outcome == Outcome::Passed
    }

    pub fn validate(&self) -> Result<(), EvalError> {
        if self.schema_version != ATTEMPT_RESULT_SCHEMA_VERSION {
            return Err(EvalError::UnsupportedSchema {
                kind: "attempt result",
                expected: ATTEMPT_RESULT_SCHEMA_VERSION,
                found: self.schema_version,
            });
        }
        validate_component(&self.task_id, "task id")?;
        if self.attempt == 0 {
            return Err(EvalError::invalid("attempt result", "attempt numbers start at 1"));
        }
        let verified = self.verification.as_ref().is_some_and(Verification::passed);
        if self.passed() && !verified {
            return Err(EvalError::invalid(
                "attempt result",
                "a passed attempt must carry a passing verification",
            ));
        }
        if self
            .agent
            .as_ref()
            .and_then(|agent| agent.cost_usd)
            .is_some_and(|cost| !cost.is_finite() || cost < 0.0)
        {
            return Err(EvalError::invalid(
                "attempt result",
                "cost must be finite and non-negative",
            ));
        }
        Ok(())
    }

    pub async fn load(path: impl AsRef<Path>) -> Result<Self, EvalError> {
        let result: Self = json::read(path.as_ref()).await?;
        result.validate()?;
        Ok(result)
    }

    pub async fn save(&self, path: impl AsRef<Path>) -> Result<(), EvalError> {
        self.validate()?;
        json::write(path.as_ref(), self).await
    }
}

/// Where one attempt's artifacts live inside a run directory.
#[must_use]
pub fn attempt_directory(run_dir: &Path, task_id: &str, attempt: u32) -> PathBuf {
    run_dir.join("tasks").join(task_id).join(format!("attempt-{attempt}"))
}

/// Every attempt of one task.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TaskResults {
    pub task_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub title: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub category: String,
    /// Sorted by attempt number.
    pub attempts: Vec<AttemptResult>,
}

impl TaskResults {
    /// Attempts that were actually made (not skipped).
    pub fn evaluated(&self) -> impl Iterator<Item = &AttemptResult> {
        self.attempts.iter().filter(|attempt| attempt.outcome != Outcome::Skipped)
    }

    #[must_use]
    pub fn evaluated_count(&self) -> usize {
        self.evaluated().count()
    }

    #[must_use]
    pub fn passed_count(&self) -> usize {
        self.attempts.iter().filter(|attempt| attempt.passed()).count()
    }

    /// The fraction of evaluated attempts that passed; `None` when the task
    /// was only ever skipped.
    #[must_use]
    pub fn pass_fraction(&self) -> Option<f64> {
        let evaluated = self.evaluated_count();
        (evaluated > 0).then(|| self.passed_count() as f64 / evaluated as f64)
    }

    /// Whether every evaluated attempt passed; `None` when none was evaluated.
    #[must_use]
    pub fn passed_all(&self) -> Option<bool> {
        let evaluated = self.evaluated_count();
        (evaluated > 0).then(|| self.passed_count() == evaluated)
    }
}

/// Aggregate numbers for a run. Everything here is derived from the
/// attempts and is re-checked when results are loaded.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResultsSummary {
    pub tasks: usize,
    /// Tasks with at least one attempt that was not skipped.
    pub tasks_evaluated: usize,
    pub tasks_skipped: usize,
    /// Evaluated tasks whose attempts all passed.
    pub tasks_passed_all: usize,
    /// Evaluated tasks with at least one passing attempt.
    pub tasks_passed_any: usize,
    pub attempts: usize,
    pub attempts_evaluated: usize,
    pub attempts_passed: usize,
    /// The mean over evaluated tasks of the fraction of their attempts that
    /// passed. `None` when nothing was evaluated.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pass_rate: Option<f64>,
    /// `tasks_passed_all / tasks_evaluated`: the proportion the confidence
    /// interval describes. Equal to `pass_rate` with one attempt per task.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub strict_pass_rate: Option<f64>,
    /// The 95% Wilson score interval for `strict_pass_rate`, with tasks as
    /// the independent trials (attempts of one task are not independent).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub strict_pass_rate_interval_95: Option<Interval>,
    /// Attempt counts by outcome name; every outcome is present.
    pub outcomes: BTreeMap<String, usize>,
    /// Agent wall-clock time over attempts in which the agent ran.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_latency_ms: Option<Distribution>,
    /// Cost over the attempts that reported one. Attempts without a
    /// reported cost are not counted as free.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_usd: Option<Distribution>,
    pub attempts_with_cost: usize,
    pub tokens: TokenUsage,
}

impl ResultsSummary {
    #[must_use]
    pub fn from_tasks(tasks: &[TaskResults]) -> Self {
        let attempts = || tasks.iter().flat_map(|task| &task.attempts);
        let evaluated: Vec<&TaskResults> =
            tasks.iter().filter(|task| task.evaluated_count() > 0).collect();
        let tasks_passed_all =
            evaluated.iter().filter(|task| task.passed_all() == Some(true)).count();
        let fractions: Vec<f64> =
            evaluated.iter().filter_map(|task| task.pass_fraction()).collect();
        let pass_rate =
            (!fractions.is_empty()).then(|| fractions.iter().sum::<f64>() / fractions.len() as f64);
        let mut outcomes: BTreeMap<String, usize> =
            Outcome::ALL.iter().map(|outcome| (outcome.as_str().to_owned(), 0)).collect();
        for attempt in attempts() {
            *outcomes.entry(attempt.outcome.as_str().to_owned()).or_default() += 1;
        }
        let ran = || attempts().filter(|attempt| attempt.agent.is_some());
        let latencies: Vec<f64> = ran().map(|attempt| attempt.timings.agent_ms as f64).collect();
        let costs: Vec<f64> =
            ran().filter_map(|attempt| attempt.agent.as_ref()?.cost_usd).collect();
        let tokens = ran()
            .filter_map(|attempt| attempt.agent.as_ref())
            .fold(TokenUsage::default(), |total, agent| total.saturating_add(agent.usage));
        Self {
            tasks: tasks.len(),
            tasks_evaluated: evaluated.len(),
            tasks_skipped: tasks.len() - evaluated.len(),
            tasks_passed_all,
            tasks_passed_any: evaluated.iter().filter(|task| task.passed_count() > 0).count(),
            attempts: attempts().count(),
            attempts_evaluated: tasks.iter().map(TaskResults::evaluated_count).sum(),
            attempts_passed: tasks.iter().map(TaskResults::passed_count).sum(),
            pass_rate,
            strict_pass_rate: (!evaluated.is_empty())
                .then(|| tasks_passed_all as f64 / evaluated.len() as f64),
            strict_pass_rate_interval_95: wilson_interval(
                tasks_passed_all as u64,
                evaluated.len() as u64,
                Z_95,
            ),
            outcomes,
            agent_latency_ms: Distribution::from_values(&latencies),
            attempts_with_cost: costs.len(),
            cost_usd: Distribution::from_values(&costs),
            tokens,
        }
    }
}

/// The machine-readable result of running a suite: `results.json`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SuiteResults {
    pub schema_version: u32,
    pub suite: ManifestDescriptor,
    /// The suite's caveat, repeated in every report.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// A label for what was evaluated (agent, model, configuration).
    pub subject: String,
    /// Attempts requested per task.
    pub attempts_per_task: u32,
    /// False when the run was cancelled before every attempt finished; the
    /// missing attempts are absent, not failed.
    pub complete: bool,
    /// Sorted by task id.
    pub tasks: Vec<TaskResults>,
    pub summary: ResultsSummary,
}

impl SuiteResults {
    #[must_use]
    pub fn new(
        suite: ManifestDescriptor,
        note: Option<String>,
        subject: impl Into<String>,
        attempts_per_task: u32,
        complete: bool,
        mut tasks: Vec<TaskResults>,
    ) -> Self {
        tasks.sort_by(|left, right| left.task_id.cmp(&right.task_id));
        for task in &mut tasks {
            task.attempts.sort_by_key(|attempt| attempt.attempt);
        }
        let summary = ResultsSummary::from_tasks(&tasks);
        Self {
            schema_version: SUITE_RESULTS_SCHEMA_VERSION,
            suite,
            note,
            subject: subject.into(),
            attempts_per_task,
            complete,
            tasks,
            summary,
        }
    }

    pub fn validate(&self) -> Result<(), EvalError> {
        const KIND: &str = "suite results";
        if self.schema_version != SUITE_RESULTS_SCHEMA_VERSION {
            return Err(EvalError::UnsupportedSchema {
                kind: KIND,
                expected: SUITE_RESULTS_SCHEMA_VERSION,
                found: self.schema_version,
            });
        }
        if self.suite.name.trim().is_empty() {
            return Err(EvalError::invalid(KIND, "suite name must not be empty"));
        }
        validate_component(&self.subject, "subject")?;
        let mut ids = BTreeSet::new();
        for task in &self.tasks {
            validate_component(&task.task_id, "task id")?;
            if !ids.insert(task.task_id.as_str()) {
                return Err(EvalError::invalid(KIND, format!("duplicate task {:?}", task.task_id)));
            }
            let mut numbers = BTreeSet::new();
            for attempt in &task.attempts {
                attempt.validate()?;
                if attempt.task_id != task.task_id || !numbers.insert(attempt.attempt) {
                    return Err(EvalError::invalid(
                        KIND,
                        format!("task {:?} has a misplaced or duplicate attempt", task.task_id),
                    ));
                }
            }
        }
        if self.summary != ResultsSummary::from_tasks(&self.tasks) {
            return Err(EvalError::invalid(KIND, "summary does not match the attempts"));
        }
        Ok(())
    }

    pub async fn load(path: impl AsRef<Path>) -> Result<Self, EvalError> {
        let results: Self = json::read(path.as_ref()).await?;
        results.validate()?;
        Ok(results)
    }

    pub async fn save(&self, path: impl AsRef<Path>) -> Result<(), EvalError> {
        self.validate()?;
        json::write(path.as_ref(), self).await
    }

    #[must_use]
    pub fn task(&self, id: &str) -> Option<&TaskResults> {
        self.tasks.iter().find(|task| task.task_id == id)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::VerifierOutcome;

    pub(crate) fn verification(passed: bool) -> Verification {
        serde_json::from_value(serde_json::json!({
            "kind": "path",
            "outcome": if passed { "passed" } else { "failed" },
            "detail": "checked"
        }))
        .unwrap()
    }

    pub(crate) fn attempt(task: &str, number: u32, outcome: Outcome) -> AttemptResult {
        let ran = !matches!(outcome, Outcome::Skipped | Outcome::InfrastructureError);
        AttemptResult {
            schema_version: ATTEMPT_RESULT_SCHEMA_VERSION,
            task_id: task.into(),
            attempt: number,
            task_fingerprint: "f".repeat(64),
            outcome,
            detail: outcome.as_str().into(),
            agent: ran.then(|| AgentRecord {
                status: AgentStatus::Completed,
                usage: TokenUsage { input_tokens: 100, output_tokens: 10, ..TokenUsage::default() },
                cost_usd: Some(0.5),
                steps: Some(3),
                transcript: None,
                detail: None,
                response_bytes: 4,
            }),
            diff: None,
            verification: matches!(outcome, Outcome::Passed | Outcome::VerifierFailed)
                .then(|| verification(outcome == Outcome::Passed)),
            timings: Timings { agent_ms: u64::from(number) * 1000, ..Timings::default() },
        }
    }

    pub(crate) fn task(id: &str, outcomes: &[Outcome]) -> TaskResults {
        TaskResults {
            task_id: id.into(),
            title: format!("Task {id}"),
            category: "unit".into(),
            attempts: outcomes
                .iter()
                .enumerate()
                .map(|(index, outcome)| attempt(id, index as u32 + 1, *outcome))
                .collect(),
        }
    }

    pub(crate) fn results(subject: &str, tasks: Vec<TaskResults>) -> SuiteResults {
        let attempts = tasks.iter().map(|task| task.attempts.len()).max().unwrap_or(1) as u32;
        SuiteResults::new(
            ManifestDescriptor { schema_version: 1, name: "unit".into() },
            None,
            subject,
            attempts,
            true,
            tasks,
        )
    }

    #[test]
    fn summaries_separate_skips_and_weight_tasks_equally() {
        use Outcome::{AgentError, Passed, Skipped, Timeout, VerifierFailed};
        let results = results(
            "candidate",
            vec![
                task("c", &[Skipped, Skipped]),
                task("a", &[Passed, Passed]),
                task("b", &[Passed, VerifierFailed]),
                task("d", &[Timeout, AgentError]),
            ],
        );
        results.validate().unwrap();
        assert_eq!(results.tasks[0].task_id, "a", "tasks are sorted");
        let summary = &results.summary;
        assert_eq!((summary.tasks, summary.tasks_evaluated, summary.tasks_skipped), (4, 3, 1));
        assert_eq!((summary.tasks_passed_all, summary.tasks_passed_any), (1, 2));
        assert_eq!(
            (summary.attempts, summary.attempts_evaluated, summary.attempts_passed),
            (8, 6, 3)
        );
        assert_eq!(summary.pass_rate, Some(0.5));
        assert_eq!(summary.strict_pass_rate, Some(1.0 / 3.0));
        let interval = summary.strict_pass_rate_interval_95.unwrap();
        assert!(interval.low < 1.0 / 3.0 && interval.high > 1.0 / 3.0);
        assert_eq!(summary.outcomes["passed"], 3);
        assert_eq!(summary.outcomes["skipped"], 2);
        assert_eq!(summary.outcomes["protected_file_violation"], 0);
        assert_eq!(summary.attempts_with_cost, 6);
        assert_eq!(summary.cost_usd.unwrap().total, 3.0);
        assert_eq!(summary.agent_latency_ms.unwrap().max, 2000.0);
        assert_eq!(summary.tokens.input_tokens, 600);
    }

    #[test]
    fn an_all_skipped_run_claims_no_pass_rate() {
        let results = results("candidate", vec![task("a", &[Outcome::Skipped])]);
        assert_eq!(results.summary.pass_rate, None);
        assert_eq!(results.summary.strict_pass_rate_interval_95, None);
        assert_eq!(results.summary.agent_latency_ms, None);
        results.validate().unwrap();
    }

    #[tokio::test]
    async fn results_round_trip_and_reject_tampering() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join(RESULTS_FILE);
        let original =
            results("candidate", vec![task("a", &[Outcome::Passed, Outcome::VerifierFailed])]);
        original.save(&path).await.unwrap();
        assert_eq!(SuiteResults::load(&path).await.unwrap(), original);

        let mut tampered = original.clone();
        tampered.summary.attempts_passed = 2;
        assert!(tampered.validate().is_err());

        let mut forged = original.clone();
        forged.tasks[0].attempts[1].outcome = Outcome::Passed;
        assert!(forged.validate().is_err(), "a pass needs a passing verification");

        let mut duplicate = original.clone();
        duplicate.tasks[0].attempts[1].attempt = 1;
        assert!(duplicate.validate().is_err());

        let mut negative = original;
        negative.tasks[0].attempts[0].agent.as_mut().unwrap().cost_usd = Some(-1.0);
        assert!(negative.validate().is_err());
    }

    #[test]
    fn attempt_directories_are_stable() {
        assert_eq!(
            attempt_directory(Path::new("/runs/x"), "fix-test", 2),
            Path::new("/runs/x/tasks/fix-test/attempt-2")
        );
        assert_eq!(verification(true).outcome, VerifierOutcome::Passed);
    }
}
