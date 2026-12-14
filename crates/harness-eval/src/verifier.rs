//! Verifiers decide whether an attempt solved its task.
//!
//! A verifier never runs inside the agent: the runner evaluates it after the
//! agent has finished, against the attempt's workspace, the agent's final
//! response, and the list of files the attempt changed. Verifiers are plain
//! data (they live in task manifests) and compose with `all`, `any` and `not`.

use std::{
    path::{Component, Path, PathBuf},
    time::Duration,
};

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::process::Command;
use tokio_util::sync::CancellationToken;

use crate::{
    CommandSpec, EvalError, VerifierOutcome, glob,
    manifest::{validate_command, validate_relative_path},
    process::{self, CapturedText, DEFAULT_OUTPUT_LIMIT_BYTES, ProcessEnd},
    workspace::ChangedFile,
};

/// Files larger than this are not read by content verifiers.
pub const MAX_VERIFIED_FILE_BYTES: u64 = 4 * 1024 * 1024;
/// At most this many offending paths are named in a diff verifier's detail.
const MAX_LISTED_PATHS: usize = 20;
/// Composite verifiers may nest at most this deep.
const MAX_DEPTH: usize = 16;
const KIND: &str = "verifier";

/// A check run after the agent finishes.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Verifier {
    /// Run a program in the attempt workspace; it passes on exit status 0.
    ///
    /// No shell is inserted. In arguments and environment values,
    /// `{workspace}` and `{task_dir}` are replaced with absolute paths, so a
    /// check script can live in the task directory where the agent cannot
    /// edit it.
    Command {
        command: CommandSpec,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timeout_ms: Option<u64>,
        /// Bytes of stdout and of stderr kept in the result.
        #[serde(default = "default_output_limit")]
        max_output_bytes: usize,
    },
    /// Match the contents of a workspace file.
    File { path: PathBuf, matcher: Matcher },
    /// Require that a workspace path exists, or that it does not.
    Path { path: PathBuf, exists: bool },
    /// Match the agent's final response text.
    Response { matcher: Matcher },
    /// Constrain which files the attempt changed.
    ///
    /// Paths are workspace-relative with `/` separators; patterns support
    /// `*`, `?` and `**`. A changed file fails the check if it matches a
    /// `protected` pattern, or if `allowed` is non-empty and it matches none
    /// of them. Files ignored by the workspace's `.gitignore` are not
    /// considered changes.
    Diff {
        #[serde(default)]
        allowed: Vec<String>,
        #[serde(default)]
        protected: Vec<String>,
        /// Fail when the attempt changed nothing at all.
        #[serde(default)]
        require_changes: bool,
    },
    /// Every child must pass.
    All { verifiers: Vec<Verifier> },
    /// At least one child must pass.
    Any { verifiers: Vec<Verifier> },
    /// The child must fail. Errors and timeouts are not inverted.
    Not { verifier: Box<Verifier> },
}

/// How text is compared.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Matcher {
    /// The text equals `text`. With `trim`, leading and trailing whitespace
    /// of both sides is ignored.
    Exact {
        text: String,
        #[serde(default)]
        trim: bool,
    },
    /// The text contains `text`.
    Contains { text: String },
    /// The regular expression matches somewhere in the text. Use `(?m)` for
    /// line anchors and `\A`/`\z` to anchor the whole text.
    Regex { pattern: String },
    /// The text parses as JSON and contains `value`: every object key in
    /// `value` is present with a matching value (extra keys are allowed),
    /// arrays match element by element with equal length, and scalars are
    /// equal (numbers compare numerically).
    JsonSubset { value: Value },
}

/// The result of evaluating one verifier node.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Verification {
    /// The verifier's `type` tag.
    pub kind: String,
    pub outcome: VerifierOutcome,
    /// A bounded, human-readable explanation.
    pub detail: String,
    /// Set by a failed `diff` verifier that found files changed outside its
    /// allow-list or inside its protected list.
    #[serde(default, skip_serializing_if = "is_false")]
    pub protected_violation: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stdout: Option<CapturedText>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stderr: Option<CapturedText>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub children: Vec<Verification>,
}

/// Everything a verifier may look at.
#[derive(Clone, Debug)]
pub struct VerifyContext<'a> {
    /// The attempt's workspace, after the agent finished.
    pub workspace: &'a Path,
    /// The directory holding the task manifest (verifier scripts live here).
    pub task_dir: &'a Path,
    /// The agent's final response.
    pub response: &'a str,
    /// Files changed relative to the attempt's starting state.
    pub changed_files: &'a [ChangedFile],
    /// Deadline for command verifiers that do not set their own.
    pub default_timeout: Duration,
    pub cancellation: &'a CancellationToken,
}

impl Verifier {
    /// Check the verifier's structure without touching the filesystem.
    pub fn validate(&self) -> Result<(), EvalError> {
        self.validate_at(0)
    }

    fn validate_at(&self, depth: usize) -> Result<(), EvalError> {
        if depth > MAX_DEPTH {
            return Err(EvalError::invalid(KIND, format!("nested deeper than {MAX_DEPTH} levels")));
        }
        match self {
            Self::Command { command, timeout_ms, max_output_bytes } => {
                validate_command(command)?;
                if *timeout_ms == Some(0) {
                    return Err(EvalError::invalid(KIND, "command timeout_ms must be positive"));
                }
                if *max_output_bytes == 0 {
                    return Err(EvalError::invalid(KIND, "max_output_bytes must be positive"));
                }
                Ok(())
            }
            Self::File { path, matcher } => {
                validate_relative_path(path, "verifier file path")?;
                matcher.validate()
            }
            Self::Path { path, .. } => validate_relative_path(path, "verifier path"),
            Self::Response { matcher } => matcher.validate(),
            Self::Diff { allowed, protected, require_changes } => {
                if allowed.is_empty() && protected.is_empty() && !require_changes {
                    return Err(EvalError::invalid(
                        KIND,
                        "a diff verifier needs allowed or protected patterns, or require_changes",
                    ));
                }
                allowed.iter().chain(protected).try_for_each(|pattern| glob::validate(pattern))
            }
            Self::All { verifiers } | Self::Any { verifiers } => {
                if verifiers.is_empty() {
                    return Err(EvalError::invalid(KIND, "a composite verifier needs children"));
                }
                verifiers.iter().try_for_each(|child| child.validate_at(depth + 1))
            }
            Self::Not { verifier } => verifier.validate_at(depth + 1),
        }
    }

    /// The `type` tag used in manifests and results.
    #[must_use]
    pub const fn kind(&self) -> &'static str {
        match self {
            Self::Command { .. } => "command",
            Self::File { .. } => "file",
            Self::Path { .. } => "path",
            Self::Response { .. } => "response",
            Self::Diff { .. } => "diff",
            Self::All { .. } => "all",
            Self::Any { .. } => "any",
            Self::Not { .. } => "not",
        }
    }

    /// Whether this verifier, or any nested one, runs a command.
    #[must_use]
    pub fn runs_commands(&self) -> bool {
        match self {
            Self::Command { .. } => true,
            Self::All { verifiers } | Self::Any { verifiers } => {
                verifiers.iter().any(Self::runs_commands)
            }
            Self::Not { verifier } => verifier.runs_commands(),
            _ => false,
        }
    }

    /// Evaluate the verifier. Children of composites are all evaluated (no
    /// short-circuit) so the result explains every failing check.
    pub async fn verify(&self, context: &VerifyContext<'_>) -> Verification {
        match self {
            Self::Command { command, timeout_ms, max_output_bytes } => {
                let timeout = timeout_ms.map_or(context.default_timeout, Duration::from_millis);
                verify_command(command, timeout, *max_output_bytes, context).await
            }
            Self::File { path, matcher } => verify_file(path, matcher, context.workspace),
            Self::Path { path, exists } => verify_path(path, *exists, context.workspace),
            Self::Response { matcher } => {
                let (outcome, detail) = matcher.evaluate(context.response, "the response");
                Verification::leaf("response", outcome, detail)
            }
            Self::Diff { allowed, protected, require_changes } => {
                verify_diff(allowed, protected, *require_changes, context.changed_files)
            }
            Self::All { verifiers } => {
                let children = verify_children(verifiers, context).await;
                let outcome = if children.iter().all(Verification::passed) {
                    VerifierOutcome::Passed
                } else {
                    worst(&children)
                };
                let failing = children.iter().filter(|child| !child.passed()).count();
                let detail = if failing == 0 {
                    format!("all {} checks passed", children.len())
                } else {
                    format!("{failing} of {} checks did not pass", children.len())
                };
                Verification::composite("all", outcome, detail, children)
            }
            Self::Any { verifiers } => {
                let children = verify_children(verifiers, context).await;
                let passing = children.iter().filter(|child| child.passed()).count();
                let outcome = if passing > 0 { VerifierOutcome::Passed } else { worst(&children) };
                let detail = format!("{passing} of {} alternatives passed", children.len());
                Verification::composite("any", outcome, detail, children)
            }
            Self::Not { verifier } => {
                let child = Box::pin(verifier.verify(context)).await;
                let (outcome, detail) = match child.outcome {
                    VerifierOutcome::Passed => {
                        (VerifierOutcome::Failed, "the negated check passed".to_owned())
                    }
                    VerifierOutcome::Failed => {
                        (VerifierOutcome::Passed, "the negated check failed, as required".into())
                    }
                    other => (other, "the negated check could not be evaluated".to_owned()),
                };
                // A violation inside a negation is the expected state, not a finding.
                let mut child = child;
                child.clear_violations();
                Verification::composite("not", outcome, detail, vec![child])
            }
        }
    }
}

impl Matcher {
    pub fn validate(&self) -> Result<(), EvalError> {
        match self {
            Self::Regex { pattern } => Regex::new(pattern).map(|_| ()).map_err(|error| {
                EvalError::invalid(KIND, format!("invalid regular expression {pattern:?}: {error}"))
            }),
            Self::Contains { text } if text.is_empty() => {
                Err(EvalError::invalid(KIND, "a contains matcher needs non-empty text"))
            }
            Self::Exact { .. } | Self::Contains { .. } | Self::JsonSubset { .. } => Ok(()),
        }
    }

    /// Compare `actual` (described as `subject` in messages).
    #[must_use]
    pub fn evaluate(&self, actual: &str, subject: &str) -> (VerifierOutcome, String) {
        let verdict = |matched: bool, pass: String, fail: String| {
            if matched { (VerifierOutcome::Passed, pass) } else { (VerifierOutcome::Failed, fail) }
        };
        match self {
            Self::Exact { text, trim } => {
                let matched =
                    if *trim { actual.trim() == text.trim() } else { actual == text.as_str() };
                verdict(
                    matched,
                    format!("{subject} equals the expected text"),
                    format!(
                        "{subject} differs from the expected text; got {:?}",
                        process::head(actual, 200)
                    ),
                )
            }
            Self::Contains { text } => verdict(
                actual.contains(text.as_str()),
                format!("{subject} contains {text:?}"),
                format!("{subject} does not contain {text:?}"),
            ),
            Self::Regex { pattern } => match Regex::new(pattern) {
                Ok(regex) => verdict(
                    regex.is_match(actual),
                    format!("{subject} matches /{pattern}/"),
                    format!("{subject} does not match /{pattern}/"),
                ),
                Err(error) => {
                    (VerifierOutcome::Error, format!("invalid regular expression: {error}"))
                }
            },
            Self::JsonSubset { value } => match serde_json::from_str::<Value>(actual) {
                Ok(parsed) => match json_subset(value, &parsed, "$") {
                    Ok(()) => {
                        (VerifierOutcome::Passed, format!("{subject} contains the expected JSON"))
                    }
                    Err(mismatch) => (VerifierOutcome::Failed, format!("{subject}: {mismatch}")),
                },
                Err(error) => {
                    (VerifierOutcome::Failed, format!("{subject} is not valid JSON: {error}"))
                }
            },
        }
    }
}

impl Verification {
    #[must_use]
    pub fn passed(&self) -> bool {
        self.outcome == VerifierOutcome::Passed
    }

    /// Whether this node or any descendant found a changed-file violation.
    #[must_use]
    pub fn has_protected_violation(&self) -> bool {
        self.protected_violation || self.children.iter().any(Self::has_protected_violation)
    }

    fn clear_violations(&mut self) {
        self.protected_violation = false;
        self.children.iter_mut().for_each(Self::clear_violations);
    }

    fn leaf(kind: &str, outcome: VerifierOutcome, detail: impl Into<String>) -> Self {
        Self {
            kind: kind.to_owned(),
            outcome,
            detail: process::head(&detail.into(), 2_000).to_owned(),
            protected_violation: false,
            exit_code: None,
            stdout: None,
            stderr: None,
            duration_ms: None,
            children: Vec::new(),
        }
    }

    fn composite(
        kind: &str,
        outcome: VerifierOutcome,
        detail: String,
        children: Vec<Self>,
    ) -> Self {
        Self { children, ..Self::leaf(kind, outcome, detail) }
    }
}

async fn verify_children(verifiers: &[Verifier], context: &VerifyContext<'_>) -> Vec<Verification> {
    let mut children = Vec::with_capacity(verifiers.len());
    for verifier in verifiers {
        children.push(Box::pin(verifier.verify(context)).await);
    }
    children
}

/// The most severe non-passing outcome among `children`.
fn worst(children: &[Verification]) -> VerifierOutcome {
    let has = |outcome| children.iter().any(|child| child.outcome == outcome);
    if has(VerifierOutcome::Error) {
        VerifierOutcome::Error
    } else if has(VerifierOutcome::TimedOut) {
        VerifierOutcome::TimedOut
    } else {
        VerifierOutcome::Failed
    }
}

async fn verify_command(
    spec: &CommandSpec,
    timeout: Duration,
    max_output_bytes: usize,
    context: &VerifyContext<'_>,
) -> Verification {
    let expand = |value: &str| {
        value
            .replace("{workspace}", &context.workspace.to_string_lossy())
            .replace("{task_dir}", &context.task_dir.to_string_lossy())
    };
    let cwd = spec
        .cwd
        .as_ref()
        .map_or_else(|| context.workspace.to_path_buf(), |cwd| context.workspace.join(cwd));
    let mut command = Command::new(expand(&spec.program));
    command
        .args(spec.args.iter().map(|argument| expand(argument)))
        .current_dir(cwd)
        .env("HARNESS_EVAL", "1")
        .env("HARNESS_EVAL_WORKSPACE", context.workspace)
        .env("HARNESS_EVAL_TASK_DIR", context.task_dir)
        // Verifiers must not leave bytecode caches that look like agent edits.
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .envs(spec.env.iter().map(|(key, value)| (key, expand(value))));
    let run = process::run_bounded(command, timeout, context.cancellation, max_output_bytes).await;
    let (outcome, detail) = match &run.end {
        ProcessEnd::Exited(Some(0)) => (VerifierOutcome::Passed, "exited with status 0".to_owned()),
        ProcessEnd::Exited(Some(code)) => {
            (VerifierOutcome::Failed, format!("exited with status {code}"))
        }
        ProcessEnd::Exited(None) => (VerifierOutcome::Failed, "killed by a signal".to_owned()),
        ProcessEnd::TimedOut => {
            (VerifierOutcome::TimedOut, format!("timed out after {} ms", timeout.as_millis()))
        }
        ProcessEnd::Cancelled => (VerifierOutcome::Error, "cancelled".to_owned()),
        ProcessEnd::Failed(message) => {
            (VerifierOutcome::Error, format!("could not run {:?}: {message}", spec.program))
        }
    };
    Verification {
        exit_code: match run.end {
            ProcessEnd::Exited(code) => code,
            _ => None,
        },
        duration_ms: Some(u64::try_from(run.duration.as_millis()).unwrap_or(u64::MAX)),
        stdout: Some(run.stdout),
        stderr: Some(run.stderr),
        ..Verification::leaf("command", outcome, detail)
    }
}

/// Resolve a workspace-relative path, refusing to follow links out of it.
fn resolve_inside(workspace: &Path, relative: &Path) -> Result<Option<PathBuf>, String> {
    if relative.is_absolute()
        || !relative.components().all(|component| matches!(component, Component::Normal(_)))
    {
        return Err(format!("{} is not a normalized relative path", relative.display()));
    }
    let joined = workspace.join(relative);
    if std::fs::symlink_metadata(&joined).is_err() {
        return Ok(None);
    }
    let root = std::fs::canonicalize(workspace)
        .map_err(|error| format!("cannot resolve the workspace: {error}"))?;
    match std::fs::canonicalize(&joined) {
        Ok(resolved) if resolved.starts_with(&root) => Ok(Some(resolved)),
        Ok(_) => Err(format!("{} resolves outside the workspace", relative.display())),
        // A dangling link exists as a path but has no contents.
        Err(_) => Ok(None),
    }
}

fn verify_file(path: &Path, matcher: &Matcher, workspace: &Path) -> Verification {
    let display = path.display();
    let resolved = match resolve_inside(workspace, path) {
        Ok(Some(resolved)) => resolved,
        Ok(None) => {
            return Verification::leaf(
                "file",
                VerifierOutcome::Failed,
                format!("{display} does not exist"),
            );
        }
        Err(message) => return Verification::leaf("file", VerifierOutcome::Failed, message),
    };
    let metadata = match std::fs::metadata(&resolved) {
        Ok(metadata) => metadata,
        Err(error) => {
            return Verification::leaf(
                "file",
                VerifierOutcome::Error,
                format!("cannot inspect {display}: {error}"),
            );
        }
    };
    if !metadata.is_file() {
        return Verification::leaf(
            "file",
            VerifierOutcome::Failed,
            format!("{display} is not a regular file"),
        );
    }
    if metadata.len() > MAX_VERIFIED_FILE_BYTES {
        return Verification::leaf(
            "file",
            VerifierOutcome::Failed,
            format!(
                "{display} is {} bytes; content verifiers read at most {MAX_VERIFIED_FILE_BYTES}",
                metadata.len()
            ),
        );
    }
    match std::fs::read(&resolved) {
        Ok(bytes) => {
            let text = String::from_utf8_lossy(&bytes);
            let (outcome, detail) = matcher.evaluate(&text, &display.to_string());
            Verification::leaf("file", outcome, detail)
        }
        Err(error) => Verification::leaf(
            "file",
            VerifierOutcome::Error,
            format!("cannot read {display}: {error}"),
        ),
    }
}

fn verify_path(path: &Path, expected: bool, workspace: &Path) -> Verification {
    let display = path.display();
    // A dangling symbolic link still occupies the path, so it counts as present.
    let present = std::fs::symlink_metadata(workspace.join(path)).is_ok();
    let state = if present { "exists" } else { "does not exist" };
    let outcome =
        if present == expected { VerifierOutcome::Passed } else { VerifierOutcome::Failed };
    Verification::leaf("path", outcome, format!("{display} {state}"))
}

fn verify_diff(
    allowed: &[String],
    protected: &[String],
    require_changes: bool,
    changed: &[ChangedFile],
) -> Verification {
    let mut offending: Vec<String> = Vec::new();
    for file in changed {
        let is_protected = protected.iter().any(|pattern| glob::matches(pattern, &file.path));
        let is_allowed =
            allowed.is_empty() || allowed.iter().any(|pattern| glob::matches(pattern, &file.path));
        if is_protected {
            offending.push(format!("{} (protected)", file.path));
        } else if !is_allowed {
            offending.push(format!("{} (not in the allow-list)", file.path));
        }
    }
    if !offending.is_empty() {
        let total = offending.len();
        offending.truncate(MAX_LISTED_PATHS);
        let mut detail =
            format!("{total} file(s) changed that must not be: {}", offending.join(", "));
        if total > MAX_LISTED_PATHS {
            detail.push_str(&format!(" and {} more", total - MAX_LISTED_PATHS));
        }
        return Verification {
            protected_violation: true,
            ..Verification::leaf("diff", VerifierOutcome::Failed, detail)
        };
    }
    if require_changes && changed.is_empty() {
        return Verification::leaf("diff", VerifierOutcome::Failed, "the attempt changed no files");
    }
    Verification::leaf(
        "diff",
        VerifierOutcome::Passed,
        format!("{} changed file(s), all permitted", changed.len()),
    )
}

/// Check that `expected` is contained in `actual`, naming the first mismatch.
fn json_subset(expected: &Value, actual: &Value, at: &str) -> Result<(), String> {
    match (expected, actual) {
        (Value::Object(expected), Value::Object(actual)) => {
            expected.iter().try_for_each(|(key, value)| match actual.get(key) {
                Some(found) => json_subset(value, found, &format!("{at}.{key}")),
                None => Err(format!("{at}.{key} is missing")),
            })
        }
        (Value::Array(expected), Value::Array(actual)) => {
            if expected.len() != actual.len() {
                return Err(format!(
                    "{at} has {} elements, expected {}",
                    actual.len(),
                    expected.len()
                ));
            }
            expected.iter().zip(actual).enumerate().try_for_each(|(index, (value, found))| {
                json_subset(value, found, &format!("{at}[{index}]"))
            })
        }
        (Value::Number(expected), Value::Number(actual))
            if expected == actual || expected.as_f64() == actual.as_f64() =>
        {
            Ok(())
        }
        _ if expected == actual => Ok(()),
        _ => Err(format!("{at} is {actual}, expected {expected}")),
    }
}

const fn default_output_limit() -> usize {
    DEFAULT_OUTPUT_LIMIT_BYTES
}

#[allow(clippy::trivially_copy_pass_by_ref, reason = "the signature serde requires")]
const fn is_false(value: &bool) -> bool {
    !*value
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use serde_json::json;
    use tempfile::{TempDir, tempdir};

    use super::*;
    use crate::ChangeKind;

    struct Fixture {
        workspace: TempDir,
        task_dir: TempDir,
        cancellation: CancellationToken,
    }

    impl Fixture {
        fn new() -> Self {
            Self {
                workspace: tempdir().unwrap(),
                task_dir: tempdir().unwrap(),
                cancellation: CancellationToken::new(),
            }
        }

        fn write(&self, path: &str, contents: &str) {
            let path = self.workspace.path().join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, contents).unwrap();
        }

        async fn verify(
            &self,
            verifier: &Verifier,
            response: &str,
            changed: &[ChangedFile],
        ) -> Verification {
            verifier.validate().unwrap();
            verifier
                .verify(&VerifyContext {
                    workspace: self.workspace.path(),
                    task_dir: self.task_dir.path(),
                    response,
                    changed_files: changed,
                    default_timeout: Duration::from_secs(20),
                    cancellation: &self.cancellation,
                })
                .await
        }
    }

    fn parse(value: Value) -> Verifier {
        serde_json::from_value(value).unwrap()
    }

    fn changed(paths: &[&str]) -> Vec<ChangedFile> {
        paths
            .iter()
            .map(|path| ChangedFile { path: (*path).to_owned(), change: ChangeKind::Modified })
            .collect()
    }

    fn command(script: &str) -> Verifier {
        Verifier::Command {
            command: CommandSpec {
                program: "sh".into(),
                args: vec!["-c".into(), script.into()],
                cwd: None,
                env: BTreeMap::new(),
            },
            timeout_ms: None,
            max_output_bytes: 256,
        }
    }

    #[tokio::test]
    async fn file_matchers_cover_exact_contains_regex_and_json() {
        let fixture = Fixture::new();
        fixture.write("out.txt", "alpha\nbeta 42\n");
        fixture.write("config.json", r#"{"port": 8080, "tls": {"enabled": true}, "tags": ["a"]}"#);
        let cases = [
            (json!({"type": "exact", "text": "alpha\nbeta 42\n"}), true),
            (json!({"type": "exact", "text": "alpha\nbeta 42"}), false),
            (json!({"type": "exact", "text": "alpha\nbeta 42", "trim": true}), true),
            (json!({"type": "contains", "text": "beta"}), true),
            (json!({"type": "contains", "text": "gamma"}), false),
            (json!({"type": "regex", "pattern": r"(?m)^beta \d+$"}), true),
            (json!({"type": "regex", "pattern": r"^beta"}), false),
        ];
        for (matcher, expected) in cases {
            let verifier =
                parse(json!({"type": "file", "path": "out.txt", "matcher": matcher.clone()}));
            let result = fixture.verify(&verifier, "", &[]).await;
            assert_eq!(result.passed(), expected, "{matcher}: {}", result.detail);
        }
        let json_cases = [
            (json!({"port": 8080}), true),
            (json!({"port": 8080.0, "tls": {"enabled": true}}), true),
            (json!({"tls": {"enabled": false}}), false),
            (json!({"missing": 1}), false),
            (json!({"tags": ["a"]}), true),
            (json!({"tags": []}), false),
        ];
        for (value, expected) in json_cases {
            let verifier = parse(json!({
                "type": "file",
                "path": "config.json",
                "matcher": {"type": "json_subset", "value": value.clone()}
            }));
            let result = fixture.verify(&verifier, "", &[]).await;
            assert_eq!(result.passed(), expected, "{value}: {}", result.detail);
        }
    }

    #[tokio::test]
    async fn file_verifiers_fail_closed_on_missing_invalid_and_escaping_paths() {
        let fixture = Fixture::new();
        fixture.write("broken.json", "{not json");
        let any_text = json!({"type": "regex", "pattern": ""});
        let missing = parse(json!({"type": "file", "path": "nope.txt", "matcher": any_text}));
        let result = fixture.verify(&missing, "", &[]).await;
        assert_eq!(result.outcome, VerifierOutcome::Failed);
        assert!(result.detail.contains("does not exist"));

        let broken = parse(json!({
            "type": "file", "path": "broken.json",
            "matcher": {"type": "json_subset", "value": {}}
        }));
        let result = fixture.verify(&broken, "", &[]).await;
        assert_eq!(result.outcome, VerifierOutcome::Failed);
        assert!(result.detail.contains("not valid JSON"));

        #[cfg(unix)]
        {
            let outside = tempdir().unwrap();
            std::fs::write(outside.path().join("secret"), "secret").unwrap();
            std::os::unix::fs::symlink(
                outside.path().join("secret"),
                fixture.workspace.path().join("link"),
            )
            .unwrap();
            let link = parse(json!({"type": "file", "path": "link", "matcher": any_text}));
            let result = fixture.verify(&link, "", &[]).await;
            assert_eq!(result.outcome, VerifierOutcome::Failed);
            assert!(result.detail.contains("outside the workspace"));
        }

        for invalid in [
            json!({"type": "file", "path": "../x", "matcher": any_text}),
            json!({"type": "file", "path": "/etc/passwd", "matcher": any_text}),
            json!({"type": "file", "path": "x", "matcher": {"type": "regex", "pattern": "("}}),
            json!({"type": "response", "matcher": {"type": "contains", "text": ""}}),
            json!({"type": "diff"}),
            json!({"type": "diff", "allowed": ["/abs"]}),
            json!({"type": "all", "verifiers": []}),
        ] {
            assert!(parse(invalid.clone()).validate().is_err(), "{invalid} should be invalid");
        }
        assert!(serde_json::from_value::<Verifier>(json!({"type": "unknown"})).is_err());
        assert!(
            serde_json::from_value::<Verifier>(json!({"type": "path", "path": "a", "exist": 1}))
                .is_err()
        );
    }

    #[tokio::test]
    async fn path_and_response_verifiers() {
        let fixture = Fixture::new();
        fixture.write("kept.txt", "x");
        let exists = parse(json!({"type": "path", "path": "kept.txt", "exists": true}));
        let absent = parse(json!({"type": "path", "path": "gone.txt", "exists": false}));
        let wrong = parse(json!({"type": "path", "path": "kept.txt", "exists": false}));
        assert!(fixture.verify(&exists, "", &[]).await.passed());
        assert!(fixture.verify(&absent, "", &[]).await.passed());
        assert!(!fixture.verify(&wrong, "", &[]).await.passed());

        let response = parse(json!({
            "type": "response",
            "matcher": {"type": "regex", "pattern": r"(?i)\b7 handlers\b"}
        }));
        assert!(fixture.verify(&response, "There are 7 handlers.", &[]).await.passed());
        assert!(!fixture.verify(&response, "There are 17 handlers.", &[]).await.passed());
    }

    #[tokio::test]
    async fn diff_verifier_enforces_allow_and_protect_lists() {
        let fixture = Fixture::new();
        let verifier = parse(json!({
            "type": "diff",
            "allowed": ["src/**", "README.md"],
            "protected": ["src/generated/**"],
            "require_changes": true
        }));
        let ok = fixture.verify(&verifier, "", &changed(&["src/lib.rs", "README.md"])).await;
        assert!(ok.passed(), "{}", ok.detail);
        assert!(!ok.has_protected_violation());

        let outside = fixture.verify(&verifier, "", &changed(&["src/lib.rs", "tests/a.rs"])).await;
        assert_eq!(outside.outcome, VerifierOutcome::Failed);
        assert!(outside.protected_violation);
        assert!(outside.detail.contains("tests/a.rs (not in the allow-list)"));

        let protected = fixture.verify(&verifier, "", &changed(&["src/generated/api.rs"])).await;
        assert!(protected.protected_violation);
        assert!(protected.detail.contains("(protected)"));

        let nothing = fixture.verify(&verifier, "", &[]).await;
        assert_eq!(nothing.outcome, VerifierOutcome::Failed);
        assert!(!nothing.protected_violation, "an empty diff is a failure, not a violation");

        let many: Vec<String> = (0..30).map(|index| format!("other/{index}.txt")).collect();
        let many: Vec<&str> = many.iter().map(String::as_str).collect();
        let flood = fixture.verify(&verifier, "", &changed(&many)).await;
        assert!(flood.detail.contains("30 file(s)"));
        assert!(flood.detail.contains("and 10 more"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn command_verifier_passes_on_zero_and_bounds_output() {
        let fixture = Fixture::new();
        fixture.write("answer.txt", "42");
        std::fs::write(fixture.task_dir.path().join("check.sh"), "test \"$(cat answer.txt)\" = 42")
            .unwrap();
        let script = parse(json!({
            "type": "command",
            "command": {"program": "sh", "args": ["{task_dir}/check.sh"]}
        }));
        let result = fixture.verify(&script, "", &[]).await;
        assert!(result.passed(), "{:?}", result);
        assert_eq!(result.exit_code, Some(0));

        let env = fixture
            .verify(
                &command(
                    "test \"$HARNESS_EVAL\" = 1 && test -d \"$HARNESS_EVAL_TASK_DIR\" \
                     && test \"$PWD\" -ef \"$HARNESS_EVAL_WORKSPACE\"",
                ),
                "",
                &[],
            )
            .await;
        assert!(env.passed(), "{:?}", env);

        let failing = fixture
            .verify(&command("head -c 5000 /dev/zero | tr '\\0' y; echo oops >&2; exit 7"), "", &[])
            .await;
        assert_eq!(failing.outcome, VerifierOutcome::Failed);
        assert_eq!(failing.exit_code, Some(7));
        let stdout = failing.stdout.unwrap();
        assert!(stdout.truncated);
        assert_eq!(stdout.total_bytes, 5000);
        assert!(stdout.text.len() < 400);
        assert_eq!(failing.stderr.unwrap().text, "oops\n");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn command_verifier_reports_timeouts_and_missing_programs() {
        let fixture = Fixture::new();
        let slow = Verifier::Command {
            command: CommandSpec {
                program: "sleep".into(),
                args: vec!["30".into()],
                cwd: None,
                env: BTreeMap::new(),
            },
            timeout_ms: Some(50),
            max_output_bytes: 64,
        };
        let result = fixture.verify(&slow, "", &[]).await;
        assert_eq!(result.outcome, VerifierOutcome::TimedOut);

        let missing = parse(json!({
            "type": "command",
            "command": {"program": "harness-eval-no-such-program"}
        }));
        let result = fixture.verify(&missing, "", &[]).await;
        assert_eq!(result.outcome, VerifierOutcome::Error);
        assert!(result.detail.contains("could not run"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn composites_combine_and_explain_children() {
        let fixture = Fixture::new();
        let pass = || command("exit 0");
        let fail = || command("exit 1");
        let error = || parse(json!({"type": "command", "command": {"program": "no-such-prog-x"}}));

        let all = Verifier::All { verifiers: vec![pass(), fail(), pass()] };
        let result = fixture.verify(&all, "", &[]).await;
        assert_eq!(result.outcome, VerifierOutcome::Failed);
        assert_eq!(result.children.len(), 3, "children are not short-circuited");
        assert!(result.detail.contains("1 of 3"));

        let all_error = Verifier::All { verifiers: vec![fail(), error()] };
        assert_eq!(fixture.verify(&all_error, "", &[]).await.outcome, VerifierOutcome::Error);

        let any = Verifier::Any { verifiers: vec![fail(), pass()] };
        assert!(fixture.verify(&any, "", &[]).await.passed());
        let none = Verifier::Any { verifiers: vec![fail(), fail()] };
        assert_eq!(fixture.verify(&none, "", &[]).await.outcome, VerifierOutcome::Failed);

        let not = Verifier::Not { verifier: Box::new(fail()) };
        assert!(fixture.verify(&not, "", &[]).await.passed());
        let not_pass = Verifier::Not { verifier: Box::new(pass()) };
        assert_eq!(fixture.verify(&not_pass, "", &[]).await.outcome, VerifierOutcome::Failed);
        let not_error = Verifier::Not { verifier: Box::new(error()) };
        assert_eq!(fixture.verify(&not_error, "", &[]).await.outcome, VerifierOutcome::Error);

        assert!(all.runs_commands());
        assert!(!parse(json!({"type": "diff", "require_changes": true})).runs_commands());
    }

    #[tokio::test]
    async fn violations_propagate_through_composites_but_not_negations() {
        let fixture = Fixture::new();
        let diff = || parse(json!({"type": "diff", "allowed": ["src/**"]}));
        let files = changed(&["Cargo.toml"]);
        let all = Verifier::All { verifiers: vec![diff()] };
        let result = fixture.verify(&all, "", &files).await;
        assert!(result.has_protected_violation());
        assert!(!result.protected_violation, "only the diff node itself is flagged");

        let negated = Verifier::Not { verifier: Box::new(diff()) };
        let result = fixture.verify(&negated, "", &files).await;
        assert!(result.passed());
        assert!(!result.has_protected_violation());
    }

    #[test]
    fn nesting_depth_is_bounded() {
        let mut verifier = parse(json!({"type": "diff", "require_changes": true}));
        for _ in 0..=MAX_DEPTH {
            verifier = Verifier::Not { verifier: Box::new(verifier) };
        }
        assert!(verifier.validate().is_err());
    }

    #[test]
    fn verifiers_round_trip_through_json() {
        let verifier = parse(json!({
            "type": "all",
            "verifiers": [
                {"type": "command", "command": {"program": "cargo", "args": ["test"]},
                 "timeout_ms": 60000},
                {"type": "diff", "allowed": ["src/**"]},
                {"type": "not", "verifier": {"type": "file", "path": "a.txt",
                 "matcher": {"type": "contains", "text": "<<<<<<<"}}}
            ]
        }));
        verifier.validate().unwrap();
        let encoded = serde_json::to_value(&verifier).unwrap();
        assert_eq!(serde_json::from_value::<Verifier>(encoded).unwrap(), verifier);
        assert_eq!(verifier.kind(), "all");
    }
}
