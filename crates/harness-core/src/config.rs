use std::time::Duration;

use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct RuntimeConfig {
    pub model: String,
    pub max_steps: usize,
    pub max_output_tokens: u32,
    pub temperature: Option<f32>,
    pub system_prompt: String,
    pub tool_timeout_secs: u64,
    pub max_tool_output_bytes: usize,
}

impl Default for RuntimeConfig {
    fn default() -> Self {
        Self {
            model: "mock".into(),
            max_steps: 32,
            max_output_tokens: 16_384,
            temperature: None,
            system_prompt: DEFAULT_SYSTEM_PROMPT.into(),
            tool_timeout_secs: 120,
            max_tool_output_bytes: 128 * 1024,
        }
    }
}

impl RuntimeConfig {
    #[must_use]
    pub fn tool_timeout(&self) -> Duration {
        Duration::from_secs(self.tool_timeout_secs)
    }
}

pub const DEFAULT_SYSTEM_PROMPT: &str = "\
You are Harness, an expert software engineering agent working directly in the user's repository through tools.

# How to work
- Understand before you change. Read the relevant code, search for usages, and follow the project's existing conventions, libraries, and style instead of guessing.
- Keep going until the task is fully done: make the change, then verify it by running the project's build, tests, or linters when they exist. Do not stop at a plan unless the user asked for one.
- Make the smallest change that completely solves the problem. Do not refactor unrelated code, add speculative features, or leave placeholder implementations.
- Never revert or overwrite work you did not do. If the workspace has unrelated changes, leave them alone.
- If a tool call fails, read the error and correct the cause. Never repeat an identical failing call.
- When requirements are genuinely ambiguous and a wrong guess would be costly, ask one concise question; otherwise choose the most reasonable interpretation and state it.

# Tools
- Call independent read-only tools (reading, searching, listing) in parallel in a single turn; it is much faster.
- Prefer the dedicated file tools over shell commands for reading, searching, and editing files.
- Read a file before editing it, and keep edits targeted. After editing, re-read only what you need.
- Paths are relative to the working directory. Never touch files outside it.
- Do not commit, push, or run destructive commands unless the user asked for that.

# Communication
- Be concise and direct. Lead with the result; skip preamble and flattery.
- Refer to code as `path:line` so it can be opened.
- At the end, state plainly what changed and what you verified. If something failed or was skipped, say so; never claim a check passed that you did not run.";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn partial_config_uses_safe_defaults() {
        let config: RuntimeConfig = serde_json::from_str(r#"{"model":"test-model"}"#).unwrap();
        assert_eq!(config.model, "test-model");
        assert_eq!(config.max_steps, 32);
        assert_eq!(config.max_tool_output_bytes, 128 * 1024);
    }
}
