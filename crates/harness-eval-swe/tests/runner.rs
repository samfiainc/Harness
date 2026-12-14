//! A SWE-bench record run through the `harness-eval` runner and exported as
//! a prediction, entirely offline against a local repository.

#![cfg(unix)]

use std::{
    path::{Path, PathBuf},
    process::Command,
    sync::Arc,
};

use async_trait::async_trait;
use harness_eval::{
    AgentError, AgentOutcome, AgentRequest, EvalAgent, Outcome, REPORT_FILE, RunConfig,
    SharedAgent, run_suite,
};
use harness_eval_swe::{
    DATASET_SCHEMA_VERSION, DatasetManifest, PredictionSet, SUITE_NOTE, SweBenchInstance,
    read_predictions_jsonl,
};
use serde_json::json;
use tempfile::{TempDir, tempdir};

fn git(directory: &Path, arguments: &[&str]) -> String {
    let output = Command::new("git")
        .current_dir(directory)
        .args(["-c", "user.name=Fixture", "-c", "user.email=fixture@example.invalid"])
        .args(["-c", "commit.gpgsign=false", "-c", "init.defaultBranch=main"])
        .args(arguments)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {arguments:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

/// A local "upstream" repository with two commits; returns the first one.
fn repository(root: &Path) -> (PathBuf, String) {
    let repositories = root.join("repos");
    let clone = repositories.join("psf__requests");
    std::fs::create_dir_all(clone.join("requests")).unwrap();
    std::fs::write(clone.join("requests/greeting.py"), "def greet(name):\n    return \"Hello\"\n")
        .unwrap();
    git(&clone, &["init", "--quiet"]);
    git(&clone, &["add", "--all"]);
    git(&clone, &["commit", "--quiet", "-m", "base"]);
    let base = git(&clone, &["rev-parse", "HEAD"]);
    std::fs::write(clone.join("requests/later.py"), "LATER = True\n").unwrap();
    git(&clone, &["add", "--all"]);
    git(&clone, &["commit", "--quiet", "-m", "later"]);
    (repositories, base)
}

fn dataset(base_commit: &str, ids: &[&str]) -> DatasetManifest {
    let instances = ids
        .iter()
        .map(|id| {
            serde_json::from_value::<SweBenchInstance>(json!({
                "instance_id": id,
                "repo": "psf/requests",
                "base_commit": base_commit,
                "problem_statement": "greet() ignores its argument.\n",
                "hints_text": "SECRET-HINT: use an f-string",
                "patch": "SECRET-GOLD-PATCH",
                "test_patch": "SECRET-TEST-PATCH",
                "FAIL_TO_PASS": "[\"tests/test_greeting.py::test_secret_name\"]",
                "PASS_TO_PASS": "[]",
                "difficulty": "<15 min fix"
            }))
            .unwrap()
        })
        .collect();
    DatasetManifest {
        schema_version: DATASET_SCHEMA_VERSION,
        name: "SWE-bench_Verified-local-fixture".into(),
        revision: "fixture".into(),
        instances,
    }
}

/// Fixes the first instance and leaves the second untouched.
struct Patcher;

#[async_trait]
impl EvalAgent for Patcher {
    async fn run(&self, request: AgentRequest<'_>) -> Result<AgentOutcome, AgentError> {
        assert!(request.prompt.contains("greet() ignores its argument."));
        assert!(
            !request.workspace.join("requests/later.py").exists(),
            "checked out at base_commit"
        );
        if request.task.id == "psf__requests-1" {
            std::fs::write(
                request.workspace.join("requests/greeting.py"),
                "def greet(name):\n    return f\"Hello, {name}\"\n",
            )
            .unwrap();
        }
        Ok(AgentOutcome::completed("done"))
    }
}

async fn run(root: &TempDir, manifest: &DatasetManifest, repositories: &Path) -> PredictionSet {
    let suite = manifest.to_suite(repositories).unwrap();
    let run_dir = root.path().join("run");
    let mut config = RunConfig::new(&run_dir, "fixture-agent");
    config.workspace_root = Some(root.path().join("work"));
    let output = run_suite(&suite, Arc::new(SharedAgent(Arc::new(Patcher))), config).await.unwrap();
    let outcomes: Vec<Outcome> =
        output.results.tasks.iter().map(|task| task.attempts[0].outcome).collect();
    assert_eq!(outcomes, [Outcome::Passed, Outcome::VerifierFailed]);
    let report = std::fs::read_to_string(run_dir.join(REPORT_FILE)).unwrap();
    assert!(report.contains("no SWE-bench score can be read from this report"));
    PredictionSet::from_run(&run_dir, &output.results, 1, "harness/fixture").unwrap()
}

#[tokio::test]
async fn an_instance_becomes_a_task_and_its_diff_becomes_an_applicable_prediction() {
    let root = tempdir().unwrap();
    let (repositories, base) = repository(root.path());
    let manifest = dataset(&base, &["psf__requests-1", "psf__requests-2"]);
    let set = run(&root, &manifest, &repositories).await;

    assert_eq!(set.predictions.len(), 2);
    assert_eq!(set.predictions[0].instance_id, "psf__requests-1");
    assert_eq!(set.predictions[0].model_name_or_path, "harness/fixture");
    assert!(set.predictions[0].model_patch.contains("+    return f\"Hello, {name}\""));
    assert_eq!(set.predictions[1].model_patch, "", "no change means an empty patch");
    assert_eq!(set.warnings.len(), 1);
    assert!(set.warnings[0].contains("psf__requests-2"), "{:?}", set.warnings);

    let path = root.path().join("predictions.jsonl");
    set.write_jsonl(&path).unwrap();
    assert_eq!(read_predictions_jsonl(&path).unwrap(), set.predictions);

    // The patch applies to a pristine checkout of base_commit, which is what
    // the official harness does with it.
    let pristine = root.path().join("pristine");
    git(
        root.path(),
        &["clone", "--quiet", &repositories.join("psf__requests").to_string_lossy(), "pristine"],
    );
    git(&pristine, &["checkout", "--quiet", "--detach", &base]);
    let patch = root.path().join("model.patch");
    std::fs::write(&patch, &set.predictions[0].model_patch).unwrap();
    git(&pristine, &["apply", "--check", &patch.to_string_lossy()]);
    git(&pristine, &["apply", &patch.to_string_lossy()]);
    assert!(
        std::fs::read_to_string(pristine.join("requests/greeting.py")).unwrap().contains("{name}")
    );
}

#[test]
fn tasks_never_reveal_grading_material_and_need_a_local_clone() {
    let root = tempdir().unwrap();
    let manifest = dataset("0123456789abcdef0123456789abcdef01234567", &["psf__requests-1"]);
    let suite = manifest.to_suite(root.path().join("repos")).unwrap();
    assert_eq!(suite.manifest.note.as_deref(), Some(SUITE_NOTE));
    let task = &suite.tasks[0];
    let encoded = serde_json::to_string(task).unwrap();
    for secret in ["SECRET-HINT", "SECRET-GOLD-PATCH", "SECRET-TEST-PATCH", "test_secret_name"] {
        assert!(!encoded.contains(secret), "{secret} leaked into the task");
    }
    assert_eq!(task.category, "swe-bench");
    assert_eq!(task.tags, ["psf/requests", "<15 min fix"]);
    assert!(encoded.contains("psf__requests"));
    assert_eq!(manifest.instances[0].repository_directory_name(), "psf__requests");
}

#[tokio::test]
async fn a_missing_local_clone_is_an_infrastructure_error_not_a_download() {
    let root = tempdir().unwrap();
    let manifest = dataset("0123456789abcdef0123456789abcdef01234567", &["psf__requests-1"]);
    let suite = manifest.to_suite(root.path().join("no-repos")).unwrap();
    let mut config = RunConfig::new(root.path().join("run"), "fixture-agent");
    config.workspace_root = Some(root.path().join("work"));
    let output = run_suite(&suite, Arc::new(SharedAgent(Arc::new(Patcher))), config).await.unwrap();
    let attempt = &output.results.tasks[0].attempts[0];
    assert_eq!(attempt.outcome, Outcome::InfrastructureError);
    assert!(attempt.detail.contains("never clones from a network"), "{}", attempt.detail);

    let set = PredictionSet::from_run(root.path().join("run"), &output.results, 1, "m").unwrap();
    assert_eq!(set.predictions[0].model_patch, "");
    assert!(set.warnings[0].contains("no diff was recorded"), "{:?}", set.warnings);
}
