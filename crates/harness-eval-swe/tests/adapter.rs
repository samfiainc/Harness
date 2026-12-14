use std::{fs, path::Path};

use harness_eval_swe::{
    ArtifactManifest, ArtifactRole, AttemptAction, AttemptStatus, AttemptStore, DatasetManifest,
    SweBenchInstance, extract_patch,
};
use serde_json::json;
use tempfile::tempdir;

fn fixture(path: &str) -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures").join(path)
}

fn write_evidence(
    directory: &Path,
    instance: &SweBenchInstance,
    resolved: bool,
) -> ArtifactManifest {
    let model_output = fs::read_to_string(fixture("model_output.md")).unwrap();
    let patch = extract_patch(&model_output).unwrap();
    let mut instance_json = serde_json::to_vec_pretty(instance).unwrap();
    instance_json.push(b'\n');

    for role in ArtifactRole::ALL {
        let contents = match role {
            ArtifactRole::Instance => instance_json.clone(),
            ArtifactRole::Prompt => instance.problem_statement.as_bytes().to_vec(),
            ArtifactRole::Transcript => serde_json::to_vec(&json!({
                "role": "assistant",
                "content": model_output,
            }))
            .unwrap(),
            ArtifactRole::Patch => patch.as_bytes().to_vec(),
            ArtifactRole::CommandLog => serde_json::to_vec(&json!({
                "command": ["pytest", "-q"],
                "exit_code": if resolved { 0 } else { 1 },
            }))
            .unwrap(),
            ArtifactRole::TestOutput => {
                if resolved {
                    b"1 passed\n".to_vec()
                } else {
                    b"1 failed\n".to_vec()
                }
            }
            ArtifactRole::Evaluation => serde_json::to_vec_pretty(&json!({
                "instance_id": instance.instance_id,
                "resolved": resolved,
                "fail_to_pass": instance.fail_to_pass,
                "pass_to_pass": instance.pass_to_pass,
            }))
            .unwrap(),
        };
        fs::write(directory.join(role.default_path()), contents).unwrap();
    }

    let files = ArtifactRole::ALL
        .into_iter()
        .map(|role| (role, role.default_path().into()))
        .collect::<Vec<_>>();
    ArtifactManifest::build(directory, &files).unwrap()
}

#[test]
fn local_dataset_flows_through_resumable_verified_attempt() {
    let dataset = DatasetManifest::load(fixture("dataset.json")).unwrap();
    let instance = &dataset.instances[0];
    let temp = tempdir().unwrap();
    let store = AttemptStore::new(temp.path());

    assert_eq!(store.prepare(&instance.instance_id, 1).unwrap(), AttemptAction::Start);
    let running = store.start(&instance.instance_id, 1).unwrap();
    assert_eq!(store.prepare(&instance.instance_id, 1).unwrap(), AttemptAction::Resume(running));

    let directory = store.attempt_dir(&instance.instance_id, 1).unwrap();
    let artifacts = write_evidence(&directory, instance, true);
    let completed =
        store.complete(&instance.instance_id, 1, AttemptStatus::Succeeded, &artifacts).unwrap();
    assert_eq!(completed.status, AttemptStatus::Succeeded);

    let reopened = AttemptStore::new(temp.path());
    assert_eq!(reopened.prepare(&instance.instance_id, 1).unwrap(), AttemptAction::Skip(completed));
    let stored = ArtifactManifest::load(&directory).unwrap();
    stored.verify_files(&directory).unwrap();
    assert_eq!(
        fs::read_to_string(directory.join(ArtifactRole::Patch.default_path())).unwrap(),
        include_str!("fixtures/expected.patch")
    );
}

#[test]
fn failed_attempt_with_complete_evidence_is_skipped() {
    let dataset = DatasetManifest::load(fixture("dataset.json")).unwrap();
    let instance = &dataset.instances[0];
    let temp = tempdir().unwrap();
    let store = AttemptStore::new(temp.path());
    store.start(&instance.instance_id, 2).unwrap();
    let directory = store.attempt_dir(&instance.instance_id, 2).unwrap();
    let artifacts = write_evidence(&directory, instance, false);
    store.complete(&instance.instance_id, 2, AttemptStatus::Failed, &artifacts).unwrap();
    assert!(matches!(
        store.prepare(&instance.instance_id, 2).unwrap(),
        AttemptAction::Skip(manifest) if manifest.status == AttemptStatus::Failed
    ));
}

#[test]
fn terminal_attempt_with_missing_or_changed_evidence_is_not_skipped() {
    let dataset = DatasetManifest::load(fixture("dataset.json")).unwrap();
    let instance = &dataset.instances[0];
    let temp = tempdir().unwrap();
    let store = AttemptStore::new(temp.path());
    store.start(&instance.instance_id, 1).unwrap();
    let directory = store.attempt_dir(&instance.instance_id, 1).unwrap();
    let artifacts = write_evidence(&directory, instance, true);
    store.complete(&instance.instance_id, 1, AttemptStatus::Succeeded, &artifacts).unwrap();

    fs::remove_file(directory.join(ArtifactRole::Transcript.default_path())).unwrap();
    assert!(store.prepare(&instance.instance_id, 1).is_err());

    let artifacts = write_evidence(&directory, instance, true);
    let mut manifest = store.load(&instance.instance_id, 1).unwrap();
    manifest.status = AttemptStatus::Running;
    manifest.finished_at = None;
    fs::write(directory.join("attempt.json"), serde_json::to_vec_pretty(&manifest).unwrap())
        .unwrap();
    store.complete(&instance.instance_id, 1, AttemptStatus::Succeeded, &artifacts).unwrap();
    fs::write(directory.join(ArtifactRole::Patch.default_path()), "tampered").unwrap();
    assert!(store.prepare(&instance.instance_id, 1).is_err());
}

#[test]
fn existing_orphan_directory_fails_closed() {
    let temp = tempdir().unwrap();
    let store = AttemptStore::new(temp.path());
    fs::create_dir_all(temp.path().join("psf__requests-1/attempt-1")).unwrap();
    assert!(store.prepare("psf__requests-1", 1).is_err());
}
