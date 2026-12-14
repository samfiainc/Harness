use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};

use crate::{
    EvalError, ManifestDescriptor, RunReport,
    manifest::{MANIFEST_SCHEMA_VERSION, validate_component, validate_relative_path},
};

pub const VERDICT_REPORT_SCHEMA_VERSION: u32 = 1;

/// Verdicts produced for one run without access to the other side of a comparison.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IndependentVerdictReport {
    pub schema_version: u32,
    pub manifest: ManifestDescriptor,
    pub subject: String,
    pub evaluator: String,
    pub cases: Vec<IndependentVerdict>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IndependentVerdict {
    pub case_id: String,
    pub outcome: VerdictOutcome,
    pub rationale: String,
    /// Evidence paths are normalized and relative to the evaluation output root.
    #[serde(default)]
    pub evidence: Vec<PathBuf>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VerdictOutcome {
    Pass,
    Fail,
    NotEvaluable,
}

impl IndependentVerdictReport {
    pub fn new(
        run: &RunReport,
        evaluator: impl Into<String>,
        cases: Vec<IndependentVerdict>,
    ) -> Result<Self, EvalError> {
        let report = Self {
            schema_version: VERDICT_REPORT_SCHEMA_VERSION,
            manifest: run.manifest.clone(),
            subject: run.subject.clone(),
            evaluator: evaluator.into(),
            cases,
        };
        report.validate_for_run(run)?;
        Ok(report)
    }

    pub async fn load(path: impl AsRef<Path>) -> Result<Self, EvalError> {
        let report: Self = crate::json::read(path.as_ref()).await?;
        report.validate()?;
        Ok(report)
    }

    pub async fn save(&self, path: impl AsRef<Path>) -> Result<(), EvalError> {
        self.validate()?;
        crate::json::write(path.as_ref(), self).await
    }

    pub fn validate(&self) -> Result<(), EvalError> {
        if self.schema_version != VERDICT_REPORT_SCHEMA_VERSION {
            return Err(EvalError::UnsupportedSchema {
                kind: "independent verdict report",
                expected: VERDICT_REPORT_SCHEMA_VERSION,
                found: self.schema_version,
            });
        }
        validate_manifest(&self.manifest, "independent verdict report")?;
        validate_component(&self.subject, "run subject")?;
        if self.evaluator.trim().is_empty() {
            return Err(EvalError::invalid(
                "independent verdict report",
                "evaluator must not be empty",
            ));
        }
        let mut ids = BTreeSet::new();
        for verdict in &self.cases {
            verdict.validate()?;
            if !ids.insert(&verdict.case_id) {
                return Err(EvalError::invalid(
                    "independent verdict report",
                    format!("duplicate case id {:?}", verdict.case_id),
                ));
            }
        }
        Ok(())
    }

    pub fn validate_for_run(&self, run: &RunReport) -> Result<(), EvalError> {
        run.validate()?;
        self.validate()?;
        if self.manifest != run.manifest || self.subject != run.subject {
            return Err(EvalError::invalid(
                "independent verdict report",
                "manifest or subject does not match the run",
            ));
        }
        let expected: BTreeSet<_> = run.cases.iter().map(|case| case.id.as_str()).collect();
        let actual: BTreeSet<_> =
            self.cases.iter().map(|verdict| verdict.case_id.as_str()).collect();
        if expected != actual {
            return Err(EvalError::invalid(
                "independent verdict report",
                "case ids do not exactly match the run",
            ));
        }
        Ok(())
    }
}

impl IndependentVerdict {
    pub(crate) fn validate(&self) -> Result<(), EvalError> {
        validate_component(&self.case_id, "case id")?;
        if self.rationale.trim().is_empty() {
            return Err(EvalError::invalid("independent verdict", "rationale must not be empty"));
        }
        for path in &self.evidence {
            validate_relative_path(path, "verdict evidence")?;
        }
        Ok(())
    }
}

pub(crate) fn validate_manifest(
    manifest: &ManifestDescriptor,
    kind: &'static str,
) -> Result<(), EvalError> {
    if manifest.schema_version != MANIFEST_SCHEMA_VERSION {
        return Err(EvalError::UnsupportedSchema {
            kind: "evaluation manifest",
            expected: MANIFEST_SCHEMA_VERSION,
            found: manifest.schema_version,
        });
    }
    if manifest.name.trim().is_empty() {
        return Err(EvalError::invalid(kind, "manifest name must not be empty"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        ArtifactPaths, CaseReport, RunArtifacts, RunSummary, ScriptReport, ScriptStatus,
        VerifierOutcome, VerifierReport,
    };

    fn run() -> RunReport {
        let artifacts = ArtifactPaths {
            stdout: "runs/candidate/verifier/stdout.txt".into(),
            stderr: "runs/candidate/verifier/stderr.txt".into(),
        };
        RunReport {
            schema_version: 1,
            manifest: ManifestDescriptor { schema_version: 1, name: "suite".into() },
            subject: "candidate".into(),
            artifacts: RunArtifacts {
                root: "runs/candidate".into(),
                report: "runs/candidate/report.json".into(),
            },
            cases: vec![CaseReport {
                id: "case-1".into(),
                run: ScriptReport { status: ScriptStatus::Completed, steps: vec![] },
                verifier: VerifierReport {
                    outcome: VerifierOutcome::Passed,
                    exit_code: Some(0),
                    message: None,
                    artifacts,
                },
                passed: true,
            }],
            summary: RunSummary { total: 1, passed: 1, failed: 0 },
        }
    }

    fn verdict() -> IndependentVerdict {
        IndependentVerdict {
            case_id: "case-1".into(),
            outcome: VerdictOutcome::Pass,
            rationale: "The required behavior is present.".into(),
            evidence: vec!["runs/candidate/verifier/stdout.txt".into()],
        }
    }

    #[test]
    fn independent_verdicts_match_exactly_one_run() {
        let run = run();
        let report = IndependentVerdictReport::new(&run, "reviewer-a", vec![verdict()]).unwrap();
        report.validate_for_run(&run).unwrap();

        let mut wrong_subject = run.clone();
        wrong_subject.subject = "baseline".into();
        wrong_subject.artifacts.root = "runs/baseline".into();
        wrong_subject.artifacts.report = "runs/baseline/report.json".into();
        assert!(report.validate_for_run(&wrong_subject).is_err());

        let missing = IndependentVerdictReport::new(&run, "reviewer-a", vec![]);
        assert!(missing.is_err());
    }

    #[test]
    fn evidence_cannot_escape_the_output_root() {
        let mut verdict = verdict();
        verdict.evidence = vec!["../private.txt".into()];
        assert!(IndependentVerdictReport::new(&run(), "reviewer-a", vec![verdict]).is_err());
    }
}
