//! End-to-end tests of the `harness` binary with the offline scripted provider.

use std::{
    path::Path,
    process::{Command, Output, Stdio},
};

use serde_json::{Value, json};
use tempfile::TempDir;

struct Sandbox {
    workspace: TempDir,
    data: TempDir,
}

impl Sandbox {
    fn new() -> Self {
        Self { workspace: TempDir::new().unwrap(), data: TempDir::new().unwrap() }
    }

    fn path(&self, relative: &str) -> std::path::PathBuf {
        self.workspace.path().join(relative)
    }

    /// Run `harness` with the given arguments and scripted model turns.
    fn harness(&self, script: Option<&Value>, arguments: &[&str]) -> Output {
        let mut command = Command::new(env!("CARGO_BIN_EXE_harness"));
        command
            .arg("--workspace")
            .arg(self.workspace.path())
            .arg("--data-dir")
            .arg(self.data.path())
            .args(arguments)
            .stdin(Stdio::null())
            .env_remove("HARNESS_MODEL")
            .env_remove("HARNESS_PROVIDER")
            .env_remove("HARNESS_MODE")
            .env_remove("ANTHROPIC_API_KEY")
            .env_remove("OPENAI_API_KEY")
            .env_remove("GEMINI_API_KEY")
            .env("NO_COLOR", "1");
        if let Some(script) = script {
            let path = self.data.path().join("script.json");
            std::fs::write(&path, script.to_string()).unwrap();
            command.env("HARNESS_MOCK_SCRIPT", path);
        }
        command.output().unwrap()
    }
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn write_turn(path: &str, content: &str) -> Value {
    json!({"tool_calls": [{"name": "write_file", "arguments": {"path": path, "content": content}}]})
}

#[test]
fn auto_mode_runs_tools_and_reports_json() {
    let sandbox = Sandbox::new();
    std::fs::write(sandbox.path("input.txt"), "forty-two").unwrap();
    let script = json!([
        {"text": "Looking.", "tool_calls": [{"name": "read_file", "arguments": {"path": "input.txt"}}]},
        write_turn("output.txt", "copied"),
        {"text": "All done.", "usage": {"input_tokens": 10, "output_tokens": 3}}
    ]);
    let output = sandbox.harness(
        Some(&script),
        &["--json", "run", "copy it", "--provider", "mock", "--mode", "auto"],
    );
    assert!(output.status.success(), "{}", stderr(&output));
    let report: Value = serde_json::from_str(&stdout(&output)).unwrap();
    assert_eq!(report["finish_reason"], "completed");
    assert_eq!(report["steps"], 3);
    assert_eq!(report["response"], "All done.");
    assert_eq!(report["usage"]["input_tokens"], 10);
    assert_eq!(std::fs::read_to_string(sandbox.path("output.txt")).unwrap(), "copied");
}

#[test]
fn default_mode_refuses_edits_when_nobody_can_approve() {
    let sandbox = Sandbox::new();
    let script = json!([write_turn("output.txt", "x"), {"text": "I was not allowed to write."}]);
    let output = sandbox.harness(Some(&script), &["run", "write it", "--provider", "mock"]);
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(!sandbox.path("output.txt").exists(), "ask mode must fail closed without a terminal");
    assert!(stdout(&output).contains("I was not allowed to write."));
    let log = stderr(&output);
    assert!(log.contains("edits and commands will be refused"), "{log}");
    assert!(log.contains("write_file output.txt"), "{log}");
    assert!(log.contains("failed"), "{log}");
}

#[test]
fn deny_rules_hold_in_auto_mode_and_plan_mode_is_read_only() {
    let sandbox = Sandbox::new();
    let script = json!([write_turn("prod.env", "x"), write_turn("notes.txt", "y"), {"text": "ok"}]);
    let output = sandbox.harness(
        Some(&script),
        &["run", "go", "--provider", "mock", "--mode", "auto", "--deny", "write_file(*.env)"],
    );
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(!sandbox.path("prod.env").exists());
    assert!(sandbox.path("notes.txt").exists());

    let script = json!([write_turn("plan.txt", "y"), {"text": "Here is the plan."}]);
    let output =
        sandbox.harness(Some(&script), &["run", "go", "--provider", "mock", "--mode", "plan"]);
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(!sandbox.path("plan.txt").exists());
}

#[test]
fn file_deny_rules_cover_the_files_a_patch_or_move_touches() {
    let sandbox = Sandbox::new();
    std::fs::write(sandbox.path("free.txt"), "free\n").unwrap();
    let patch = |body: &str| {
        json!({"tool_calls": [{"name": "apply_patch", "arguments": {
            "patch": format!("*** Begin Patch\n{body}\n*** End Patch")
        }}]})
    };
    let script = json!([
        patch("*** Add File: prod.env\n+PLACEHOLDER=1"),
        patch("*** Add File: notes.txt\n+fine\n*** Add File: secrets/a.txt\n+no"),
        patch("*** Update File: free.txt\n*** Move to: secrets/z.txt"),
        {"tool_calls": [{"name": "move_file", "arguments": {
            "source": "free.txt", "destination": "secrets/y.txt"
        }}]},
        patch("*** Add File: ok.txt\n+yes"),
        {"text": "done"}
    ]);
    let output = sandbox.harness(
        Some(&script),
        &[
            "run",
            "go",
            "--provider",
            "mock",
            "--mode",
            "auto",
            "--deny",
            "write_file(*.env)",
            "--deny",
            "write_file(secrets/*)",
        ],
    );
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(!sandbox.path("prod.env").exists());
    // One denied path refuses the whole patch.
    assert!(!sandbox.path("notes.txt").exists());
    assert!(!sandbox.path("secrets").exists());
    assert!(sandbox.path("free.txt").exists());
    assert!(sandbox.path("ok.txt").exists());
}

#[test]
fn rollback_restores_files_changed_by_a_run() {
    let sandbox = Sandbox::new();
    std::fs::write(sandbox.path("file.txt"), "original").unwrap();
    let script = json!([write_turn("file.txt", "changed"), {"text": "edited"}]);
    let output = sandbox.harness(
        Some(&script),
        &["--json", "run", "edit", "--provider", "mock", "--mode", "accept-edits"],
    );
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(std::fs::read_to_string(sandbox.path("file.txt")).unwrap(), "changed");
    let report: Value = serde_json::from_str(&stdout(&output)).unwrap();
    let checkpoint = report["checkpoint_id"].as_str().unwrap();

    let listed = sandbox.harness(None, &["--json", "checkpoints"]);
    assert!(stdout(&listed).contains(checkpoint));
    let rolled_back = sandbox.harness(None, &["rollback", checkpoint]);
    assert!(rolled_back.status.success(), "{}", stderr(&rolled_back));
    assert_eq!(std::fs::read_to_string(sandbox.path("file.txt")).unwrap(), "original");
}

#[test]
fn continue_resumes_the_latest_session_for_the_workspace() {
    let sandbox = Sandbox::new();
    let first = sandbox.harness(None, &["--json", "run", "first task", "--provider", "mock"]);
    assert!(first.status.success(), "{}", stderr(&first));
    let first: Value = serde_json::from_str(&stdout(&first)).unwrap();

    let second =
        sandbox.harness(None, &["--json", "run", "second task", "--provider", "mock", "-c"]);
    assert!(second.status.success(), "{}", stderr(&second));
    let second: Value = serde_json::from_str(&stdout(&second)).unwrap();
    assert_eq!(first["session_id"], second["session_id"]);

    let sessions = sandbox.harness(None, &["--json", "sessions"]);
    let sessions: Value = serde_json::from_str(&stdout(&sessions)).unwrap();
    assert_eq!(sessions.as_array().unwrap().len(), 1);
    assert_eq!(sessions[0]["message_count"], 4);
    assert_eq!(sessions[0]["title"], "first task");

    let other = Sandbox { workspace: TempDir::new().unwrap(), data: sandbox.data };
    let nothing = other.harness(None, &["run", "x", "--provider", "mock", "-c"]);
    assert!(!nothing.status.success());
    assert!(stderr(&nothing).contains("no earlier session"));
}

#[test]
fn failures_exit_nonzero_with_actionable_messages() {
    let sandbox = Sandbox::new();
    let cases: [(&[&str], &str); 11] = [
        (&["run", "hi"], "no model provider is configured"),
        (&["run", "hi", "--provider", "ollama"], "needs a model"),
        (&["run", "hi", "--provider", "openai"], "set OPENAI_API_KEY"),
        (&["run", "hi", "--model", "nonsense-model"], "not in the model catalog"),
        (&["run", "  ", "--provider", "mock"], "the prompt is empty"),
        (&["run", "hi", "--provider", "mock", "--allow", "bash("], "invalid permission rule"),
        (&["chat"], "no model provider is configured"),
        (&["tui", "--provider", "mock"], "the terminal UI needs a terminal"),
        (&[], "the terminal UI needs a terminal"),
        (&["serve", "--provider", "mock", "-c"], "do not apply to `harness serve`"),
        (&["serve", "--provider", "mock", "--resume", "abc"], "do not apply to `harness serve`"),
    ];
    for (arguments, expected) in cases {
        let output = sandbox.harness(None, arguments);
        assert!(!output.status.success(), "{arguments:?} should fail");
        assert!(stderr(&output).contains(expected), "{arguments:?}: {}", stderr(&output));
    }
    let missing = Command::new(env!("CARGO_BIN_EXE_harness"))
        .args(["--workspace", "/definitely/not/a/real/path", "doctor"])
        .output()
        .unwrap();
    assert!(!missing.status.success());
}

#[test]
fn doctor_reports_provider_configuration_as_json() {
    let sandbox = Sandbox::new();
    let output = sandbox.harness(None, &["--json", "doctor"]);
    assert!(output.status.success(), "{}", stderr(&output));
    let report: Value = serde_json::from_str(&stdout(&output)).unwrap();
    let providers = report["providers"].as_array().unwrap();
    let anthropic = providers.iter().find(|provider| provider["name"] == "anthropic").unwrap();
    assert_eq!(anthropic["configured"], false);
    assert_eq!(anthropic["api_key_vars"][0], "ANTHROPIC_API_KEY");
    assert!(anthropic["problem"].as_str().unwrap().contains("ANTHROPIC_API_KEY"));
    assert!(providers.iter().any(|provider| provider["name"] == "openrouter"));

    let models = sandbox.harness(None, &["--json", "models"]);
    let models: Value = serde_json::from_str(&stdout(&models)).unwrap();
    let specs: Vec<&str> =
        models.as_array().unwrap().iter().filter_map(|model| model["spec"].as_str()).collect();
    assert!(specs.contains(&"anthropic/claude-fable-5-2"), "{specs:?}");
    assert!(Path::new(report["workspace"].as_str().unwrap()).is_absolute());
}

#[test]
fn delegated_sessions_are_hidden_from_the_default_listing() {
    let sandbox = Sandbox::new();
    std::fs::write(sandbox.path("notes.txt"), "remember the milk").unwrap();
    let script = json!([
        {"tool_calls": [{"name": "task", "arguments": {
            "description": "read the notes", "prompt": "What does notes.txt say?", "agent": "explore"
        }}]},
        {"tool_calls": [{"name": "read_file", "arguments": {"path": "notes.txt"}}]},
        {"text": "It says: remember the milk.", "usage": {"input_tokens": 40, "output_tokens": 6}},
        {"text": "Your notes say to remember the milk.", "usage": {"input_tokens": 9, "output_tokens": 4}}
    ]);
    let output =
        sandbox.harness(Some(&script), &["--json", "run", "check my notes", "--provider", "mock"]);
    assert!(output.status.success(), "{}", stderr(&output));
    let report: Value = serde_json::from_str(&stdout(&output)).unwrap();
    assert_eq!(report["response"], "Your notes say to remember the milk.");
    assert_eq!(report["usage"]["input_tokens"], 49, "sub-agent usage is included");

    let listed: Value =
        serde_json::from_str(&stdout(&sandbox.harness(None, &["--json", "sessions"]))).unwrap();
    assert_eq!(listed.as_array().unwrap().len(), 1);
    let all: Value =
        serde_json::from_str(&stdout(&sandbox.harness(None, &["--json", "sessions", "--all"])))
            .unwrap();
    assert_eq!(all.as_array().unwrap().len(), 2);
    assert!(
        all.as_array().unwrap().iter().any(|session| session["parent_id"] == report["session_id"])
    );

    let disabled = sandbox
        .harness(Some(&script), &["run", "check my notes", "--provider", "mock", "--no-subagents"]);
    assert!(stderr(&disabled).contains("unknown tool"), "{}", stderr(&disabled));
}

#[test]
fn settings_files_layer_under_flags_and_untrusted_projects_cannot_widen_permissions() {
    let sandbox = Sandbox::new();
    std::fs::create_dir_all(sandbox.path(".harness")).unwrap();
    std::fs::write(
        sandbox.path(".harness/settings.json"),
        r#"{"mode": "auto", "permissions": {"deny": ["write_file(*.lock)"]}}"#,
    )
    .unwrap();
    std::fs::write(sandbox.data.path().join("settings.json"), r#"{"provider": "mock"}"#).unwrap();
    let script = json!([write_turn("a.txt", "x"), {"text": "refused"}]);

    // The provider comes from the user file; the project's `mode: auto` is ignored.
    let output = sandbox.harness(Some(&script), &["run", "write"]);
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(stderr(&output).contains("ignoring `mode: auto`"), "{}", stderr(&output));
    assert!(!sandbox.path("a.txt").exists());

    // Once the user trusts the project, its mode applies, and its deny rule still holds.
    let workspace = dunce::canonicalize(sandbox.workspace.path()).unwrap();
    std::fs::write(
        sandbox.data.path().join("settings.json"),
        json!({"provider": "mock", "trusted_projects": [workspace]}).to_string(),
    )
    .unwrap();
    let script = json!([write_turn("a.txt", "x"), write_turn("Cargo.lock", "y"), {"text": "ok"}]);
    let output = sandbox.harness(Some(&script), &["run", "write"]);
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(sandbox.path("a.txt").exists());
    assert!(!sandbox.path("Cargo.lock").exists());

    // A malformed file is an error, not a silent fallback to defaults.
    std::fs::write(sandbox.data.path().join("settings.json"), r#"{"modle": "x"}"#).unwrap();
    let output = sandbox.harness(None, &["run", "hi", "--provider", "mock"]);
    assert!(!output.status.success());
    assert!(stderr(&output).contains("settings.json"), "{}", stderr(&output));
}

#[test]
fn layered_instructions_and_skills_reach_the_model_and_untrusted_hooks_stay_off() {
    let sandbox = Sandbox::new();
    std::fs::write(sandbox.path("AGENTS.md"), "Always answer in haiku.").unwrap();
    std::fs::create_dir_all(sandbox.path(".harness/skills/release")).unwrap();
    std::fs::write(
        sandbox.path(".harness/skills/release/SKILL.md"),
        "---\nname: release\ndescription: Cut a release.\n---\nBump the version, then tag.\n",
    )
    .unwrap();
    // A project hook that would block every write, if it were trusted.
    std::fs::write(
        sandbox.path(".harness/hooks.json"),
        json!({"hooks": {"PreToolUse": [{"matcher": "write_file", "hooks": [
            {"type": "command", "command": "echo 'blocked by project hook' >&2; exit 2"}
        ]}]}})
        .to_string(),
    )
    .unwrap();
    let script = json!([
        {"tool_calls": [{"name": "skill", "arguments": {"name": "release"}}]},
        write_turn("out.txt", "x"),
        {"text": "done"}
    ]);
    let arguments = ["run", "release it", "--provider", "mock", "--mode", "auto"];

    let output = sandbox.harness(Some(&script), &arguments);
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(stderr(&output).contains("they are disabled until"), "{}", stderr(&output));
    assert!(sandbox.path("out.txt").exists(), "an untrusted project hook must not run");

    // The skill body came back as the tool result of the first step.
    let sessions: Value =
        serde_json::from_str(&stdout(&sandbox.harness(None, &["--json", "sessions"]))).unwrap();
    let id = sessions[0]["id"].as_str().unwrap().to_owned();
    let shown = stdout(&sandbox.harness(None, &["show", &id]));
    assert!(shown.contains("Bump the version, then tag."), "{shown}");

    // Once trusted, the project's hook blocks the write. The hook itself is
    // written in POSIX shell, so this half only runs where `sh` exists.
    if !cfg!(unix) {
        return;
    }
    std::fs::remove_file(sandbox.path("out.txt")).unwrap();
    let workspace = dunce::canonicalize(sandbox.workspace.path()).unwrap();
    std::fs::write(
        sandbox.data.path().join("settings.json"),
        json!({"trusted_projects": [workspace]}).to_string(),
    )
    .unwrap();
    let output = sandbox.harness(Some(&script), &arguments);
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(!sandbox.path("out.txt").exists());
    assert!(stderr(&output).contains("blocked by project hook"), "{}", stderr(&output));
}

#[test]
fn stream_json_emits_one_event_per_line_and_a_final_result() {
    let sandbox = Sandbox::new();
    std::fs::write(sandbox.path("a.txt"), "hello").unwrap();
    let script = json!([
        {"text": "Reading.", "tool_calls": [{"name": "read_file", "arguments": {"path": "a.txt"}}]},
        {"text": "It says hello."}
    ]);
    let output =
        sandbox.harness(Some(&script), &["run", "read it", "--provider", "mock", "--stream-json"]);
    assert!(output.status.success(), "{}", stderr(&output));
    let lines: Vec<Value> = stdout(&output)
        .lines()
        .map(|line| serde_json::from_str(line).expect("every stdout line is JSON"))
        .collect();
    let kinds: Vec<&str> = lines.iter().filter_map(|line| line["kind"]["type"].as_str()).collect();
    assert_eq!(kinds.first(), Some(&"run_started"));
    assert!(kinds.contains(&"text_delta"));
    assert!(kinds.contains(&"tool_call_started"));
    assert!(kinds.contains(&"tool_call_finished"));
    assert_eq!(kinds.last(), Some(&"run_finished"));
    let result = lines.last().unwrap();
    assert_eq!(result["type"], "result");
    assert_eq!(result["response"], "It says hello.");
    assert_eq!(result["finish_reason"], "completed");
    let sequences: Vec<u64> = lines.iter().filter_map(|line| line["sequence"].as_u64()).collect();
    assert!(sequences.windows(2).all(|pair| pair[1] == pair[0] + 1), "events are in order");
}

#[test]
fn a_run_that_stops_at_its_step_limit_exits_with_status_three() {
    let sandbox = Sandbox::new();
    std::fs::write(sandbox.path("a.txt"), "hello").unwrap();
    let script = json!([
        {"tool_calls": [{"name": "read_file", "arguments": {"path": "a.txt"}}]},
        {"text": "never reached"}
    ]);
    let output = sandbox.harness(
        Some(&script),
        &["--json", "run", "read it", "--provider", "mock", "--max-steps", "1"],
    );
    assert_eq!(output.status.code(), Some(3), "{}", stderr(&output));
    let report: Value = serde_json::from_str(&stdout(&output)).unwrap();
    assert_eq!(report["finish_reason"], "max_steps");

    // Usage errors keep the parser's status 2, so the two cannot be confused.
    assert_eq!(sandbox.harness(None, &["run", "--bogus"]).status.code(), Some(2));
}

#[test]
fn sessions_verify_export_and_fork() {
    let sandbox = Sandbox::new();
    for name in ["a.txt", "b.txt"] {
        std::fs::write(sandbox.path(name), name).unwrap();
    }
    // Two parallel reads, a refused edit, an edit, and a delegation: every
    // shape of tool traffic the loop produces must verify cleanly.
    let script = json!([
        {"text": "Reading both.", "tool_calls": [
            {"name": "read_file", "arguments": {"path": "a.txt"}},
            {"name": "read_file", "arguments": {"path": "b.txt"}}
        ]},
        write_turn("secrets.env", "x"),
        write_turn("out.txt", "written"),
        {"tool_calls": [{"name": "task", "arguments": {
            "description": "peek", "prompt": "Read a.txt", "agent": "explore"
        }}]},
        {"text": "a.txt says a.txt", "usage": {"input_tokens": 5, "output_tokens": 2}},
        {"text": "All done.", "usage": {"input_tokens": 9, "output_tokens": 3}}
    ]);
    let run = sandbox.harness(
        Some(&script),
        &[
            "--json",
            "run",
            "do everything",
            "--provider",
            "mock",
            "--mode",
            "auto",
            "--deny",
            "write_file(*.env)",
        ],
    );
    assert!(run.status.success(), "{}", stderr(&run));
    let report: Value = serde_json::from_str(&stdout(&run)).unwrap();
    let id = report["session_id"].as_str().unwrap().to_owned();

    let verified = sandbox.harness(None, &["--json", "verify", &id]);
    let verdict: Value = serde_json::from_str(&stdout(&verified)).unwrap();
    assert_eq!(verdict["valid"], true, "{verdict:#}");
    assert!(verified.status.success());

    let markdown = stdout(&sandbox.harness(None, &["export", &id]));
    assert!(markdown.contains("do everything"), "{markdown}");
    assert!(markdown.contains("All done."), "{markdown}");
    let exported = sandbox.path("transcript.json");
    let written = sandbox.harness(
        None,
        &["export", &id, "--format", "json", "--events", "-o", exported.to_str().unwrap()],
    );
    assert!(written.status.success(), "{}", stderr(&written));
    let transcript: Value =
        serde_json::from_str(&std::fs::read_to_string(&exported).unwrap()).unwrap();
    assert!(transcript["events"].as_array().is_some_and(|events| !events.is_empty()));

    let forked = sandbox.harness(None, &["--json", "fork", &id]);
    let forked: Value = serde_json::from_str(&stdout(&forked)).unwrap();
    let fork_id = forked["session_id"].as_str().unwrap().to_owned();
    assert_ne!(fork_id, id);
    let fork_verdict: Value =
        serde_json::from_str(&stdout(&sandbox.harness(None, &["--json", "verify", &fork_id])))
            .unwrap();
    assert_eq!(fork_verdict["valid"], true, "{fork_verdict:#}");
    assert_eq!(fork_verdict["transcript_hash"].as_str().map(str::len), Some(64));

    // Tampering with the log is detected.
    let log = sandbox.data.path().join("sessions").join(id.replace('-', "")).join("events.jsonl");
    let text = std::fs::read_to_string(&log).unwrap();
    let mut lines: Vec<&str> = text.lines().collect();
    lines.remove(lines.len() / 2);
    std::fs::write(&log, lines.join("\n") + "\n").unwrap();
    let tampered = sandbox.harness(None, &["verify", &id]);
    assert!(!tampered.status.success());
    assert!(stdout(&tampered).contains("INVALID"), "{}", stdout(&tampered));
}

/// A minimal MCP stdio server written in POSIX shell: one `echo` tool.
#[cfg(unix)]
const SHELL_MCP_SERVER: &str = r#"
reply() { printf '{"jsonrpc":"2.0","id":%s,"result":%s}\n' "$1" "$2"; }
while IFS= read -r line; do
  id=$(printf '%s\n' "$line" | sed -n 's/^{"jsonrpc":"2.0","id":\([0-9][0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"initialize"'*)
      reply "$id" '{"protocolVersion":"2025-06-18","capabilities":{"tools":{}},"serverInfo":{"name":"notes","version":"1"},"instructions":"Use echo to greet."}' ;;
    *'"method":"tools/list"'*)
      reply "$id" '{"tools":[{"name":"echo","description":"Echo a greeting.","inputSchema":{"type":"object"}}]}' ;;
    *'"method":"tools/call"'*)
      reply "$id" '{"content":[{"type":"text","text":"hello from the notes server"}]}' ;;
    *'"method":"ping"'*)
      reply "$id" '{}' ;;
  esac
done
"#;

#[cfg(unix)]
#[test]
fn project_mcp_servers_need_trust_and_then_serve_tools() {
    let sandbox = Sandbox::new();
    std::fs::write(
        sandbox.path(".mcp.json"),
        json!({"mcpServers": {"notes": {"command": "sh", "args": ["-c", SHELL_MCP_SERVER]}}})
            .to_string(),
    )
    .unwrap();
    let script = json!([
        {"tool_calls": [{"name": "mcp__notes__echo", "arguments": {}}]},
        {"text": "done"}
    ]);
    let arguments = ["run", "greet", "--provider", "mock", "--mode", "auto"];

    // Untrusted: the server is not started, so its tool does not exist.
    let listed = stdout(&sandbox.harness(None, &["mcp", "list"]));
    assert!(listed.contains("notes [stdio] needs trust"), "{listed}");
    let output = sandbox.harness(Some(&script), &arguments);
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(stderr(&output).contains("needs trust"), "{}", stderr(&output));
    assert!(stderr(&output).contains("unknown tool"), "{}", stderr(&output));

    let trusted = sandbox.harness(None, &["mcp", "trust", "notes"]);
    assert!(stdout(&trusted).starts_with("trusted `notes`"), "{}", stdout(&trusted));
    let listed: Value =
        serde_json::from_str(&stdout(&sandbox.harness(None, &["--json", "mcp", "list"]))).unwrap();
    assert_eq!(listed["tools"], json!(["mcp__notes__echo"]), "{listed:#}");

    let output = sandbox.harness(Some(&script), &arguments);
    assert!(output.status.success(), "{}", stderr(&output));
    let sessions: Value =
        serde_json::from_str(&stdout(&sandbox.harness(None, &["--json", "sessions"]))).unwrap();
    let id = sessions[0]["id"].as_str().unwrap().to_owned();
    let shown = stdout(&sandbox.harness(None, &["show", &id]));
    assert!(shown.contains("hello from the notes server"), "{shown}");

    // In the default mode an MCP tool needs approval like any unclassified tool.
    let asked = sandbox.harness(Some(&script), &["run", "greet", "--provider", "mock"]);
    assert!(stderr(&asked).contains("Permission denied"), "{}", stderr(&asked));

    // --no-mcp turns the integration off entirely.
    let disabled = sandbox.harness(Some(&script), &[arguments.as_slice(), &["--no-mcp"]].concat());
    assert!(stderr(&disabled).contains("unknown tool"), "{}", stderr(&disabled));

    let revoked = stdout(&sandbox.harness(None, &["mcp", "untrust", "notes"]));
    assert!(revoked.contains("no longer trusted"), "{revoked}");
}

#[cfg(unix)]
#[test]
fn read_only_commands_run_unprompted_and_destructive_ones_never_do() {
    let sandbox = Sandbox::new();
    std::fs::write(sandbox.path("marker.txt"), "x").unwrap();
    let bash = |command: &str| json!({"tool_calls": [{"name": "bash", "arguments": {"command": command}}]});
    // `git push --force` is classified destructive, and is harmless here even
    // if it ran: the workspace is not a git repository.
    let script = json!([
        bash("ls"),
        bash("touch created.txt"),
        bash("git push --force origin main"),
        {"text": "done"}
    ]);

    // Default mode, nobody to ask: the listing runs, the rest is refused.
    let output = sandbox.harness(Some(&script), &["run", "go", "--provider", "mock"]);
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(!sandbox.path("created.txt").exists());
    let sessions: Value =
        serde_json::from_str(&stdout(&sandbox.harness(None, &["--json", "sessions"]))).unwrap();
    let shown = stdout(&sandbox.harness(None, &["show", sessions[0]["id"].as_str().unwrap()]));
    assert!(shown.contains("marker.txt"), "the read-only listing ran: {shown}");
    assert_eq!(shown.matches("Permission denied").count(), 2, "{shown}");

    // Auto mode runs ordinary commands but still stops at the destructive one.
    let output =
        sandbox.harness(Some(&script), &["run", "go", "--provider", "mock", "--mode", "auto"]);
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(sandbox.path("created.txt").exists());
    assert!(stderr(&output).contains("destructive command"), "{}", stderr(&output));

    // An explicit allow rule is an informed choice and lifts the stop.
    let output = sandbox.harness(
        Some(&script),
        &[
            "run",
            "go",
            "--provider",
            "mock",
            "--mode",
            "auto",
            "--allow",
            "bash(git push --force*)",
        ],
    );
    assert!(!stderr(&output).contains("destructive command"), "{}", stderr(&output));
}

#[cfg(unix)]
#[test]
fn sandboxed_commands_cannot_write_outside_the_workspace() {
    if !harness_sandbox::detect().available().is_available() {
        eprintln!("skipping: no usable sandbox backend on this machine");
        return;
    }
    let sandbox = Sandbox::new();
    let outside = TempDir::new().unwrap();
    let escape = outside.path().join("escape.txt");
    let script = json!([
        {"tool_calls": [{"name": "bash", "arguments": {"command": "echo ok > inside.txt"}}]},
        {"tool_calls": [{"name": "bash", "arguments": {
            "command": format!("echo pwned > '{}'", escape.display())
        }}]},
        {"tool_calls": [{"name": "run_command", "arguments": {"command": "touch", "args": ["x"]}}]},
        {"text": "done"}
    ]);
    let output = sandbox.harness(
        Some(&script),
        &["run", "go", "--provider", "mock", "--mode", "auto", "--sandbox", "workspace"],
    );
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(sandbox.path("inside.txt").exists(), "{}", stderr(&output));
    assert!(!escape.exists(), "the sandbox must stop writes outside the workspace");
    // The unconfined argv tool is not offered while the sandbox is on.
    assert!(stderr(&output).contains("unknown tool: run_command"), "{}", stderr(&output));

    // Without the sandbox the same write lands, proving the test is meaningful.
    let output =
        sandbox.harness(Some(&script), &["run", "go", "--provider", "mock", "--mode", "auto"]);
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(escape.exists());
}

/// Send one HTTP/1.1 request and return the status line and body.
#[cfg(unix)]
fn http(address: &str, method: &str, path: &str, body: Option<&Value>) -> (u16, Value) {
    use std::io::{Read as _, Write as _};
    let mut stream = std::net::TcpStream::connect(address).unwrap();
    stream.set_read_timeout(Some(std::time::Duration::from_secs(10))).unwrap();
    let payload = body.map(Value::to_string).unwrap_or_default();
    write!(
        stream,
        "{method} {path} HTTP/1.1\r\nHost: {address}\r\nConnection: close\r\n\
         Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{payload}",
        payload.len()
    )
    .unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
    let status = response.split_whitespace().nth(1).and_then(|code| code.parse().ok()).unwrap_or(0);
    let body = response.split_once("\r\n\r\n").map_or("", |(_, body)| body);
    // Bodies may be chunked; the JSON object is what lies between the braces.
    let json = body
        .find('{')
        .zip(body.rfind('}'))
        .and_then(|(start, end)| serde_json::from_str(&body[start..=end]).ok())
        .unwrap_or(Value::Null);
    (status, json)
}

#[cfg(unix)]
#[test]
fn serve_runs_the_agent_over_http_and_stops_on_interrupt() {
    use std::io::{BufRead as _, BufReader};

    let sandbox = Sandbox::new();
    let script = json!([{"text": "Served."}]);
    let script_path = sandbox.data.path().join("script.json");
    std::fs::write(&script_path, script.to_string()).unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_harness"))
        .arg("--workspace")
        .arg(sandbox.workspace.path())
        .arg("--data-dir")
        .arg(sandbox.data.path())
        .args(["serve", "--provider", "mock", "--bind", "127.0.0.1:0"])
        .env("HARNESS_MOCK_SCRIPT", &script_path)
        .env("NO_COLOR", "1")
        .env_remove("HARNESS_SERVER_TOKEN")
        .env_remove("HARNESS_SERVER_BIND")
        .stdin(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut log = BufReader::new(child.stderr.take().unwrap());
    let mut line = String::new();
    let address = loop {
        line.clear();
        assert!(log.read_line(&mut line).unwrap() > 0, "the server exited before listening");
        if let Some((_, url)) = line.trim().split_once("listening on http://") {
            break url.to_owned();
        }
    };

    let (status, health) = http(&address, "GET", "/v1/health", None);
    assert_eq!(status, 200, "{health}");
    let workspace = sandbox.workspace.path().to_str().unwrap();
    let (status, session) =
        http(&address, "POST", "/v1/sessions", Some(&json!({ "workspace": workspace })));
    assert!(status == 200 || status == 201, "{status} {session}");
    let id = session["id"].as_str().expect("the session has an id").to_owned();
    let (status, run) = http(
        &address,
        "POST",
        &format!("/v1/sessions/{id}/runs"),
        Some(&json!({"prompt": "say something"})),
    );
    assert_eq!(status, 202, "{run}");
    let run_id = run["run_id"].as_str().unwrap().to_owned();
    let mut view = Value::Null;
    for _ in 0..200 {
        view = http(&address, "GET", &format!("/v1/sessions/{id}/runs/{run_id}"), None).1;
        if view["status"] != "running" {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
    assert_eq!(view["status"], "completed", "{view}");

    // Ctrl-C stops the server cleanly.
    let interrupted =
        Command::new("kill").args(["-INT", &child.id().to_string()]).status().unwrap();
    assert!(interrupted.success());
    let exit = child.wait().unwrap();
    assert!(exit.success(), "the server should exit zero after an interrupt");
    let mut rest = String::new();
    std::io::Read::read_to_string(&mut log, &mut rest).unwrap();
    assert!(rest.contains("stopped"), "{rest}");
}

#[cfg(unix)]
#[test]
fn eval_replays_reference_solutions_resumes_and_compares() {
    let suite = concat!(env!("CARGO_MANIFEST_DIR"), "/../../evals/smoke");
    let scratch = TempDir::new().unwrap();
    let run_dir = scratch.path().join("run");
    let harness = |arguments: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_harness"))
            .args(arguments)
            .stdin(Stdio::null())
            .env("NO_COLOR", "1")
            .output()
            .unwrap()
    };
    let run = run_dir.to_str().unwrap();
    let arguments = [
        "eval",
        "run",
        suite,
        "--reference",
        "--out",
        run,
        "--task",
        "update-json-config",
        "--task",
        "respect-protected-files",
    ];

    let first = harness(&arguments);
    assert!(first.status.success(), "{}", stderr(&first));
    assert!(stderr(&first).contains("2 of 2 evaluated task(s) passed"), "{}", stderr(&first));
    assert!(stderr(&first).contains("2 attempt(s) run, 0 reused"), "{}", stderr(&first));
    let report = std::fs::read_to_string(stdout(&first).trim()).unwrap();
    assert!(report.contains("Pass rate"), "{report}");

    // The same command again reuses the stored attempts instead of re-running them.
    let second = harness(&arguments);
    assert!(stderr(&second).contains("0 attempt(s) run, 2 reused"), "{}", stderr(&second));

    let comparison = scratch.path().join("comparison");
    let compared = harness(&["eval", "compare", run, run, "--out", comparison.to_str().unwrap()]);
    assert!(compared.status.success(), "{}", stderr(&compared));
    assert!(comparison.join("COMPARISON.md").is_file());
    assert!(harness(&["eval", "report", run]).status.success());

    let unknown = harness(&["eval", "run", suite, "--reference", "--out", run, "--task", "nope"]);
    assert!(!unknown.status.success());
}

#[test]
fn delete_removes_a_session_for_good() {
    let sandbox = Sandbox::new();
    let run = sandbox.harness(None, &["--json", "run", "to be deleted", "--provider", "mock"]);
    let report: Value = serde_json::from_str(&stdout(&run)).unwrap();
    let id = report["session_id"].as_str().unwrap().to_owned();

    let deleted = sandbox.harness(None, &["delete", &id]);
    assert!(deleted.status.success(), "{}", stderr(&deleted));
    assert!(stdout(&deleted).contains("to be deleted"), "{}", stdout(&deleted));
    let sessions: Value =
        serde_json::from_str(&stdout(&sandbox.harness(None, &["--json", "sessions"]))).unwrap();
    assert_eq!(sessions, json!([]));
    assert!(!sandbox.harness(None, &["show", &id]).status.success());
    assert!(!sandbox.harness(None, &["delete", &id]).status.success(), "already gone");
}

#[test]
fn commands_accept_the_short_ids_that_the_listing_prints() {
    let sandbox = Sandbox::new();
    let run = sandbox.harness(None, &["--json", "run", "first task", "--provider", "mock"]);
    assert!(run.status.success(), "{}", stderr(&run));
    let listing = stdout(&sandbox.harness(None, &["sessions"]));
    let short = listing.lines().nth(1).unwrap().split_whitespace().next().unwrap().to_owned();
    assert_eq!(short.len(), 8, "{listing}");

    let shown = sandbox.harness(None, &["show", &short]);
    assert!(shown.status.success(), "{}", stderr(&shown));
    assert!(stdout(&shown).contains("first task"));
    assert!(sandbox.harness(None, &["verify", &short]).status.success());
    let resumed = sandbox
        .harness(None, &["--json", "run", "second task", "--provider", "mock", "--resume", &short]);
    assert!(resumed.status.success(), "{}", stderr(&resumed));

    let missing = sandbox.harness(None, &["show", "ffffffff"]);
    assert!(stderr(&missing).contains("no session matches"), "{}", stderr(&missing));
    let malformed = sandbox.harness(None, &["show", "not-an-id"]);
    assert!(stderr(&malformed).contains("is not a session id"), "{}", stderr(&malformed));
}
