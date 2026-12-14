use std::{collections::BTreeMap, path::PathBuf, time::Duration};

use serde::{Deserialize, Serialize};
use tokio::process::Command;

use crate::EvalError;

pub const DEFAULT_OUTPUT_LIMIT_BYTES: usize = 1024 * 1024;

/// A direct executable invocation with no implicit shell or inherited environment.
///
/// Absolute working directories make a serialized plan independent of the process that resumes it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommandPlan {
    pub program: String,
    #[serde(default)]
    pub args: Vec<String>,
    pub cwd: PathBuf,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    pub timeout_ms: u64,
    #[serde(default = "default_output_limit")]
    pub max_output_bytes_per_stream: usize,
}

impl CommandPlan {
    #[must_use]
    pub fn new(program: impl Into<String>, cwd: impl Into<PathBuf>, timeout: Duration) -> Self {
        Self {
            program: program.into(),
            args: Vec::new(),
            cwd: cwd.into(),
            env: BTreeMap::new(),
            timeout_ms: if timeout.is_zero() {
                0
            } else {
                timeout.as_millis().clamp(1, u128::from(u64::MAX)) as u64
            },
            max_output_bytes_per_stream: DEFAULT_OUTPUT_LIMIT_BYTES,
        }
    }

    #[must_use]
    pub fn with_args(mut self, args: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.args = args.into_iter().map(Into::into).collect();
        self
    }

    #[must_use]
    pub fn with_env(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.env.insert(key.into(), value.into());
        self
    }

    #[must_use]
    pub fn with_output_limit(mut self, max_output_bytes_per_stream: usize) -> Self {
        self.max_output_bytes_per_stream = max_output_bytes_per_stream;
        self
    }

    #[must_use]
    pub fn timeout(&self) -> Duration {
        Duration::from_millis(self.timeout_ms)
    }

    pub fn validate(&self) -> Result<(), EvalError> {
        if self.program.trim().is_empty() {
            return Err(EvalError::InvalidCommand("program must not be empty".into()));
        }
        if !self.cwd.is_absolute() {
            return Err(EvalError::InvalidCommand("working directory must be absolute".into()));
        }
        if self.timeout_ms == 0 {
            return Err(EvalError::InvalidCommand("timeout must be greater than zero".into()));
        }
        if self.max_output_bytes_per_stream == 0 {
            return Err(EvalError::InvalidCommand("output limit must be greater than zero".into()));
        }
        if self.program.contains('\0') || self.args.iter().any(|arg| arg.contains('\0')) {
            return Err(EvalError::InvalidCommand(
                "program and arguments must not contain NUL".into(),
            ));
        }
        if let Some((key, value)) = self.env.iter().find(|(key, value)| {
            key.is_empty() || key.contains(['=', '\0']) || value.contains('\0')
        }) {
            return Err(EvalError::InvalidCommand(format!(
                "invalid environment entry {key:?}={value:?}"
            )));
        }
        Ok(())
    }

    pub fn to_command(&self) -> Result<Command, EvalError> {
        self.validate()?;
        let mut command = Command::new(&self.program);
        command
            .args(&self.args)
            .current_dir(&self.cwd)
            .env_clear()
            .envs(&self.env)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        #[cfg(unix)]
        command.process_group(0);
        Ok(command)
    }
}

const fn default_output_limit() -> usize {
    DEFAULT_OUTPUT_LIMIT_BYTES
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plans_are_direct_and_serializable() {
        let plan = CommandPlan::new("sh", "/tmp", Duration::from_millis(1500))
            .with_args(["-c", "printf ok"])
            .with_env("PATH", "/usr/bin:/bin")
            .with_output_limit(4096);
        let encoded = serde_json::to_string(&plan).unwrap();
        let decoded: CommandPlan = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, plan);
        assert_eq!(decoded.timeout(), Duration::from_millis(1500));
    }

    #[test]
    fn rejects_ambiguous_or_invalid_plans() {
        let relative = CommandPlan::new("sh", ".", Duration::from_secs(1));
        assert!(relative.validate().is_err());
        let empty = CommandPlan::new("", "/tmp", Duration::from_secs(1));
        assert!(empty.validate().is_err());
        let no_timeout = CommandPlan::new("sh", "/tmp", Duration::ZERO);
        assert!(no_timeout.validate().is_err());
        let bad_env =
            CommandPlan::new("sh", "/tmp", Duration::from_secs(1)).with_env("BAD=KEY", "value");
        assert!(bad_env.validate().is_err());
    }
}
