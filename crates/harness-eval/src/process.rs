//! Bounded child-process execution shared by verifiers, workspace setup, and
//! the process-backed agent.
//!
//! Output is captured with a fixed memory ceiling (the head and the tail of
//! each stream are kept), every run has a deadline, and cancellation kills
//! the child's whole process group so a verifier's grandchildren cannot
//! outlive the attempt.

use std::{
    collections::VecDeque,
    process::Stdio,
    time::{Duration, Instant},
};

use serde::{Deserialize, Serialize};
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    process::{Child, Command},
};
use tokio_util::sync::CancellationToken;

/// Default per-stream capture limit for verifier and agent output.
pub const DEFAULT_OUTPUT_LIMIT_BYTES: usize = 16 * 1024;

/// A stream's output, bounded to a configured number of bytes.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CapturedText {
    /// The retained text. When truncated, the head and the tail are kept and
    /// a marker line states how many bytes were dropped between them.
    pub text: String,
    /// Bytes the process actually wrote to the stream.
    pub total_bytes: u64,
    pub truncated: bool,
}

/// How a bounded process run ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ProcessEnd {
    /// The process exited by itself; `None` means it was killed by a signal.
    Exited(Option<i32>),
    TimedOut,
    Cancelled,
    /// The program could not be started or waited for.
    Failed(String),
}

#[derive(Clone, Debug)]
pub(crate) struct ProcessRun {
    pub end: ProcessEnd,
    pub stdout: CapturedText,
    pub stderr: CapturedText,
    pub duration: Duration,
}

impl ProcessRun {
    pub(crate) fn succeeded(&self) -> bool {
        self.end == ProcessEnd::Exited(Some(0))
    }

    /// A one-line description of a failure, with the tail of stderr.
    pub(crate) fn failure_summary(&self) -> String {
        let reason = match &self.end {
            ProcessEnd::Exited(Some(code)) => format!("exited with status {code}"),
            ProcessEnd::Exited(None) => "was killed by a signal".to_owned(),
            ProcessEnd::TimedOut => "timed out".to_owned(),
            ProcessEnd::Cancelled => "was cancelled".to_owned(),
            ProcessEnd::Failed(message) => format!("could not run: {message}"),
        };
        let stderr = self.stderr.text.trim();
        if stderr.is_empty() { reason } else { format!("{reason}: {}", tail(stderr, 600)) }
    }
}

/// The last `limit` bytes of `text`, cut at a character boundary.
pub(crate) fn tail(text: &str, limit: usize) -> &str {
    if text.len() <= limit {
        return text;
    }
    let mut start = text.len() - limit;
    while !text.is_char_boundary(start) {
        start += 1;
    }
    &text[start..]
}

/// The first `limit` bytes of `text`, cut at a character boundary.
pub(crate) fn head(text: &str, limit: usize) -> &str {
    if text.len() <= limit {
        return text;
    }
    let mut end = limit;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// Run `command` to completion, a deadline, or cancellation.
///
/// The caller configures the program, arguments, directory and environment;
/// this function owns stdio, the process group and cleanup. It never returns
/// an error: every way a process can fail is a [`ProcessEnd`].
pub(crate) async fn run_bounded(
    mut command: Command,
    timeout: Duration,
    cancellation: &CancellationToken,
    output_limit: usize,
) -> ProcessRun {
    let started = Instant::now();
    command.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true);
    #[cfg(unix)]
    command.process_group(0);

    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            return ProcessRun {
                end: ProcessEnd::Failed(error.to_string()),
                stdout: CapturedText::default(),
                stderr: CapturedText::default(),
                duration: started.elapsed(),
            };
        }
    };
    // Read the pid now: it is unavailable once the child has been reaped.
    let pid = child.id();
    let stdout = tokio::spawn(capture(child.stdout.take(), output_limit));
    let stderr = tokio::spawn(capture(child.stderr.take(), output_limit));

    let end = tokio::select! {
        status = child.wait() => match status {
            Ok(status) => ProcessEnd::Exited(status.code()),
            Err(error) => ProcessEnd::Failed(error.to_string()),
        },
        () = tokio::time::sleep(timeout) => ProcessEnd::TimedOut,
        () = cancellation.cancelled() => ProcessEnd::Cancelled,
    };
    // Always sweep the group: a process that exited normally may have left
    // background children holding the output pipes open.
    terminate(&mut child, pid).await;

    // The readers finish once every writer is gone. A descendant that escaped
    // the process group could hold a pipe open, so do not wait forever.
    let stdout = join_capture(stdout).await;
    let stderr = join_capture(stderr).await;
    ProcessRun { end, stdout, stderr, duration: started.elapsed() }
}

async fn join_capture(handle: tokio::task::JoinHandle<CapturedText>) -> CapturedText {
    let abort = handle.abort_handle();
    match tokio::time::timeout(Duration::from_secs(2), handle).await {
        Ok(Ok(captured)) => captured,
        Ok(Err(_)) => CapturedText::default(),
        Err(_) => {
            abort.abort();
            CapturedText {
                text: "[output unavailable: a descendant process kept the stream open]".to_owned(),
                total_bytes: 0,
                truncated: true,
            }
        }
    }
}

/// Kill the child's process group, then the child itself, and reap it.
async fn terminate(child: &mut Child, pid: Option<u32>) {
    #[cfg(not(unix))]
    let _ = pid;
    #[cfg(unix)]
    if let Some(pid) = pid {
        // `process_group(0)` made the child a group leader, so the negative
        // pid addresses exactly its group. The crate forbids unsafe code, so
        // the signal is sent with kill(1) instead of libc.
        let _ = Command::new("kill")
            .args(["-KILL", "--", &format!("-{pid}")])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .await;
    }
    let _ = child.start_kill();
    let _ = child.wait().await;
}

async fn capture<R>(reader: Option<R>, limit: usize) -> CapturedText
where
    R: AsyncRead + Unpin,
{
    let Some(mut reader) = reader else {
        return CapturedText::default();
    };
    let head_limit = limit.div_ceil(2);
    let tail_limit = limit - head_limit;
    let mut head_bytes: Vec<u8> = Vec::with_capacity(head_limit.min(4096));
    let mut tail_bytes: VecDeque<u8> = VecDeque::new();
    let mut total: u64 = 0;
    let mut buffer = [0_u8; 8192];
    loop {
        let read = match reader.read(&mut buffer).await {
            Ok(0) | Err(_) => break,
            Ok(read) => read,
        };
        total += read as u64;
        let mut chunk = &buffer[..read];
        if head_bytes.len() < head_limit {
            let take = (head_limit - head_bytes.len()).min(chunk.len());
            head_bytes.extend_from_slice(&chunk[..take]);
            chunk = &chunk[take..];
        }
        if tail_limit > 0 {
            tail_bytes.extend(chunk.iter().copied());
            while tail_bytes.len() > tail_limit {
                tail_bytes.pop_front();
            }
        }
    }
    let retained = (head_bytes.len() + tail_bytes.len()) as u64;
    let truncated = total > retained;
    let mut text = String::from_utf8_lossy(&head_bytes).into_owned();
    if truncated {
        text.push_str(&format!("\n[... {} bytes omitted ...]\n", total - retained));
    }
    let tail_bytes: Vec<u8> = tail_bytes.into();
    text.push_str(&String::from_utf8_lossy(&tail_bytes));
    CapturedText { text, total_bytes: total, truncated }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn shell(script: &str) -> Command {
        let mut command = Command::new("sh");
        command.args(["-c", script]);
        command
    }

    #[tokio::test]
    async fn captures_both_streams_and_the_exit_status() {
        let run = run_bounded(
            shell("printf out; printf err >&2; exit 3"),
            Duration::from_secs(10),
            &CancellationToken::new(),
            1024,
        )
        .await;
        assert_eq!(run.end, ProcessEnd::Exited(Some(3)));
        assert_eq!(run.stdout.text, "out");
        assert_eq!(run.stderr.text, "err");
        assert!(!run.stdout.truncated);
        assert!(!run.succeeded());
        assert!(run.failure_summary().contains("status 3"));
        assert!(run.failure_summary().contains("err"));
    }

    #[tokio::test]
    async fn output_is_bounded_and_keeps_head_and_tail() {
        let run = run_bounded(
            shell("printf START; head -c 200000 /dev/zero | tr '\\0' x; printf END"),
            Duration::from_secs(20),
            &CancellationToken::new(),
            64,
        )
        .await;
        assert!(run.succeeded());
        assert!(run.stdout.truncated);
        assert_eq!(run.stdout.total_bytes, 200_008);
        assert!(run.stdout.text.starts_with("START"));
        assert!(run.stdout.text.ends_with("END"));
        assert!(run.stdout.text.contains("bytes omitted"));
        assert!(run.stdout.text.len() < 200);
    }

    #[tokio::test]
    async fn deadlines_kill_the_whole_process_group() {
        let directory = tempfile::tempdir().unwrap();
        let marker = directory.path().join("survivor");
        let script = format!("(sleep 1; touch '{}') & sleep 30", marker.display());
        let run = run_bounded(
            shell(&script),
            Duration::from_millis(100),
            &CancellationToken::new(),
            1024,
        )
        .await;
        assert_eq!(run.end, ProcessEnd::TimedOut);
        assert!(run.duration < Duration::from_secs(10));
        tokio::time::sleep(Duration::from_millis(1500)).await;
        assert!(!marker.exists(), "a background child outlived the deadline");
    }

    #[tokio::test]
    async fn cancellation_stops_the_process() {
        let cancellation = CancellationToken::new();
        let trigger = cancellation.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            trigger.cancel();
        });
        let run =
            run_bounded(shell("sleep 30"), Duration::from_secs(60), &cancellation, 1024).await;
        assert_eq!(run.end, ProcessEnd::Cancelled);
        assert!(run.duration < Duration::from_secs(10));
    }

    #[tokio::test]
    async fn missing_programs_are_reported_not_raised() {
        let run = run_bounded(
            Command::new("harness-eval-definitely-missing-program"),
            Duration::from_secs(1),
            &CancellationToken::new(),
            1024,
        )
        .await;
        assert!(matches!(run.end, ProcessEnd::Failed(_)));
        assert!(run.failure_summary().contains("could not run"));
    }

    #[test]
    fn head_and_tail_respect_character_boundaries() {
        let text = "aé€b";
        assert_eq!(tail(text, 2), "b");
        assert_eq!(head(text, 2), "a");
        assert_eq!(tail(text, 100), text);
        assert_eq!(head(text, 100), text);
    }
}
