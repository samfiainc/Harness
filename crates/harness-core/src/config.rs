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

pub const DEFAULT_SYSTEM_PROMPT: &str = "You are Harness, an expert coding agent. Work directly in the provided workspace. Prefer small, verifiable changes. Use tools deliberately, preserve user work, and report concrete results.";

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
