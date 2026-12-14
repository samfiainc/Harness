//! Predictions in the format the SWE-bench evaluation harness reads.
//!
//! `python -m swebench.harness.run_evaluation --predictions_path <file>`
//! accepts a `.jsonl` file with one object per line (or a `.json` array) with
//! exactly these keys: `instance_id`, `model_name_or_path`, `model_patch`.
//! See <https://github.com/SWE-bench/SWE-bench/blob/main/docs/guides/evaluation.md>.

use std::{
    collections::BTreeSet,
    io::Write as _,
    path::{Path, PathBuf},
};

use harness_eval::{FINAL_DIFF_FILE, Outcome, SuiteResults, attempt_directory};
use serde::{Deserialize, Serialize};

use crate::{EvalError, dataset::validate_instance_id};

/// One line of a predictions file.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Prediction {
    pub instance_id: String,
    /// A label for the system that produced the patch. The official harness
    /// uses it as a directory name in its logs.
    pub model_name_or_path: String,
    /// A unified diff against the instance's `base_commit`. Empty when the
    /// attempt produced no change; the official harness counts those as
    /// "instances with empty patches" rather than evaluating them.
    pub model_patch: String,
}

/// Predictions collected from a run, with everything that needs attention.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PredictionSet {
    /// Sorted by instance id, one per task in the run.
    pub predictions: Vec<Prediction>,
    /// Human-readable notes: empty patches, truncated diffs, missing files.
    pub warnings: Vec<String>,
}

impl Prediction {
    pub fn validate(&self) -> Result<(), EvalError> {
        validate_instance_id(&self.instance_id).map_err(EvalError::InvalidPrediction)?;
        let model = &self.model_name_or_path;
        // The official harness replaces '/' itself; anything else that is
        // awkward in a directory name is refused here.
        let plain = !model.trim().is_empty()
            && model != "."
            && model != ".."
            && model.chars().all(|character| {
                character.is_ascii_alphanumeric() || "._-/:@+".contains(character)
            });
        if !plain {
            return Err(EvalError::InvalidPrediction(format!(
                "model_name_or_path {model:?} must be a plain label"
            )));
        }
        Ok(())
    }
}

impl PredictionSet {
    /// Collect one prediction per task from a finished run of a suite built
    /// with [`crate::SweBenchInstance::to_task`].
    ///
    /// The patch is the `final.diff` the runner stored for the given attempt
    /// (1 for a single-attempt run). An attempt with no stored diff, an
    /// empty diff, or a diff that was truncated on disk yields an empty
    /// patch and a warning: an incomplete patch must never be submitted as
    /// if it were the agent's answer.
    pub fn from_run(
        run_dir: impl AsRef<Path>,
        results: &SuiteResults,
        attempt: u32,
        model_name_or_path: &str,
    ) -> Result<Self, EvalError> {
        let run_dir = run_dir.as_ref();
        let mut predictions = Vec::with_capacity(results.tasks.len());
        let mut warnings = Vec::new();
        for task in &results.tasks {
            let id = &task.task_id;
            let stored = task.attempts.iter().find(|stored| stored.attempt == attempt);
            let mut model_patch = String::new();
            match stored {
                None => warnings.push(format!("{id}: no attempt {attempt}; empty patch")),
                Some(stored) if stored.outcome == Outcome::Skipped => {
                    warnings.push(format!("{id}: skipped ({}); empty patch", stored.detail));
                }
                Some(stored) => match &stored.diff {
                    None => warnings.push(format!(
                        "{id}: no diff was recorded ({}); empty patch",
                        stored.outcome.as_str()
                    )),
                    Some(diff) if diff.truncated => warnings.push(format!(
                        "{id}: the stored diff was truncated at the runner's size limit; \
                         empty patch (raise max_diff_bytes and re-run)"
                    )),
                    Some(diff) if diff.changed_files.is_empty() => {
                        warnings.push(format!("{id}: the attempt changed nothing; empty patch"));
                    }
                    Some(_) => {
                        let path = attempt_directory(run_dir, id, attempt).join(FINAL_DIFF_FILE);
                        match std::fs::read(&path) {
                            Ok(bytes) => {
                                model_patch = String::from_utf8_lossy(&bytes).into_owned();
                            }
                            Err(error) => warnings.push(format!(
                                "{id}: cannot read {}: {error}; empty patch",
                                path.display()
                            )),
                        }
                    }
                },
            }
            let prediction = Prediction {
                instance_id: id.clone(),
                model_name_or_path: model_name_or_path.to_owned(),
                model_patch,
            };
            prediction.validate()?;
            predictions.push(prediction);
        }
        predictions.sort_by(|left, right| left.instance_id.cmp(&right.instance_id));
        Ok(Self { predictions, warnings })
    }

    /// Write the predictions as JSON Lines, atomically. The path must end in
    /// `.jsonl`, which is how the official harness recognises the format.
    pub fn write_jsonl(&self, path: impl AsRef<Path>) -> Result<(), EvalError> {
        write_predictions_jsonl(path, &self.predictions)
    }
}

/// Write predictions as JSON Lines, atomically.
pub fn write_predictions_jsonl(
    path: impl AsRef<Path>,
    predictions: &[Prediction],
) -> Result<(), EvalError> {
    let path = path.as_ref();
    if path.extension().and_then(|extension| extension.to_str()) != Some("jsonl") {
        return Err(EvalError::InvalidPrediction(format!(
            "{} must end in .jsonl for the SWE-bench harness to read it",
            path.display()
        )));
    }
    let mut ids = BTreeSet::new();
    let mut bytes = Vec::new();
    for prediction in predictions {
        prediction.validate()?;
        if !ids.insert(prediction.instance_id.as_str()) {
            return Err(EvalError::InvalidPrediction(format!(
                "duplicate prediction for {:?}",
                prediction.instance_id
            )));
        }
        serde_json::to_writer(&mut bytes, prediction)
            .map_err(|error| EvalError::json(path, error))?;
        bytes.push(b'\n');
    }
    if let Some(parent) = path.parent().filter(|parent| !parent.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent).map_err(|error| EvalError::io(parent, error))?;
    }
    let mut temporary = path.as_os_str().to_owned();
    temporary.push(".tmp");
    let temporary = PathBuf::from(temporary);
    let write = || -> std::io::Result<()> {
        let mut file = std::fs::File::create(&temporary)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        std::fs::rename(&temporary, path)
    };
    write().map_err(|error| {
        let _ = std::fs::remove_file(&temporary);
        EvalError::io(path, error)
    })
}

/// Read a predictions file written by [`write_predictions_jsonl`].
pub fn read_predictions_jsonl(path: impl AsRef<Path>) -> Result<Vec<Prediction>, EvalError> {
    let path = path.as_ref();
    let text = std::fs::read_to_string(path).map_err(|error| EvalError::io(path, error))?;
    text.lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).map_err(|error| EvalError::json(path, error)))
        .collect()
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;

    fn prediction(id: &str, patch: &str) -> Prediction {
        Prediction {
            instance_id: id.into(),
            model_name_or_path: "harness/some-model".into(),
            model_patch: patch.into(),
        }
    }

    #[test]
    fn jsonl_has_exactly_the_keys_the_official_harness_reads() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("out/predictions.jsonl");
        let patch =
            "diff --git a/a.py b/a.py\n--- a/a.py\n+++ b/a.py\n@@ -1 +1 @@\n-x = 1\n+x = 2\n";
        let predictions =
            [prediction("sympy__sympy-20590", patch), prediction("psf__requests-1", "")];
        write_predictions_jsonl(&path, &predictions).unwrap();

        let text = std::fs::read_to_string(&path).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 2);
        let first: Value = serde_json::from_str(lines[0]).unwrap();
        assert_eq!(
            first,
            json!({
                "instance_id": "sympy__sympy-20590",
                "model_name_or_path": "harness/some-model",
                "model_patch": patch
            })
        );
        assert_eq!(first.as_object().unwrap().len(), 3);
        assert_eq!(read_predictions_jsonl(&path).unwrap(), predictions);
        assert!(!directory.path().join("out/predictions.jsonl.tmp").exists());
    }

    #[test]
    fn invalid_predictions_and_paths_are_refused() {
        let directory = tempfile::tempdir().unwrap();
        let jsonl = directory.path().join("p.jsonl");
        let error = |predictions: &[Prediction], path: &Path| {
            write_predictions_jsonl(path, predictions).unwrap_err().to_string()
        };
        assert!(error(&[prediction("a", "")], &directory.path().join("p.json")).contains(".jsonl"));
        assert!(error(&[prediction("a", ""), prediction("a", "")], &jsonl).contains("duplicate"));
        assert!(error(&[prediction("../a", "")], &jsonl).contains("instance_id"));
        let mut unnamed = prediction("a", "");
        unnamed.model_name_or_path = " ".into();
        assert!(error(&[unnamed], &jsonl).contains("plain label"));
        assert!(!jsonl.exists(), "nothing is written when any prediction is invalid");
    }
}
