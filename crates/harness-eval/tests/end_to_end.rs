#![cfg(unix)]

use harness_eval::{
    ComparisonInput, EvaluationManifest, EvaluationRunner, IndependentVerdict,
    IndependentVerdictReport, PairedComparisonRecord, Preference, VerdictOutcome,
};
use tempfile::tempdir;
use tokio::fs;

#[tokio::test]
async fn reports_verdicts_and_comparisons_form_a_json_workflow() {
    let workspace = tempdir().unwrap();
    let output = tempdir().unwrap();
    let manifest = EvaluationManifest::from_json_slice(
        br#"{
            "schema_version": 1,
            "name": "public-api-smoke",
            "default_timeout_ms": 2000,
            "cases": [{
                "id": "greeting",
                "script": {"steps": [{
                    "name": "greet",
                    "command": {
                        "program": "sh",
                        "args": ["-c", "if [ \"$HARNESS_EVAL_SUBJECT\" = candidate ]; then printf good; else printf bad; fi"]
                    }
                }]},
                "verifier": {
                    "command": {
                        "program": "sh",
                        "args": ["-c", "test \"$(cat \"$HARNESS_EVAL_RUN_DIR/cases/greeting/steps/00-greet/stdout.txt\")\" = good"]
                    }
                }
            }]
        }"#,
    )
    .unwrap();
    let runner = EvaluationRunner::new(manifest, workspace.path(), output.path()).unwrap();
    let baseline = runner.run("baseline").await.unwrap();
    let candidate = runner.run("candidate").await.unwrap();
    assert!(!baseline.cases[0].passed);
    assert!(candidate.cases[0].passed);

    let baseline_verdicts = IndependentVerdictReport::new(
        &baseline,
        "test-reviewer",
        vec![verdict(&baseline, VerdictOutcome::Fail)],
    )
    .unwrap();
    let candidate_verdicts = IndependentVerdictReport::new(
        &candidate,
        "test-reviewer",
        vec![verdict(&candidate, VerdictOutcome::Pass)],
    )
    .unwrap();
    let baseline_verdict_path = output.path().join("verdicts/baseline.json");
    let candidate_verdict_path = output.path().join("verdicts/candidate.json");
    baseline_verdicts.save(&baseline_verdict_path).await.unwrap();
    candidate_verdicts.save(&candidate_verdict_path).await.unwrap();
    assert_eq!(
        IndependentVerdictReport::load(&candidate_verdict_path).await.unwrap(),
        candidate_verdicts
    );

    let comparison = PairedComparisonRecord::new(
        ComparisonInput::new(&baseline, &baseline_verdicts, "verdicts/baseline.json"),
        ComparisonInput::new(&candidate, &candidate_verdicts, "verdicts/candidate.json"),
    )
    .unwrap();
    assert_eq!(comparison.cases[0].preference, Preference::Candidate);
    assert_eq!(comparison.summary.candidate_preferred, 1);
    let comparison_path = output.path().join("comparisons/preference.json");
    comparison.save(&comparison_path).await.unwrap();
    assert_eq!(PairedComparisonRecord::load(&comparison_path).await.unwrap(), comparison);

    let report_json: serde_json::Value = serde_json::from_slice(
        &fs::read(output.path().join(&candidate.artifacts.report)).await.unwrap(),
    )
    .unwrap();
    assert_eq!(report_json["schema_version"], 1);
    assert_eq!(report_json["cases"][0]["verifier"]["outcome"], "passed");
    assert!(report_json.get("started_at").is_none());
}

fn verdict(run: &harness_eval::RunReport, outcome: VerdictOutcome) -> IndependentVerdict {
    IndependentVerdict {
        case_id: run.cases[0].id.clone(),
        outcome,
        rationale: "Independent inspection of the persisted verifier artifact.".into(),
        evidence: vec![run.cases[0].verifier.artifacts.stdout.clone()],
    }
}
