use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};

use crate::{
    EvalError, IndependentVerdict, IndependentVerdictReport, ManifestDescriptor, RunReport,
    ScriptStatus, VerdictOutcome, VerifierOutcome,
    manifest::{validate_component, validate_relative_path},
    results::{SuiteResults, TaskResults},
    stats::{MIN_DISCORDANT_PAIRS_FOR_SIGNIFICANCE, mcnemar_exact_p},
    verdict::validate_manifest,
};

pub const PAIRED_COMPARISON_SCHEMA_VERSION: u32 = 1;

pub struct ComparisonInput<'a> {
    pub run: &'a RunReport,
    pub verdicts: &'a IndependentVerdictReport,
    /// Path to the verdict JSON, relative to the evaluation output root.
    pub verdict_report: PathBuf,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PairedComparisonRecord {
    pub schema_version: u32,
    pub manifest: ManifestDescriptor,
    pub baseline: ComparisonSide,
    pub candidate: ComparisonSide,
    pub cases: Vec<PairedCase>,
    pub summary: ComparisonSummary,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ComparisonSide {
    pub subject: String,
    pub run_report: PathBuf,
    pub verdict_report: PathBuf,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PairedCase {
    pub case_id: String,
    pub baseline: PairedCaseSide,
    pub candidate: PairedCaseSide,
    pub preference: Preference,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PairedCaseSide {
    pub run_passed: bool,
    pub script_status: ScriptStatus,
    pub verifier_outcome: VerifierOutcome,
    pub verdict: IndependentVerdict,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Preference {
    Baseline,
    Candidate,
    Tie,
    Inconclusive,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ComparisonSummary {
    pub total: usize,
    pub baseline_preferred: usize,
    pub candidate_preferred: usize,
    pub ties: usize,
    pub inconclusive: usize,
}

impl<'a> ComparisonInput<'a> {
    #[must_use]
    pub fn new(
        run: &'a RunReport,
        verdicts: &'a IndependentVerdictReport,
        verdict_report: impl Into<PathBuf>,
    ) -> Self {
        Self { run, verdicts, verdict_report: verdict_report.into() }
    }
}

impl PairedComparisonRecord {
    pub fn new(
        baseline: ComparisonInput<'_>,
        candidate: ComparisonInput<'_>,
    ) -> Result<Self, EvalError> {
        baseline.verdicts.validate_for_run(baseline.run)?;
        candidate.verdicts.validate_for_run(candidate.run)?;
        validate_relative_path(&baseline.verdict_report, "baseline verdict report")?;
        validate_relative_path(&candidate.verdict_report, "candidate verdict report")?;
        if baseline.run.manifest != candidate.run.manifest {
            return Err(EvalError::invalid(
                "paired comparison",
                "baseline and candidate manifests differ",
            ));
        }
        if baseline.run.subject == candidate.run.subject {
            return Err(EvalError::invalid(
                "paired comparison",
                "baseline and candidate subjects must differ",
            ));
        }

        let candidate_cases: BTreeMap<_, _> =
            candidate.run.cases.iter().map(|case| (case.id.as_str(), case)).collect();
        let candidate_verdicts: BTreeMap<_, _> = candidate
            .verdicts
            .cases
            .iter()
            .map(|verdict| (verdict.case_id.as_str(), verdict))
            .collect();
        let baseline_verdicts: BTreeMap<_, _> = baseline
            .verdicts
            .cases
            .iter()
            .map(|verdict| (verdict.case_id.as_str(), verdict))
            .collect();
        let mut cases = Vec::with_capacity(baseline.run.cases.len());
        for baseline_case in &baseline.run.cases {
            let candidate_case =
                candidate_cases.get(baseline_case.id.as_str()).ok_or_else(|| {
                    EvalError::invalid(
                        "paired comparison",
                        format!("candidate is missing case {:?}", baseline_case.id),
                    )
                })?;
            let baseline_verdict = baseline_verdicts[baseline_case.id.as_str()];
            let candidate_verdict = candidate_verdicts[baseline_case.id.as_str()];
            let preference = preference(baseline_verdict.outcome, candidate_verdict.outcome);
            cases.push(PairedCase {
                case_id: baseline_case.id.clone(),
                baseline: PairedCaseSide::new(baseline_case, baseline_verdict),
                candidate: PairedCaseSide::new(candidate_case, candidate_verdict),
                preference,
            });
        }
        if cases.len() != candidate.run.cases.len() {
            return Err(EvalError::invalid(
                "paired comparison",
                "candidate contains cases absent from the baseline",
            ));
        }

        let summary = ComparisonSummary::from_cases(&cases);
        Ok(Self {
            schema_version: PAIRED_COMPARISON_SCHEMA_VERSION,
            manifest: baseline.run.manifest.clone(),
            baseline: ComparisonSide {
                subject: baseline.run.subject.clone(),
                run_report: baseline.run.artifacts.report.clone(),
                verdict_report: baseline.verdict_report,
            },
            candidate: ComparisonSide {
                subject: candidate.run.subject.clone(),
                run_report: candidate.run.artifacts.report.clone(),
                verdict_report: candidate.verdict_report,
            },
            cases,
            summary,
        })
    }

    pub async fn load(path: impl AsRef<Path>) -> Result<Self, EvalError> {
        let comparison: Self = crate::json::read(path.as_ref()).await?;
        comparison.validate()?;
        Ok(comparison)
    }

    pub async fn save(&self, path: impl AsRef<Path>) -> Result<(), EvalError> {
        self.validate()?;
        crate::json::write(path.as_ref(), self).await
    }

    pub fn validate(&self) -> Result<(), EvalError> {
        if self.schema_version != PAIRED_COMPARISON_SCHEMA_VERSION {
            return Err(EvalError::UnsupportedSchema {
                kind: "paired comparison",
                expected: PAIRED_COMPARISON_SCHEMA_VERSION,
                found: self.schema_version,
            });
        }
        validate_manifest(&self.manifest, "paired comparison")?;
        self.baseline.validate()?;
        self.candidate.validate()?;
        if self.baseline.subject == self.candidate.subject {
            return Err(EvalError::invalid(
                "paired comparison",
                "baseline and candidate subjects must differ",
            ));
        }
        let mut ids = BTreeSet::new();
        for case in &self.cases {
            validate_component(&case.case_id, "case id")?;
            if !ids.insert(&case.case_id) {
                return Err(EvalError::invalid(
                    "paired comparison",
                    format!("duplicate case id {:?}", case.case_id),
                ));
            }
            case.baseline.validate(&case.case_id)?;
            case.candidate.validate(&case.case_id)?;
            let expected =
                preference(case.baseline.verdict.outcome, case.candidate.verdict.outcome);
            if case.preference != expected {
                return Err(EvalError::invalid(
                    "paired comparison",
                    format!("preference does not match verdicts for {:?}", case.case_id),
                ));
            }
        }
        if self.summary != ComparisonSummary::from_cases(&self.cases) {
            return Err(EvalError::invalid("paired comparison", "summary does not match cases"));
        }
        Ok(())
    }
}

impl ComparisonSide {
    fn validate(&self) -> Result<(), EvalError> {
        validate_component(&self.subject, "run subject")?;
        validate_relative_path(&self.run_report, "run report")?;
        validate_relative_path(&self.verdict_report, "verdict report")
    }
}

impl PairedCaseSide {
    fn new(case: &crate::CaseReport, verdict: &IndependentVerdict) -> Self {
        Self {
            run_passed: case.passed,
            script_status: case.run.status,
            verifier_outcome: case.verifier.outcome,
            verdict: verdict.clone(),
        }
    }

    fn validate(&self, case_id: &str) -> Result<(), EvalError> {
        self.verdict.validate()?;
        if self.verdict.case_id != case_id {
            return Err(EvalError::invalid(
                "paired comparison",
                "nested verdict case id does not match its pair",
            ));
        }
        let expected_passed = self.script_status == ScriptStatus::Completed
            && self.verifier_outcome == VerifierOutcome::Passed;
        if self.run_passed != expected_passed {
            return Err(EvalError::invalid(
                "paired comparison",
                "run pass flag does not match its script and verifier outcomes",
            ));
        }
        Ok(())
    }
}

impl ComparisonSummary {
    fn from_cases(cases: &[PairedCase]) -> Self {
        Self::from_preferences(cases.iter().map(|case| case.preference))
    }

    fn from_preferences(preferences: impl Iterator<Item = Preference>) -> Self {
        let preferences: Vec<Preference> = preferences.collect();
        let count = |preferred| preferences.iter().filter(|found| **found == preferred).count();
        Self {
            total: preferences.len(),
            baseline_preferred: count(Preference::Baseline),
            candidate_preferred: count(Preference::Candidate),
            ties: count(Preference::Tie),
            inconclusive: count(Preference::Inconclusive),
        }
    }
}

fn preference(baseline: VerdictOutcome, candidate: VerdictOutcome) -> Preference {
    use VerdictOutcome::{Fail, NotEvaluable, Pass};
    match (baseline, candidate) {
        (NotEvaluable, _) | (_, NotEvaluable) => Preference::Inconclusive,
        (Pass, Pass) | (Fail, Fail) => Preference::Tie,
        (Fail, Pass) => Preference::Candidate,
        (Pass, Fail) => Preference::Baseline,
    }
}

pub const RESULTS_COMPARISON_SCHEMA_VERSION: u32 = 1;
/// The significance level used when none is given.
pub const DEFAULT_ALPHA: f64 = 0.05;

/// What a paired comparison of two runs supports.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Significance {
    /// Too few tasks differ for the test to be able to reach significance.
    /// No claim is made in either direction.
    InsufficientData,
    /// The test could have found a difference and did not.
    NotSignificant,
    CandidateBetter,
    BaselineBetter,
}

/// One task as seen by both runs.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TaskComparison {
    pub task_id: String,
    /// `pass` when every evaluated attempt passed, `not_evaluable` when the
    /// task was skipped or has no attempts on that side.
    pub baseline: VerdictOutcome,
    pub candidate: VerdictOutcome,
    /// Evaluated (not skipped) attempts on each side.
    pub baseline_attempts: usize,
    pub candidate_attempts: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub baseline_pass_fraction: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub candidate_pass_fraction: Option<f64>,
    /// Candidate minus baseline pass fraction, when both were evaluated.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pass_fraction_delta: Option<f64>,
    pub preference: Preference,
}

/// A paired, per-task comparison of two runs of the same suite.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResultsComparison {
    pub schema_version: u32,
    pub suite: ManifestDescriptor,
    pub baseline_subject: String,
    pub candidate_subject: String,
    /// Tasks present in both runs, sorted by id.
    pub cases: Vec<TaskComparison>,
    /// Tasks present in only one run; they take no part in the comparison.
    pub unpaired_tasks: Vec<String>,
    pub summary: ComparisonSummary,
    /// Tasks evaluated on both sides: the sample the test is run on.
    pub comparable_tasks: usize,
    /// Strict pass rates over the comparable tasks only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub baseline_pass_rate: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub candidate_pass_rate: Option<f64>,
    /// Comparable tasks on which exactly one side passed.
    pub discordant_pairs: u64,
    /// Exact two-sided McNemar p-value; absent with no discordant pairs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub p_value: Option<f64>,
    pub alpha: f64,
    pub significance: Significance,
    /// The verdict in words, including why no claim is made when none is.
    pub conclusion: String,
    /// Things that weaken the comparison (incomplete runs, unequal attempts).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub caveats: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub baseline_median_agent_ms: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub candidate_median_agent_ms: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub baseline_total_cost_usd: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub candidate_total_cost_usd: Option<f64>,
}

/// Compare two runs of the same suite task by task at the default
/// significance level.
pub fn compare_results(
    baseline: &SuiteResults,
    candidate: &SuiteResults,
) -> Result<ResultsComparison, EvalError> {
    compare_results_at(baseline, candidate, DEFAULT_ALPHA)
}

/// Compare two runs of the same suite task by task.
///
/// A task counts as passed on a side only when every evaluated attempt
/// passed there. The exact McNemar test is applied to the tasks evaluated on
/// both sides. When fewer than
/// [`MIN_DISCORDANT_PAIRS_FOR_SIGNIFICANCE`] tasks differ, the test cannot
/// reach `p < 0.05` whatever the split, so the result is
/// [`Significance::InsufficientData`] and the conclusion says so instead of
/// naming a winner.
pub fn compare_results_at(
    baseline: &SuiteResults,
    candidate: &SuiteResults,
    alpha: f64,
) -> Result<ResultsComparison, EvalError> {
    const KIND: &str = "results comparison";
    baseline.validate()?;
    candidate.validate()?;
    if baseline.suite != candidate.suite {
        return Err(EvalError::invalid(
            KIND,
            format!(
                "the runs are of different suites ({:?} and {:?})",
                baseline.suite.name, candidate.suite.name
            ),
        ));
    }
    if !(alpha > 0.0 && alpha < 1.0) {
        return Err(EvalError::invalid(KIND, "alpha must be between 0 and 1"));
    }

    let verdict = |task: Option<&TaskResults>| match task.and_then(TaskResults::passed_all) {
        Some(true) => VerdictOutcome::Pass,
        Some(false) => VerdictOutcome::Fail,
        None => VerdictOutcome::NotEvaluable,
    };
    let mut cases = Vec::new();
    let mut unpaired_tasks = Vec::new();
    for task in &baseline.tasks {
        let Some(other) = candidate.task(&task.task_id) else {
            unpaired_tasks.push(task.task_id.clone());
            continue;
        };
        let (baseline_fraction, candidate_fraction) = (task.pass_fraction(), other.pass_fraction());
        let (baseline_verdict, candidate_verdict) = (verdict(Some(task)), verdict(Some(other)));
        cases.push(TaskComparison {
            task_id: task.task_id.clone(),
            baseline: baseline_verdict,
            candidate: candidate_verdict,
            baseline_attempts: task.evaluated_count(),
            candidate_attempts: other.evaluated_count(),
            baseline_pass_fraction: baseline_fraction,
            candidate_pass_fraction: candidate_fraction,
            pass_fraction_delta: baseline_fraction
                .zip(candidate_fraction)
                .map(|(baseline, candidate)| candidate - baseline),
            preference: preference(baseline_verdict, candidate_verdict),
        });
    }
    unpaired_tasks.extend(
        candidate
            .tasks
            .iter()
            .filter(|task| baseline.task(&task.task_id).is_none())
            .map(|task| task.task_id.clone()),
    );
    unpaired_tasks.sort();

    let summary = ComparisonSummary::from_preferences(cases.iter().map(|case| case.preference));
    let comparable_tasks = summary.total - summary.inconclusive;
    let passed = |side: fn(&TaskComparison) -> VerdictOutcome| {
        let passed = cases
            .iter()
            .filter(|case| case.preference != Preference::Inconclusive)
            .filter(|case| side(case) == VerdictOutcome::Pass)
            .count();
        (comparable_tasks > 0).then(|| passed as f64 / comparable_tasks as f64)
    };
    let (only_baseline, only_candidate) =
        (summary.baseline_preferred as u64, summary.candidate_preferred as u64);
    let discordant_pairs = only_baseline + only_candidate;
    let p_value = mcnemar_exact_p(only_baseline, only_candidate);
    let significance = match p_value {
        _ if discordant_pairs < MIN_DISCORDANT_PAIRS_FOR_SIGNIFICANCE => {
            Significance::InsufficientData
        }
        Some(p) if p < alpha && only_candidate > only_baseline => Significance::CandidateBetter,
        Some(p) if p < alpha && only_baseline > only_candidate => Significance::BaselineBetter,
        _ => Significance::NotSignificant,
    };
    let split = format!(
        "the candidate passed {only_candidate} task(s) the baseline failed and failed \
         {only_baseline} the baseline passed"
    );
    let conclusion = match (significance, p_value) {
        (Significance::InsufficientData, _) => format!(
            "No conclusion. Of {comparable_tasks} comparable task(s), {discordant_pairs} differ \
             between the runs ({split}). An exact McNemar test needs at least \
             {MIN_DISCORDANT_PAIRS_FOR_SIGNIFICANCE} differing tasks before p < 0.05 is possible \
             at all, so this difference cannot be told apart from run-to-run noise. Use a larger \
             suite before claiming either run is better."
        ),
        (Significance::CandidateBetter, Some(p)) => format!(
            "The candidate passed significantly more of these tasks than the baseline \
             (exact McNemar p = {p:.4} < {alpha}; {split}). This describes this suite's tasks \
             only."
        ),
        (Significance::BaselineBetter, Some(p)) => format!(
            "The candidate passed significantly fewer of these tasks than the baseline \
             (exact McNemar p = {p:.4} < {alpha}; {split}). This describes this suite's tasks \
             only."
        ),
        (_, p) => format!(
            "No significant difference (exact McNemar p = {}; {split}). This is absence of \
             evidence at this sample size, not evidence that the runs are equivalent.",
            p.map_or_else(|| "n/a".to_owned(), |p| format!("{p:.4}"))
        ),
    };

    let mut caveats = Vec::new();
    for (name, results) in [("baseline", baseline), ("candidate", candidate)] {
        if !results.complete {
            caveats.push(format!("The {name} run is incomplete."));
        }
    }
    if baseline.attempts_per_task != candidate.attempts_per_task {
        caveats.push(format!(
            "The runs used different attempt counts ({} and {}); a task must pass every attempt \
             to count as passed, which is harder with more attempts.",
            baseline.attempts_per_task, candidate.attempts_per_task
        ));
    }
    if !unpaired_tasks.is_empty() {
        caveats.push(format!("{} task(s) exist in only one run.", unpaired_tasks.len()));
    }
    let conclusion = if caveats.is_empty() {
        conclusion
    } else {
        format!("{conclusion} Caveats: {}", caveats.join(" "))
    };

    Ok(ResultsComparison {
        schema_version: RESULTS_COMPARISON_SCHEMA_VERSION,
        suite: baseline.suite.clone(),
        baseline_subject: baseline.subject.clone(),
        candidate_subject: candidate.subject.clone(),
        baseline_pass_rate: passed(|case| case.baseline),
        candidate_pass_rate: passed(|case| case.candidate),
        cases,
        unpaired_tasks,
        summary,
        comparable_tasks,
        discordant_pairs,
        p_value,
        alpha,
        significance,
        conclusion,
        caveats,
        baseline_median_agent_ms: baseline.summary.agent_latency_ms.map(|latency| latency.p50),
        candidate_median_agent_ms: candidate.summary.agent_latency_ms.map(|latency| latency.p50),
        baseline_total_cost_usd: baseline.summary.cost_usd.map(|cost| cost.total),
        candidate_total_cost_usd: candidate.summary.cost_usd.map(|cost| cost.total),
    })
}

impl ResultsComparison {
    pub async fn save(&self, path: impl AsRef<Path>) -> Result<(), EvalError> {
        crate::json::write(path.as_ref(), self).await
    }

    pub async fn load(path: impl AsRef<Path>) -> Result<Self, EvalError> {
        let comparison: Self = crate::json::read(path.as_ref()).await?;
        if comparison.schema_version != RESULTS_COMPARISON_SCHEMA_VERSION {
            return Err(EvalError::UnsupportedSchema {
                kind: "results comparison",
                expected: RESULTS_COMPARISON_SCHEMA_VERSION,
                found: comparison.schema_version,
            });
        }
        Ok(comparison)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        ArtifactPaths, CaseReport, RunArtifacts, RunSummary, ScriptReport, VerifierReport,
    };

    fn run(subject: &str) -> RunReport {
        let cases = ["improve", "regress", "same", "unknown"]
            .into_iter()
            .map(|id| CaseReport {
                id: id.into(),
                run: ScriptReport { status: ScriptStatus::Completed, steps: vec![] },
                verifier: VerifierReport {
                    outcome: VerifierOutcome::Passed,
                    exit_code: Some(0),
                    message: None,
                    artifacts: ArtifactPaths {
                        stdout: format!("runs/{subject}/cases/{id}/verifier/stdout.txt").into(),
                        stderr: format!("runs/{subject}/cases/{id}/verifier/stderr.txt").into(),
                    },
                },
                passed: true,
            })
            .collect();
        RunReport {
            schema_version: 1,
            manifest: ManifestDescriptor { schema_version: 1, name: "suite".into() },
            subject: subject.into(),
            artifacts: RunArtifacts {
                root: format!("runs/{subject}").into(),
                report: format!("runs/{subject}/report.json").into(),
            },
            cases,
            summary: RunSummary { total: 4, passed: 4, failed: 0 },
        }
    }

    fn verdicts(run: &RunReport, outcomes: &[VerdictOutcome]) -> IndependentVerdictReport {
        let cases = run
            .cases
            .iter()
            .zip(outcomes)
            .map(|(case, outcome)| IndependentVerdict {
                case_id: case.id.clone(),
                outcome: *outcome,
                rationale: format!("{} is {outcome:?}", case.id),
                evidence: vec![case.verifier.artifacts.stdout.clone()],
            })
            .collect();
        IndependentVerdictReport::new(run, "independent-reviewer", cases).unwrap()
    }

    fn sample_comparison() -> PairedComparisonRecord {
        let baseline = run("baseline");
        let candidate = run("candidate");
        let baseline_verdicts = verdicts(
            &baseline,
            &[
                VerdictOutcome::Fail,
                VerdictOutcome::Pass,
                VerdictOutcome::Pass,
                VerdictOutcome::Fail,
            ],
        );
        let candidate_verdicts = verdicts(
            &candidate,
            &[
                VerdictOutcome::Pass,
                VerdictOutcome::Fail,
                VerdictOutcome::Pass,
                VerdictOutcome::NotEvaluable,
            ],
        );
        PairedComparisonRecord::new(
            ComparisonInput::new(&baseline, &baseline_verdicts, "verdicts/baseline.json"),
            ComparisonInput::new(&candidate, &candidate_verdicts, "verdicts/candidate.json"),
        )
        .unwrap()
    }

    #[test]
    fn paired_records_derive_preferences_from_independent_verdicts() {
        let comparison = sample_comparison();
        assert_eq!(comparison.cases[0].preference, Preference::Candidate);
        assert_eq!(comparison.cases[1].preference, Preference::Baseline);
        assert_eq!(comparison.cases[2].preference, Preference::Tie);
        assert_eq!(comparison.cases[3].preference, Preference::Inconclusive);
        assert_eq!(comparison.summary.candidate_preferred, 1);
        assert_eq!(comparison.summary.baseline_preferred, 1);
        assert_eq!(comparison.summary.ties, 1);
        assert_eq!(comparison.summary.inconclusive, 1);
        comparison.validate().unwrap();
    }

    #[test]
    fn paired_records_reject_mismatched_manifests() {
        let baseline = run("baseline");
        let mut candidate = run("candidate");
        candidate.manifest.name = "other-suite".into();
        let baseline_verdicts = verdicts(&baseline, &[VerdictOutcome::Pass; 4]);
        let candidate_verdicts = verdicts(&candidate, &[VerdictOutcome::Pass; 4]);
        let result = PairedComparisonRecord::new(
            ComparisonInput::new(&baseline, &baseline_verdicts, "verdicts/baseline.json"),
            ComparisonInput::new(&candidate, &candidate_verdicts, "verdicts/candidate.json"),
        );
        assert!(result.is_err());
    }

    #[test]
    fn tampered_preferences_and_summaries_are_rejected() {
        let mut comparison = sample_comparison();
        comparison.cases[0].preference = Preference::Tie;
        assert!(comparison.validate().is_err());

        let mut tampered_summary = sample_comparison();
        tampered_summary.summary.candidate_preferred += 1;
        assert!(tampered_summary.validate().is_err());
    }

    mod results_comparison {
        use super::super::*;
        use crate::results::{
            Outcome::{self, Passed, Skipped, VerifierFailed},
            tests::{results, task},
        };

        fn run(subject: &str, outcomes: &[(&str, Outcome)]) -> SuiteResults {
            results(subject, outcomes.iter().map(|(id, outcome)| task(id, &[*outcome])).collect())
        }

        fn ids(count: usize) -> Vec<String> {
            (0..count).map(|index| format!("t{index:02}")).collect()
        }

        #[test]
        fn small_differences_are_reported_as_insufficient_data() {
            let baseline = run("base", &[("a", VerifierFailed), ("b", Passed), ("c", Passed)]);
            let candidate = run("cand", &[("a", Passed), ("b", Passed), ("c", Passed)]);
            let comparison = compare_results(&baseline, &candidate).unwrap();
            assert_eq!(comparison.significance, Significance::InsufficientData);
            assert_eq!(comparison.discordant_pairs, 1);
            assert_eq!(comparison.p_value, Some(1.0));
            assert_eq!(comparison.baseline_pass_rate, Some(2.0 / 3.0));
            assert_eq!(comparison.candidate_pass_rate, Some(1.0));
            assert!(comparison.conclusion.starts_with("No conclusion."));
            assert!(comparison.conclusion.contains("at least 6 differing tasks"));
            assert_eq!(comparison.cases[0].pass_fraction_delta, Some(1.0));
            assert_eq!(comparison.cases[0].preference, Preference::Candidate);
            assert!(comparison.caveats.is_empty());
        }

        #[test]
        fn identical_runs_make_no_claim() {
            let baseline = run("base", &[("a", Passed), ("b", VerifierFailed)]);
            let candidate = run("cand", &[("a", Passed), ("b", VerifierFailed)]);
            let comparison = compare_results(&baseline, &candidate).unwrap();
            assert_eq!(comparison.significance, Significance::InsufficientData);
            assert_eq!(comparison.p_value, None);
            assert_eq!(comparison.summary.ties, 2);
        }

        #[test]
        fn a_consistent_large_difference_is_significant_in_the_right_direction() {
            let ids = ids(12);
            let failing: Vec<_> = ids.iter().map(|id| (id.as_str(), VerifierFailed)).collect();
            let passing: Vec<_> = ids.iter().map(|id| (id.as_str(), Passed)).collect();
            let better = compare_results(&run("base", &failing), &run("cand", &passing)).unwrap();
            assert_eq!(better.significance, Significance::CandidateBetter);
            assert!(better.p_value.unwrap() < 0.001);
            assert!(better.conclusion.contains("significantly more"));

            let worse = compare_results(&run("base", &passing), &run("cand", &failing)).unwrap();
            assert_eq!(worse.significance, Significance::BaselineBetter);
            assert!(worse.conclusion.contains("significantly fewer"));
        }

        #[test]
        fn a_balanced_split_is_not_significant() {
            let ids = ids(8);
            let baseline: Vec<_> = ids
                .iter()
                .enumerate()
                .map(|(index, id)| {
                    (id.as_str(), if index % 2 == 0 { Passed } else { VerifierFailed })
                })
                .collect();
            let candidate: Vec<_> = ids
                .iter()
                .enumerate()
                .map(|(index, id)| {
                    (id.as_str(), if index % 2 == 0 { VerifierFailed } else { Passed })
                })
                .collect();
            let comparison =
                compare_results(&run("base", &baseline), &run("cand", &candidate)).unwrap();
            assert_eq!(comparison.discordant_pairs, 8);
            assert_eq!(comparison.significance, Significance::NotSignificant);
            assert_eq!(comparison.p_value, Some(1.0));
            assert!(comparison.conclusion.contains("absence of evidence"));
        }

        #[test]
        fn skipped_and_unpaired_tasks_are_excluded_and_called_out() {
            let mut baseline = run("base", &[("a", Passed), ("b", Skipped), ("only-base", Passed)]);
            baseline.complete = false;
            let candidate = run("cand", &[("a", Passed), ("b", Passed), ("only-cand", Passed)]);
            let comparison = compare_results(&baseline, &candidate).unwrap();
            assert_eq!(comparison.unpaired_tasks, ["only-base", "only-cand"]);
            assert_eq!(comparison.comparable_tasks, 1);
            assert_eq!(comparison.summary.inconclusive, 1);
            assert_eq!(comparison.cases[1].baseline, VerdictOutcome::NotEvaluable);
            assert_eq!(comparison.cases[1].pass_fraction_delta, None);
            assert_eq!(comparison.caveats.len(), 2);
            assert!(comparison.conclusion.contains("Caveats:"));
        }

        #[test]
        fn mismatched_suites_and_bad_alpha_are_errors() {
            let baseline = run("base", &[("a", Passed)]);
            let mut other = run("cand", &[("a", Passed)]);
            assert!(compare_results_at(&baseline, &other, 0.0).is_err());
            assert!(compare_results_at(&baseline, &other, 1.0).is_err());
            other.suite.name = "another".into();
            assert!(compare_results(&baseline, &other).is_err());
        }

        #[tokio::test]
        async fn comparisons_round_trip() {
            let directory = tempfile::tempdir().unwrap();
            let path = directory.path().join("comparison.json");
            let comparison = compare_results(
                &run("base", &[("a", Passed)]),
                &run("cand", &[("a", VerifierFailed)]),
            )
            .unwrap();
            comparison.save(&path).await.unwrap();
            assert_eq!(ResultsComparison::load(&path).await.unwrap(), comparison);
        }
    }
}
