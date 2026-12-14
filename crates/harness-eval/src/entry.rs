//! Whole-run operations for a command-line front end.
//!
//! [`crate::run_suite`] runs a suite; the functions here cover what a
//! `harness eval` subcommand needs besides that: comparing two finished runs
//! and re-rendering a report from stored results.

use std::path::{Path, PathBuf};

use crate::{
    EvalError, ResultsComparison, SuiteResults, compare_results_at, json,
    report::{render_comparison, render_report},
    results::{REPORT_FILE, RESULTS_FILE},
};

pub const COMPARISON_FILE: &str = "comparison.json";
pub const COMPARISON_REPORT_FILE: &str = "COMPARISON.md";

/// The files written by [`compare_runs`].
#[derive(Clone, Debug, PartialEq)]
pub struct ComparisonOutput {
    pub comparison: ResultsComparison,
    pub comparison_path: PathBuf,
    pub report_path: PathBuf,
}

/// Compare two run directories and write `comparison.json` and
/// `COMPARISON.md` into `output_dir`.
///
/// Each run directory must contain the `results.json` that
/// [`crate::run_suite`] wrote. Both must be runs of the same suite.
pub async fn compare_runs(
    baseline_run_dir: impl AsRef<Path>,
    candidate_run_dir: impl AsRef<Path>,
    output_dir: impl AsRef<Path>,
    alpha: f64,
) -> Result<ComparisonOutput, EvalError> {
    let baseline = SuiteResults::load(baseline_run_dir.as_ref().join(RESULTS_FILE)).await?;
    let candidate = SuiteResults::load(candidate_run_dir.as_ref().join(RESULTS_FILE)).await?;
    let comparison = compare_results_at(&baseline, &candidate, alpha)?;
    let comparison_path = output_dir.as_ref().join(COMPARISON_FILE);
    let report_path = output_dir.as_ref().join(COMPARISON_REPORT_FILE);
    comparison.save(&comparison_path).await?;
    json::write_text(&report_path, render_comparison(&comparison).as_bytes()).await?;
    Ok(ComparisonOutput { comparison, comparison_path, report_path })
}

/// Re-render `REPORT.md` from a run directory's `results.json`.
pub async fn rewrite_report(run_dir: impl AsRef<Path>) -> Result<PathBuf, EvalError> {
    let results = SuiteResults::load(run_dir.as_ref().join(RESULTS_FILE)).await?;
    let report_path = run_dir.as_ref().join(REPORT_FILE);
    json::write_text(&report_path, render_report(&results).as_bytes()).await?;
    Ok(report_path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        DEFAULT_ALPHA, Significance,
        results::{
            Outcome,
            tests::{results, task},
        },
    };

    #[tokio::test]
    async fn runs_are_compared_from_disk_and_reports_can_be_rewritten() {
        let root = tempfile::tempdir().unwrap();
        let (baseline, candidate) = (root.path().join("base"), root.path().join("cand"));
        results("base", vec![task("a", &[Outcome::VerifierFailed])])
            .save(baseline.join(RESULTS_FILE))
            .await
            .unwrap();
        results("cand", vec![task("a", &[Outcome::Passed])])
            .save(candidate.join(RESULTS_FILE))
            .await
            .unwrap();

        let output = compare_runs(&baseline, &candidate, root.path().join("out"), DEFAULT_ALPHA)
            .await
            .unwrap();
        assert_eq!(output.comparison.significance, Significance::InsufficientData);
        assert_eq!(
            ResultsComparison::load(&output.comparison_path).await.unwrap(),
            output.comparison
        );
        let report = std::fs::read_to_string(&output.report_path).unwrap();
        assert!(report.contains("No conclusion."));

        let report_path = rewrite_report(&candidate).await.unwrap();
        assert!(std::fs::read_to_string(report_path).unwrap().contains("# Evaluation report"));

        let missing = compare_runs(&baseline, root.path().join("nope"), root.path(), DEFAULT_ALPHA);
        assert!(matches!(missing.await.unwrap_err(), EvalError::Io { .. }));
    }
}
