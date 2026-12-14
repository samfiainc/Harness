use std::{
    path::{Path, PathBuf},
    process::ExitStatus,
    time::Instant,
};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use tokio::{
    fs::{self, File},
    io::{AsyncRead, AsyncReadExt, AsyncWriteExt},
    process::Child,
};

use crate::{
    Attempt, AttemptPhase, CommandPlan, EvalError, artifact::ATTEMPT_SCHEMA_VERSION, fs::write_json,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VerifierOutcome {
    Passed,
    Failed,
    TimedOut,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CapturedOutput {
    pub text: String,
    pub retained_bytes: usize,
    pub total_bytes: u64,
    pub truncated: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VerifierResult {
    pub schema_version: u32,
    pub attempt_id: String,
    pub task_id: String,
    pub outcome: VerifierOutcome,
    pub exit_code: Option<i32>,
    pub signal: Option<i32>,
    pub started_at: DateTime<Utc>,
    pub duration_ms: u64,
    pub stdout: CapturedOutput,
    pub stderr: CapturedOutput,
}

impl VerifierResult {
    #[must_use]
    pub fn passed(&self) -> bool {
        self.outcome == VerifierOutcome::Passed
    }
}

impl Attempt {
    /// Create a verifier plan confined to this attempt's workspace and the task's test timeout.
    #[must_use]
    pub fn verifier_plan(&self, program: impl Into<String>) -> CommandPlan {
        CommandPlan::new(program, self.workspace(), self.task().manifest.verifier_timeout())
    }

    /// Execute a verifier and atomically persist its result before marking the attempt verified.
    /// Nonzero exits and timeouts are outcomes, not adapter errors.
    pub async fn run_verifier(&mut self, plan: &CommandPlan) -> Result<VerifierResult, EvalError> {
        self.require_phase(
            &[AttemptPhase::AgentFinished, AttemptPhase::VerifierRunning],
            "run verifier",
        )?;
        plan.validate()?;
        fs::create_dir_all(self.verifier_directory())
            .await
            .map_err(|error| EvalError::io(self.verifier_directory(), error))?;
        write_json(&self.command_path(), plan).await?;
        self.set_phase(AttemptPhase::VerifierRunning).await?;
        let stdout_path = self.verifier_directory().join("stdout.log");
        let stderr_path = self.verifier_directory().join("stderr.log");
        let execution = execute(plan, &stdout_path, &stderr_path).await?;
        let result = VerifierResult {
            schema_version: ATTEMPT_SCHEMA_VERSION,
            attempt_id: self.record.attempt_id.clone(),
            task_id: self.record.task_id.clone(),
            outcome: execution.outcome,
            exit_code: execution.exit_code,
            signal: execution.signal,
            started_at: execution.started_at,
            duration_ms: execution.duration_ms,
            stdout: execution.stdout.into_output(),
            stderr: execution.stderr.into_output(),
        };
        write_json(&self.result_path(), &result).await?;
        self.set_phase(AttemptPhase::VerifierFinished).await?;
        Ok(result)
    }
}

struct Execution {
    outcome: VerifierOutcome,
    exit_code: Option<i32>,
    signal: Option<i32>,
    started_at: DateTime<Utc>,
    duration_ms: u64,
    stdout: RawCapture,
    stderr: RawCapture,
}

struct RawCapture {
    bytes: Vec<u8>,
    total_bytes: u64,
    truncated: bool,
}

impl RawCapture {
    fn into_output(self) -> CapturedOutput {
        CapturedOutput {
            retained_bytes: self.bytes.len(),
            text: String::from_utf8_lossy(&self.bytes).into_owned(),
            total_bytes: self.total_bytes,
            truncated: self.truncated,
        }
    }
}

async fn execute(
    plan: &CommandPlan,
    stdout_path: &Path,
    stderr_path: &Path,
) -> Result<Execution, EvalError> {
    let stdout_file =
        File::create(stdout_path).await.map_err(|error| EvalError::io(stdout_path, error))?;
    let stderr_file =
        File::create(stderr_path).await.map_err(|error| EvalError::io(stderr_path, error))?;
    let started_at = Utc::now();
    let started = Instant::now();
    let mut child =
        plan.to_command()?.spawn().map_err(|error| EvalError::io(&plan.program, error))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| EvalError::OutputTask("stdout pipe was not created".into()))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| EvalError::OutputTask("stderr pipe was not created".into()))?;
    let stdout_task = tokio::spawn(capture(
        stdout,
        stdout_file,
        stdout_path.to_path_buf(),
        plan.max_output_bytes_per_stream,
    ));
    let stderr_task = tokio::spawn(capture(
        stderr,
        stderr_file,
        stderr_path.to_path_buf(),
        plan.max_output_bytes_per_stream,
    ));

    let (status, timed_out) = match tokio::time::timeout(plan.timeout(), child.wait()).await {
        Ok(status) => (status.map_err(|error| EvalError::io(&plan.program, error))?, false),
        Err(_) => {
            terminate(&mut child).await?;
            let status = child.wait().await.map_err(|error| EvalError::io(&plan.program, error))?;
            (status, true)
        }
    };
    let stdout = stdout_task.await.map_err(|error| EvalError::OutputTask(error.to_string()))??;
    let stderr = stderr_task.await.map_err(|error| EvalError::OutputTask(error.to_string()))??;
    let outcome = if timed_out {
        VerifierOutcome::TimedOut
    } else if status.success() {
        VerifierOutcome::Passed
    } else {
        VerifierOutcome::Failed
    };
    Ok(Execution {
        outcome,
        exit_code: status.code(),
        signal: exit_signal(&status),
        started_at,
        duration_ms: started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64,
        stdout,
        stderr,
    })
}

async fn capture<R>(
    mut reader: R,
    mut file: File,
    path: PathBuf,
    limit: usize,
) -> Result<RawCapture, EvalError>
where
    R: AsyncRead + Unpin,
{
    let mut retained = Vec::with_capacity(limit.min(8192));
    let mut total_bytes = 0_u64;
    let mut truncated = false;
    let mut buffer = [0_u8; 8192];
    loop {
        let read = reader.read(&mut buffer).await.map_err(|error| EvalError::io(&path, error))?;
        if read == 0 {
            break;
        }
        total_bytes = total_bytes.saturating_add(read as u64);
        let remaining = limit.saturating_sub(retained.len());
        let retained_now = read.min(remaining);
        if retained_now > 0 {
            file.write_all(&buffer[..retained_now])
                .await
                .map_err(|error| EvalError::io(&path, error))?;
            retained.extend_from_slice(&buffer[..retained_now]);
        }
        truncated |= read > remaining;
    }
    file.sync_all().await.map_err(|error| EvalError::io(&path, error))?;
    Ok(RawCapture { bytes: retained, total_bytes, truncated })
}

#[cfg(unix)]
async fn terminate(child: &mut Child) -> Result<(), EvalError> {
    if let Some(pid) = child.id() {
        // The command was started with process_group(0), so the negative pid addresses only its
        // private group. The signal is sent with kill(1) because the crate forbids unsafe code.
        // A group that has already exited makes kill fail, which is not an error here.
        tokio::process::Command::new("kill")
            .args(["-KILL", "--", &format!("-{pid}")])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .await
            .map_err(|error| EvalError::io("kill", error))?;
    }
    let _ = child.kill().await;
    Ok(())
}

#[cfg(not(unix))]
async fn terminate(child: &mut Child) -> Result<(), EvalError> {
    child.kill().await.map_err(|error| EvalError::io("verifier process", error))
}

#[cfg(unix)]
fn exit_signal(status: &ExitStatus) -> Option<i32> {
    use std::os::unix::process::ExitStatusExt;
    status.signal()
}

#[cfg(not(unix))]
fn exit_signal(_status: &ExitStatus) -> Option<i32> {
    None
}
