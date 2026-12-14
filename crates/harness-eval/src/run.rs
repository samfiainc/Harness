use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

use serde::{Deserialize, Serialize};
use tokio::{fs, process::Command, time};

use crate::{
    EvalError, EvaluationManifest, ManifestDescriptor,
    manifest::{MANIFEST_SCHEMA_VERSION, validate_component, validate_relative_path},
};

pub const RUN_REPORT_SCHEMA_VERSION: u32 = 1;

#[derive(Clone, Debug)]
pub struct EvaluationRunner {
    manifest: EvaluationManifest,
    workspace: PathBuf,
    output_root: PathBuf,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunReport {
    pub schema_version: u32,
    pub manifest: ManifestDescriptor,
    pub subject: String,
    pub artifacts: RunArtifacts,
    pub cases: Vec<CaseReport>,
    pub summary: RunSummary,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunArtifacts {
    pub root: PathBuf,
    pub report: PathBuf,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CaseReport {
    pub id: String,
    pub run: ScriptReport,
    pub verifier: VerifierReport,
    pub passed: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScriptReport {
    pub status: ScriptStatus,
    pub steps: Vec<StepReport>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScriptStatus {
    Completed,
    Failed,
    TimedOut,
    Error,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StepReport {
    pub name: String,
    pub status: StepStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    pub artifacts: ArtifactPaths,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StepStatus {
    Completed,
    Failed,
    TimedOut,
    Error,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VerifierReport {
    pub outcome: VerifierOutcome,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    pub artifacts: ArtifactPaths,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VerifierOutcome {
    Passed,
    Failed,
    TimedOut,
    Error,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArtifactPaths {
    pub stdout: PathBuf,
    pub stderr: PathBuf,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunSummary {
    pub total: usize,
    pub passed: usize,
    pub failed: usize,
}

struct ProcessOutput {
    status: StepStatus,
    exit_code: Option<i32>,
    message: Option<String>,
}

struct ProcessContext<'a> {
    artifacts: &'a ArtifactPaths,
    run_directory: &'a Path,
    subject: &'a str,
    case_id: &'a str,
    step_name: Option<&'a str>,
}

impl EvaluationRunner {
    pub fn new(
        manifest: EvaluationManifest,
        workspace: impl Into<PathBuf>,
        output_root: impl Into<PathBuf>,
    ) -> Result<Self, EvalError> {
        manifest.validate()?;
        Ok(Self { manifest, workspace: workspace.into(), output_root: output_root.into() })
    }

    /// Execute every case serially and atomically write its versioned JSON report.
    ///
    /// A failed or timed-out script step stops only that case's script. The
    /// verifier runs in a fresh process, and execution then continues with the
    /// next case. No shell is inserted around any command.
    pub async fn run(&self, subject: &str) -> Result<RunReport, EvalError> {
        validate_component(subject, "run subject")?;
        let run_root = PathBuf::from("runs").join(subject);
        let run_directory = self.output_root.join(&run_root);
        let mut cases = Vec::with_capacity(self.manifest.cases.len());

        for case in &self.manifest.cases {
            let case_root = run_root.join("cases").join(&case.id);
            let mut steps = Vec::with_capacity(case.script.steps.len());
            let mut script_status = ScriptStatus::Completed;

            for (index, step) in case.script.steps.iter().enumerate() {
                let artifacts = ArtifactPaths::new(
                    case_root.join("steps").join(format!("{index:02}-{}", step.name)),
                );
                let timeout = Duration::from_millis(
                    step.timeout_ms.unwrap_or(self.manifest.default_timeout_ms),
                );
                let output = self
                    .execute(
                        &step.command,
                        timeout,
                        ProcessContext {
                            artifacts: &artifacts,
                            run_directory: &run_directory,
                            subject,
                            case_id: &case.id,
                            step_name: Some(&step.name),
                        },
                    )
                    .await?;
                let status = output.status;
                steps.push(StepReport {
                    name: step.name.clone(),
                    status,
                    exit_code: output.exit_code,
                    message: output.message,
                    artifacts,
                });
                if status != StepStatus::Completed {
                    script_status = match status {
                        StepStatus::Failed => ScriptStatus::Failed,
                        StepStatus::TimedOut => ScriptStatus::TimedOut,
                        StepStatus::Error => ScriptStatus::Error,
                        StepStatus::Completed => unreachable!(),
                    };
                    break;
                }
            }

            let verifier_artifacts = ArtifactPaths::new(case_root.join("verifier"));
            let verifier_timeout = Duration::from_millis(
                case.verifier.timeout_ms.unwrap_or(self.manifest.default_timeout_ms),
            );
            let verifier_output = self
                .execute(
                    &case.verifier.command,
                    verifier_timeout,
                    ProcessContext {
                        artifacts: &verifier_artifacts,
                        run_directory: &run_directory,
                        subject,
                        case_id: &case.id,
                        step_name: None,
                    },
                )
                .await?;
            let verifier = VerifierReport {
                outcome: match verifier_output.status {
                    StepStatus::Completed => VerifierOutcome::Passed,
                    StepStatus::Failed => VerifierOutcome::Failed,
                    StepStatus::TimedOut => VerifierOutcome::TimedOut,
                    StepStatus::Error => VerifierOutcome::Error,
                },
                exit_code: verifier_output.exit_code,
                message: verifier_output.message,
                artifacts: verifier_artifacts,
            };
            let passed = script_status == ScriptStatus::Completed
                && verifier.outcome == VerifierOutcome::Passed;
            cases.push(CaseReport {
                id: case.id.clone(),
                run: ScriptReport { status: script_status, steps },
                verifier,
                passed,
            });
        }

        let passed = cases.iter().filter(|case| case.passed).count();
        let report = RunReport {
            schema_version: RUN_REPORT_SCHEMA_VERSION,
            manifest: self.manifest.descriptor(),
            subject: subject.to_owned(),
            artifacts: RunArtifacts { report: run_root.join("report.json"), root: run_root },
            summary: RunSummary { total: cases.len(), passed, failed: cases.len() - passed },
            cases,
        };
        report.save(&self.output_root).await?;
        Ok(report)
    }

    async fn execute(
        &self,
        spec: &crate::CommandSpec,
        timeout: Duration,
        context: ProcessContext<'_>,
    ) -> Result<ProcessOutput, EvalError> {
        let artifact_directory = self
            .output_root
            .join(&context.artifacts.stdout)
            .parent()
            .expect("stdout artifact always has a parent")
            .to_path_buf();
        fs::create_dir_all(&artifact_directory)
            .await
            .map_err(|error| EvalError::io(&artifact_directory, error))?;
        let stdout_path = self.output_root.join(&context.artifacts.stdout);
        let stderr_path = self.output_root.join(&context.artifacts.stderr);
        let stdout = fs::File::create(&stdout_path)
            .await
            .map_err(|error| EvalError::io(&stdout_path, error))?;
        let stderr = fs::File::create(&stderr_path)
            .await
            .map_err(|error| EvalError::io(&stderr_path, error))?;
        let stdout = stdout.into_std().await;
        let stderr = stderr.into_std().await;

        let cwd = spec
            .cwd
            .as_ref()
            .map_or_else(|| self.workspace.clone(), |cwd| self.workspace.join(cwd));
        let mut command = Command::new(&spec.program);
        command
            .args(&spec.args)
            .current_dir(cwd)
            .envs(&spec.env)
            .env("HARNESS_EVAL", "1")
            .env("HARNESS_EVAL_SUBJECT", context.subject)
            .env("HARNESS_EVAL_CASE_ID", context.case_id)
            .env("HARNESS_EVAL_WORKSPACE", &self.workspace)
            .env("HARNESS_EVAL_RUN_DIR", context.run_directory)
            .stdin(Stdio::null())
            .stdout(Stdio::from(stdout))
            .stderr(Stdio::from(stderr))
            .kill_on_drop(true);
        if let Some(step_name) = context.step_name {
            command.env("HARNESS_EVAL_STEP_NAME", step_name);
        }

        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(error) => {
                return Ok(ProcessOutput {
                    status: StepStatus::Error,
                    exit_code: None,
                    message: Some(error.to_string()),
                });
            }
        };
        match time::timeout(timeout, child.wait()).await {
            Ok(Ok(status)) => Ok(ProcessOutput {
                status: if status.success() { StepStatus::Completed } else { StepStatus::Failed },
                exit_code: status.code(),
                message: None,
            }),
            Ok(Err(error)) => Ok(ProcessOutput {
                status: StepStatus::Error,
                exit_code: None,
                message: Some(error.to_string()),
            }),
            Err(_) => {
                let cleanup_error = match child.kill().await {
                    Ok(()) => child.wait().await.err(),
                    Err(error) => Some(error),
                };
                Ok(ProcessOutput {
                    status: StepStatus::TimedOut,
                    exit_code: None,
                    message: cleanup_error
                        .map(|error| format!("failed to clean up timed-out process: {error}")),
                })
            }
        }
    }
}

impl ArtifactPaths {
    fn new(directory: PathBuf) -> Self {
        Self { stdout: directory.join("stdout.txt"), stderr: directory.join("stderr.txt") }
    }

    fn validate(&self) -> Result<(), EvalError> {
        validate_relative_path(&self.stdout, "stdout artifact")?;
        validate_relative_path(&self.stderr, "stderr artifact")
    }
}

impl RunReport {
    pub async fn load(path: impl AsRef<Path>) -> Result<Self, EvalError> {
        let report: Self = crate::json::read(path.as_ref()).await?;
        report.validate()?;
        Ok(report)
    }

    pub async fn save(&self, output_root: impl AsRef<Path>) -> Result<(), EvalError> {
        self.validate()?;
        crate::json::write(&output_root.as_ref().join(&self.artifacts.report), self).await
    }

    pub fn validate(&self) -> Result<(), EvalError> {
        if self.schema_version != RUN_REPORT_SCHEMA_VERSION {
            return Err(EvalError::UnsupportedSchema {
                kind: "run report",
                expected: RUN_REPORT_SCHEMA_VERSION,
                found: self.schema_version,
            });
        }
        if self.manifest.schema_version != MANIFEST_SCHEMA_VERSION {
            return Err(EvalError::UnsupportedSchema {
                kind: "evaluation manifest",
                expected: MANIFEST_SCHEMA_VERSION,
                found: self.manifest.schema_version,
            });
        }
        if self.manifest.name.trim().is_empty() {
            return Err(EvalError::invalid("run report", "manifest name must not be empty"));
        }
        validate_component(&self.subject, "run subject")?;
        validate_relative_path(&self.artifacts.root, "run artifact root")?;
        validate_relative_path(&self.artifacts.report, "run report path")?;
        let mut ids = BTreeSet::new();
        for case in &self.cases {
            validate_component(&case.id, "case id")?;
            if !ids.insert(&case.id) {
                return Err(EvalError::invalid(
                    "run report",
                    format!("duplicate case id {:?}", case.id),
                ));
            }
            let expected_passed = case.run.status == ScriptStatus::Completed
                && case.verifier.outcome == VerifierOutcome::Passed;
            if case.passed != expected_passed {
                return Err(EvalError::invalid(
                    "run report",
                    format!("pass flag does not match outcomes for {:?}", case.id),
                ));
            }
            for step in &case.run.steps {
                validate_component(&step.name, "script step name")?;
                step.artifacts.validate()?;
            }
            case.verifier.artifacts.validate()?;
        }
        let passed = self.cases.iter().filter(|case| case.passed).count();
        let expected =
            RunSummary { total: self.cases.len(), passed, failed: self.cases.len() - passed };
        if self.summary != expected {
            return Err(EvalError::invalid("run report", "summary does not match cases"));
        }
        Ok(())
    }
}

// Every case here scripts its steps with `sh`.
#[cfg(all(test, unix))]
mod tests {
    use std::collections::BTreeMap;

    use tempfile::tempdir;

    use super::*;
    use crate::{
        CommandSpec, EvaluationCase, EvaluationManifest, Script, ScriptStep, VerifierSpec,
    };

    fn command(script: &str) -> CommandSpec {
        CommandSpec {
            program: "sh".into(),
            args: vec!["-c".into(), script.into()],
            cwd: None,
            env: BTreeMap::new(),
        }
    }

    fn case(id: &str, script: &str, verifier: &str) -> EvaluationCase {
        EvaluationCase {
            id: id.into(),
            script: Script {
                steps: vec![ScriptStep {
                    name: "execute".into(),
                    command: command(script),
                    timeout_ms: None,
                }],
            },
            verifier: VerifierSpec { command: command(verifier), timeout_ms: None },
        }
    }

    fn manifest(cases: Vec<EvaluationCase>) -> EvaluationManifest {
        EvaluationManifest {
            schema_version: MANIFEST_SCHEMA_VERSION,
            name: "runner-tests".into(),
            default_timeout_ms: 2_000,
            cases,
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn scripted_runs_are_serial_and_byte_for_byte_deterministic() {
        let workspace = tempdir().unwrap();
        let output = tempdir().unwrap();
        let mut first = case(
            "hello",
            "printf hello; printf diagnostic >&2",
            "test \"$(cat \"$HARNESS_EVAL_RUN_DIR/cases/hello/steps/00-execute/stdout.txt\")\" = hello",
        );
        first.script.steps.push(ScriptStep {
            name: "append".into(),
            command: command("printf world"),
            timeout_ms: None,
        });
        let runner =
            EvaluationRunner::new(manifest(vec![first]), workspace.path(), output.path()).unwrap();

        let report = runner.run("candidate").await.unwrap();
        let report_path = output.path().join(&report.artifacts.report);
        let first_bytes = fs::read(&report_path).await.unwrap();
        assert_eq!(report.summary.passed, 1);
        assert_eq!(report.cases[0].run.steps.len(), 2);
        assert_eq!(
            fs::read_to_string(output.path().join(&report.cases[0].run.steps[0].artifacts.stdout))
                .await
                .unwrap(),
            "hello"
        );
        assert_eq!(
            fs::read_to_string(output.path().join(&report.cases[0].run.steps[0].artifacts.stderr))
                .await
                .unwrap(),
            "diagnostic"
        );

        let replayed = runner.run("candidate").await.unwrap();
        let second_bytes = fs::read(report_path).await.unwrap();
        assert_eq!(replayed, report);
        assert_eq!(second_bytes, first_bytes);
        assert_eq!(
            RunReport::load(output.path().join(&report.artifacts.report)).await.unwrap(),
            report
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn timeouts_do_not_block_verifiers_or_later_cases() {
        let workspace = tempdir().unwrap();
        let output = tempdir().unwrap();
        let mut slow = case("slow", "sleep 5", "printf verifier-ran");
        slow.script.steps[0].timeout_ms = Some(25);
        let runner = EvaluationRunner::new(
            manifest(vec![slow, case("next", "printf next", "exit 0")]),
            workspace.path(),
            output.path(),
        )
        .unwrap();

        let report = runner.run("baseline").await.unwrap();
        assert_eq!(report.cases[0].run.status, ScriptStatus::TimedOut);
        assert_eq!(report.cases[0].verifier.outcome, VerifierOutcome::Passed);
        assert!(!report.cases[0].passed);
        assert_eq!(report.cases[1].run.status, ScriptStatus::Completed);
        assert!(report.cases[1].passed);
        assert_eq!(report.summary.failed, 1);
        assert_eq!(
            fs::read_to_string(output.path().join(&report.cases[0].verifier.artifacts.stdout))
                .await
                .unwrap(),
            "verifier-ran"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn verifier_timeout_is_a_structured_outcome() {
        let workspace = tempdir().unwrap();
        let output = tempdir().unwrap();
        let mut case = case("verifier-timeout", "exit 0", "sleep 5");
        case.verifier.timeout_ms = Some(25);
        let runner =
            EvaluationRunner::new(manifest(vec![case]), workspace.path(), output.path()).unwrap();

        let report = runner.run("candidate").await.unwrap();
        assert_eq!(report.cases[0].run.status, ScriptStatus::Completed);
        assert_eq!(report.cases[0].verifier.outcome, VerifierOutcome::TimedOut);
        assert!(!report.cases[0].passed);
    }
}
