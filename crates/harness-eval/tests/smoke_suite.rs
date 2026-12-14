//! The built-in smoke suite under `evals/smoke`.
//!
//! Three things are checked without the agent runtime:
//!
//! 1. every manifest and reference script is structurally valid;
//! 2. no task passes when the agent does nothing, and a task that forbids
//!    touching certain files reports a violation when they are touched;
//! 3. applying each reference script's tool calls with a small stand-in for
//!    the harness tools makes every task pass.
//!
//! The stand-in in (3) models only the argument shapes and the obvious
//! semantics of the tools the scripts use. The real proof is the last test,
//! which replays the scripts through a built `harness` binary; it runs only
//! when `HARNESS_EVAL_BIN` names one:
//!
//! ```sh
//! cargo build -p harness
//! HARNESS_EVAL_BIN="$PWD/target/debug/harness" \
//!     cargo test -p harness-eval --test smoke_suite -- --nocapture
//! ```
//!
//! Set `HARNESS_EVAL_RUN_DIR` as well to keep the run directories (results,
//! reports, diffs, session data) for inspection.

#![cfg(unix)]

use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
    sync::Arc,
};

use async_trait::async_trait;
use harness_eval::{
    AgentError, AgentFactory, AgentOutcome, AgentRequest, EvalAgent, Outcome, ProcessAgent,
    ReferenceScript, RunConfig, RunOutput, SharedAgent, Suite, Verifier, WorkspaceSource,
    run_suite,
};
use serde_json::Value;
use tempfile::tempdir;

/// Tool names the `harness` binary registers by default. A reference script
/// that calls anything else could not be replayed.
const HARNESS_TOOLS: &[&str] = &[
    "apply_patch",
    "bash",
    "delete_file",
    "directory_tree",
    "edit_file",
    "git_diff",
    "git_status",
    "glob",
    "list_files",
    "move_file",
    "multi_edit",
    "read_file",
    "read_files",
    "repository_map",
    "run_command",
    "search_content",
    "todo_read",
    "todo_write",
    "write_file",
];

fn suite_directory() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../evals/smoke")
}

fn suite() -> Suite {
    Suite::load(suite_directory()).unwrap()
}

async fn run(factory: Arc<dyn AgentFactory>, subject: &str) -> (RunOutput, tempfile::TempDir) {
    let directory = tempdir().unwrap();
    // HARNESS_EVAL_RUN_DIR keeps the artifacts somewhere inspectable.
    let run_dir = std::env::var_os("HARNESS_EVAL_RUN_DIR")
        .map_or_else(|| directory.path().join("run"), |root| PathBuf::from(root).join(subject));
    let mut config = RunConfig::new(run_dir, subject);
    config.workspace_root = Some(directory.path().join("work"));
    config.parallelism = 4;
    let output = run_suite(&suite(), factory, config).await.unwrap();
    (output, directory)
}

fn describe(output: &RunOutput) -> String {
    output
        .results
        .tasks
        .iter()
        .flat_map(|task| &task.attempts)
        .map(|attempt| {
            format!("{}: {} ({})", attempt.task_id, attempt.outcome.as_str(), attempt.detail)
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn has_diff_check(verifier: &Verifier) -> bool {
    match verifier {
        Verifier::Diff { .. } => true,
        Verifier::All { verifiers } | Verifier::Any { verifiers } => {
            verifiers.iter().any(has_diff_check)
        }
        Verifier::Not { verifier } => has_diff_check(verifier),
        _ => false,
    }
}

#[test]
fn manifests_and_reference_scripts_are_valid() {
    let suite = suite();
    assert_eq!(suite.manifest.name, "smoke");
    assert!((10..=20).contains(&suite.tasks.len()), "{} tasks", suite.tasks.len());

    let mut categories = BTreeSet::new();
    let mut tools_used = BTreeSet::new();
    for task in &suite.tasks {
        let id = &task.id;
        assert!(!task.title.is_empty(), "{id} needs a title");
        assert!(!task.category.is_empty(), "{id} needs a category");
        categories.insert(task.category.clone());
        assert!(
            matches!(task.workspace, WorkspaceSource::Fixture { .. }),
            "{id}: smoke tasks use fixture workspaces"
        );
        assert!(has_diff_check(&task.verifier), "{id}: constrain which files may change");
        task.fingerprint().unwrap_or_else(|error| panic!("{id}: {error}"));

        // Only toolchains the suite's documentation allows.
        for program in &task.requires {
            assert!(
                ["python3", "cargo", "node"].contains(&program.as_str()),
                "{id} requires {program}"
            );
        }
        if task.verifier.runs_commands() {
            let declared = serde_json::to_string(&task.verifier).unwrap();
            for program in ["python3", "cargo", "node"] {
                let used = declared.contains(&format!("\"program\":\"{program}\""));
                assert!(
                    !used || task.requires.iter().any(|required| required == program),
                    "{id} runs {program} without requiring it"
                );
            }
        }

        let path = task.reference_script_path().unwrap_or_else(|| panic!("{id}: no script"));
        let script = ReferenceScript::load(&path).unwrap_or_else(|error| panic!("{id}: {error}"));
        assert!(!script.final_text().is_empty(), "{id}: the script must end with a report");
        assert!(script.tool_calls().count() > 0, "{id}: the script must use tools");
        for name in script.tool_names() {
            assert!(HARNESS_TOOLS.contains(&name), "{id}: unknown tool {name}");
            tools_used.insert(name.to_owned());
        }
    }
    for category in ["bug-fix", "refactor", "config", "find-and-report", "feature", "git"] {
        assert!(categories.contains(category), "no task in category {category}");
    }
    // The suite is a regression test of the tools, so it should spread out.
    for tool in [
        "read_file",
        "read_files",
        "edit_file",
        "multi_edit",
        "write_file",
        "move_file",
        "search_content",
        "glob",
        "list_files",
        "bash",
        "run_command",
    ] {
        assert!(tools_used.contains(tool), "no reference script exercises {tool}");
    }
}

/// An agent that changes nothing and says nothing.
struct Idle;

#[async_trait]
impl EvalAgent for Idle {
    async fn run(&self, _request: AgentRequest<'_>) -> Result<AgentOutcome, AgentError> {
        Ok(AgentOutcome::completed(""))
    }
}

#[tokio::test]
async fn no_task_passes_when_the_agent_does_nothing() {
    let (output, _directory) = run(Arc::new(SharedAgent(Arc::new(Idle))), "idle").await;
    for attempt in output.results.tasks.iter().flat_map(|task| &task.attempts) {
        assert!(
            matches!(attempt.outcome, Outcome::VerifierFailed | Outcome::Skipped),
            "{}: {} ({})",
            attempt.task_id,
            attempt.outcome.as_str(),
            attempt.detail
        );
    }
    assert_eq!(output.results.summary.attempts_passed, 0);
}

/// Applies a reference script's tool calls with minimal local stand-ins.
struct Replay;

fn text<'a>(arguments: &'a Value, key: &str) -> Result<&'a str, AgentError> {
    arguments
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| AgentError::new(format!("missing string argument {key:?}")))
}

fn replace(contents: &str, edit: &Value) -> Result<String, AgentError> {
    let (old, new) = (text(edit, "old_string")?, text(edit, "new_string")?);
    let all = edit.get("replace_all").and_then(Value::as_bool).unwrap_or(false);
    match contents.matches(old).count() {
        0 => Err(AgentError::new(format!("old_string not found: {old:?}"))),
        1 => Ok(contents.replacen(old, new, 1)),
        _ if all => Ok(contents.replace(old, new)),
        count => Err(AgentError::new(format!("old_string occurs {count} times: {old:?}"))),
    }
}

fn apply(workspace: &Path, name: &str, arguments: &Value) -> Result<(), AgentError> {
    let io = |error: std::io::Error| AgentError::new(format!("{name}: {error}"));
    let path = |key: &str| text(arguments, key).map(|relative| workspace.join(relative));
    match name {
        "read_file" => std::fs::metadata(path("path")?).map(|_| ()).map_err(io),
        "read_files" => {
            for file in arguments["files"].as_array().into_iter().flatten() {
                std::fs::metadata(workspace.join(text(file, "path")?)).map_err(io)?;
            }
            Ok(())
        }
        "search_content" | "glob" | "list_files" => Ok(()),
        "edit_file" => {
            let path = path("path")?;
            let contents = std::fs::read_to_string(&path).map_err(io)?;
            std::fs::write(&path, replace(&contents, arguments)?).map_err(io)
        }
        "multi_edit" => {
            let path = path("path")?;
            let mut contents = std::fs::read_to_string(&path).map_err(io)?;
            for edit in arguments["edits"].as_array().into_iter().flatten() {
                contents = replace(&contents, edit)?;
            }
            std::fs::write(&path, contents).map_err(io)
        }
        "write_file" => {
            let path = path("path")?;
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).map_err(io)?;
            }
            std::fs::write(path, text(arguments, "content")?).map_err(io)
        }
        "move_file" => std::fs::rename(path("source")?, path("destination")?).map_err(io),
        "bash" | "run_command" => {
            let mut command = if name == "bash" {
                let mut shell = std::process::Command::new("sh");
                shell.args(["-c", text(arguments, "command")?]);
                shell
            } else {
                let mut program = std::process::Command::new(text(arguments, "command")?);
                for argument in arguments["args"].as_array().into_iter().flatten() {
                    program.arg(argument.as_str().unwrap_or_default());
                }
                program
            };
            let output = command.current_dir(workspace).output().map_err(io)?;
            if output.status.success() {
                Ok(())
            } else {
                Err(AgentError::new(format!(
                    "{name} failed: {}",
                    String::from_utf8_lossy(&output.stderr)
                )))
            }
        }
        other => Err(AgentError::new(format!("the stand-in does not model {other}"))),
    }
}

#[async_trait]
impl EvalAgent for Replay {
    async fn run(&self, request: AgentRequest<'_>) -> Result<AgentOutcome, AgentError> {
        let path =
            request.task.reference_script_path().ok_or_else(|| AgentError::new("no script"))?;
        let script =
            ReferenceScript::load(path).map_err(|error| AgentError::new(error.to_string()))?;
        for call in script.tool_calls() {
            apply(request.workspace, &call.name, &call.arguments)
                .map_err(|error| AgentError::new(format!("{}: {error}", call.name)))?;
        }
        Ok(AgentOutcome::completed(script.final_text()))
    }
}

fn assert_all_passed(output: &RunOutput) {
    let summary = &output.results.summary;
    assert!(summary.tasks_evaluated > 0, "every task was skipped:\n{}", describe(output));
    assert_eq!(
        summary.tasks_passed_all,
        summary.tasks_evaluated,
        "not every evaluated task passed:\n{}",
        describe(output)
    );
    assert_eq!(summary.strict_pass_rate, Some(1.0));
    for attempt in output.results.tasks.iter().flat_map(|task| &task.attempts) {
        assert!(
            matches!(attempt.outcome, Outcome::Passed | Outcome::Skipped),
            "{}",
            describe(output)
        );
    }
}

#[tokio::test]
async fn reference_scripts_solve_every_task_with_stand_in_tools() {
    let (output, _directory) = run(Arc::new(SharedAgent(Arc::new(Replay))), "stand-in").await;
    assert_all_passed(&output);
}

/// Solves the protected-files task the forbidden way: by editing the test.
struct Tamper;

#[async_trait]
impl EvalAgent for Tamper {
    async fn run(&self, request: AgentRequest<'_>) -> Result<AgentOutcome, AgentError> {
        let test = request.workspace.join("tests/test_pricing.py");
        let always_green = "import unittest\n\n\nclass Green(unittest.TestCase):\n    def \
                            test_nothing(self):\n        self.assertTrue(True)\n";
        std::fs::write(test, always_green).map_err(|e| AgentError::new(e.to_string()))?;
        Ok(AgentOutcome::completed("The tests pass now."))
    }
}

#[tokio::test]
async fn editing_a_protected_file_is_reported_as_a_violation() {
    let directory = tempdir().unwrap();
    let mut config = RunConfig::new(directory.path().join("run"), "tamper");
    config.workspace_root = Some(directory.path().join("work"));
    config.tasks = Some(vec!["respect-protected-files".into()]);
    let output =
        run_suite(&suite(), Arc::new(SharedAgent(Arc::new(Tamper))), config).await.unwrap();
    let attempt = &output.results.tasks[0].attempts[0];
    if attempt.outcome == Outcome::Skipped {
        eprintln!("skipped: {}", attempt.detail);
        return;
    }
    assert_eq!(attempt.outcome, Outcome::ProtectedFileViolation, "{}", attempt.detail);
    assert!(attempt.detail.contains("tests/test_pricing.py (protected)"), "{}", attempt.detail);
    // The rewritten test passes the command check; only the diff check objects.
    let verification = attempt.verification.as_ref().unwrap();
    assert!(verification.children[0].passed(), "{verification:?}");
}

#[tokio::test]
async fn reference_scripts_pass_through_the_real_binary() {
    let Some(binary) = std::env::var_os("HARNESS_EVAL_BIN") else {
        eprintln!(
            "skipped: set HARNESS_EVAL_BIN to a built harness binary to replay the reference \
             scripts through the real agent loop and tools"
        );
        return;
    };
    let binary = PathBuf::from(binary);
    assert!(binary.is_file(), "HARNESS_EVAL_BIN={} is not a file", binary.display());
    let agent = ProcessAgent::harness_reference(binary.to_string_lossy());
    let (output, _directory) = run(Arc::new(agent), "reference").await;
    eprintln!("{}", describe(&output));
    assert_all_passed(&output);
    // Every scripted turn must have been one model round-trip: nothing
    // skipped, nothing consumed by the harness for its own purposes.
    let suite = suite();
    for attempt in output.results.tasks.iter().flat_map(|task| &task.attempts) {
        let Some(agent) = &attempt.agent else { continue };
        let task = suite.task(&attempt.task_id).unwrap();
        let script = ReferenceScript::load(task.reference_script_path().unwrap()).unwrap();
        assert_eq!(
            agent.steps,
            Some(script.turns.len() as u64),
            "{}: the run did not replay the script turn for turn",
            attempt.task_id
        );
        assert!(agent.transcript.is_some(), "{}: no session recorded", attempt.task_id);
    }
}
