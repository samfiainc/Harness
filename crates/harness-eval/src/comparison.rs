use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};

use crate::{
    EvalError, IndependentVerdict, IndependentVerdictReport, ManifestDescriptor, RunReport,
    ScriptStatus, VerdictOutcome, VerifierOutcome,
    manifest::{validate_component, validate_relative_path},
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
        let count = |preferred| cases.iter().filter(|case| case.preference == preferred).count();
        Self {
            total: cases.len(),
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
}
