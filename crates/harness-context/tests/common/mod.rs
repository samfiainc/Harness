//! Deterministic transcript fixtures shared by unit tests, integration tests
//! and benchmarks (included by path, so not every item is used everywhere).

#![allow(dead_code)]

use harness_core::{Message, ToolCall, ToolCallId};
use serde_json::{Value, json};

/// Paths the generator reads and edits; a small pool forces repeated reads
/// and read-then-edit sequences.
pub const PATHS: [&str; 6] = [
    "src/main.rs",
    "src/lib.rs",
    "crates/core/src/message.rs",
    "docs/ARCHITECTURE.md",
    "tests/integration.rs",
    "Cargo.toml",
];

pub fn call(id: &str, name: &str, arguments: Value) -> ToolCall {
    ToolCall { id: ToolCallId::from(id), name: name.into(), arguments }
}

pub fn result(id: &str, name: &str, output: impl Into<String>, is_error: bool) -> Message {
    let mut message = Message::tool(ToolCallId::from(id), name, output);
    message.metadata = json!({"is_error": is_error, "duration_ms": 3, "truncated": false});
    message
}

/// `lines` lines of plausible source code.
pub fn source_text(rng: &mut fastrand::Rng, lines: usize) -> String {
    const LINES: [&str; 6] = [
        "    let value = compute(input, &mut state)?;",
        "fn handle(request: &Request) -> Result<Response, Error> {",
        "        if let Some(entry) = self.cache.get(&key) { return Ok(entry.clone()); }",
        "}",
        "    // Keep the invariant: every call has exactly one result.",
        "use std::collections::BTreeMap;",
    ];
    let mut text = String::new();
    for number in 0..lines {
        text.push_str(LINES[rng.usize(..LINES.len())]);
        text.push_str(&format!(" // {number}\n"));
    }
    text
}

fn random_call(rng: &mut fastrand::Rng, id: &str) -> ToolCall {
    let path = PATHS[rng.usize(..PATHS.len())];
    match rng.u8(..12) {
        0..=3 => call(id, "read_file", json!({"path": path})),
        4 => call(id, "read_file", json!({"path": path, "offset": 10, "limit": 40})),
        5 => call(
            id,
            "edit_file",
            json!({"path": path, "old_string": "compute", "new_string": "calculate"}),
        ),
        6 => call(id, "write_file", json!({"path": path, "content": "fn main() {}\n"})),
        7 => call(id, "run_command", json!({"command": "cargo test --workspace"})),
        8 => call(id, "search_content", json!({"pattern": "TODO", "path": "src"})),
        9 => call(
            id,
            "read_files",
            json!({"files": [{"path": path}, {"path": PATHS[rng.usize(..PATHS.len())]}]}),
        ),
        10 => call(
            id,
            "apply_patch",
            json!({"patch": format!(
                "*** Begin Patch\n*** Update File: {path}\n@@\n-old\n+new\n*** End Patch"
            )}),
        ),
        _ => call(
            id,
            "todo_write",
            json!({"todos": [{"content": "wire the manager", "status": "in_progress"}]}),
        ),
    }
}

/// A structurally valid transcript of roughly `steps` assistant steps whose
/// shape and sizes depend only on `seed`.
pub fn random_transcript(seed: u64, steps: usize) -> Vec<Message> {
    let mut rng = fastrand::Rng::with_seed(seed);
    let mut messages = Vec::new();
    if rng.bool() {
        messages.push(Message::system("You are a careful coding agent."));
    }
    let mut next_call = 0_usize;
    let mut step = 0;
    while step < steps {
        messages.push(Message::user(format!(
            "Request {step}: please fix the failing test in {} and do NOT touch the public API.",
            PATHS[rng.usize(..PATHS.len())]
        )));
        let turn_steps = rng.usize(1..=6);
        for _ in 0..turn_steps {
            step += 1;
            let call_count = rng.usize(0..=3);
            let mut calls = Vec::new();
            for _ in 0..call_count {
                calls.push(random_call(&mut rng, &format!("call-{next_call}")));
                next_call += 1;
            }
            let text = if rng.bool() { "Let me look at the relevant code." } else { "" };
            messages.push(Message::assistant(text).with_tool_calls(calls.clone()));
            for call in &calls {
                let is_error = rng.u8(..10) == 0;
                let output = if is_error {
                    "error: No such file or directory (os error 2)".to_owned()
                } else {
                    let lines = match rng.u8(..10) {
                        0 => rng.usize(400..1_200),
                        1..=4 => rng.usize(30..200),
                        _ => rng.usize(1..12),
                    };
                    source_text(&mut rng, lines)
                };
                messages.push(result(&call.id.0, &call.name, output, is_error));
            }
            if call_count == 0 {
                break;
            }
        }
        if rng.bool() {
            messages.push(Message::assistant("The change is in place and the tests pass."));
        }
    }
    messages
}
