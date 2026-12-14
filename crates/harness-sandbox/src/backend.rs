//! The backend abstraction and the no-op backend.

use std::fmt;

use crate::command::{Cleanup, SandboxCommand, WrappedCommand};
use crate::error::SandboxError;
use crate::policy::SandboxPolicy;

/// Whether a backend can be used on this machine right now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Availability {
    /// The backend works.
    Available,
    /// The backend cannot be used.
    Unavailable {
        /// Why not.
        reason: String,
        /// What the operator can do about it.
        remedy: String,
    },
}

impl Availability {
    /// Whether the backend works.
    #[must_use]
    pub fn is_available(&self) -> bool {
        matches!(self, Self::Available)
    }

    /// An unavailable verdict with an explanation and a suggested fix.
    pub fn unavailable(reason: impl Into<String>, remedy: impl Into<String>) -> Self {
        Self::Unavailable { reason: reason.into(), remedy: remedy.into() }
    }
}

/// A way of confining a command by rewriting its command line.
pub trait SandboxBackend: fmt::Debug + Send + Sync {
    /// Short, stable identifier (`seatbelt`, `bubblewrap`, `none`).
    fn name(&self) -> &'static str;

    /// Probe whether the backend works on this machine. May run a short-lived process.
    fn available(&self) -> Availability;

    /// Produce a command line that runs `command` confined by `policy`.
    ///
    /// Implementations validate and canonicalize the policy themselves and must fail rather than
    /// produce a command that enforces less than the policy asks for.
    fn wrap(
        &self,
        command: &SandboxCommand,
        policy: &SandboxPolicy,
    ) -> Result<WrappedCommand, SandboxError>;
}

/// Runs commands unconfined. Only accepts [`SandboxMode::DangerFullAccess`] policies.
///
/// [`SandboxMode::DangerFullAccess`]: crate::SandboxMode::DangerFullAccess
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct NoSandbox;

/// Name reported by [`NoSandbox`].
pub(crate) const NO_SANDBOX: &str = "none";

impl SandboxBackend for NoSandbox {
    fn name(&self) -> &'static str {
        NO_SANDBOX
    }

    fn available(&self) -> Availability {
        Availability::Available
    }

    fn wrap(
        &self,
        command: &SandboxCommand,
        policy: &SandboxPolicy,
    ) -> Result<WrappedCommand, SandboxError> {
        if policy.is_sandboxed() {
            return Err(SandboxError::Unavailable {
                reason: "the policy requires confinement but no sandbox backend is in use".into(),
                remedy: "Select a platform backend with `harness_sandbox::select`, or have the \
                         user approve running this command with `danger-full-access`"
                    .into(),
            });
        }
        policy.validate()?;
        let cwd = command.resolved_cwd()?;
        Ok(WrappedCommand {
            program: command.program.clone(),
            args: command.args.clone(),
            env: command.process_environment(policy),
            cwd,
            cleanup: Cleanup::none(),
            backend: NO_SANDBOX,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_sandbox_refuses_confining_policies() {
        let dir = tempfile::tempdir().unwrap();
        let command = SandboxCommand::new("true", dir.path());
        for policy in [SandboxPolicy::read_only(), SandboxPolicy::workspace_write(dir.path())] {
            let error = NoSandbox.wrap(&command, &policy).unwrap_err();
            assert!(matches!(error, SandboxError::Unavailable { .. }), "{error}");
            assert!(error.to_string().contains("danger-full-access"));
        }
    }

    #[test]
    fn no_sandbox_passes_full_access_commands_through() {
        let dir = tempfile::tempdir().unwrap();
        let command = SandboxCommand::new("echo", dir.path()).arg("hi").env("A", "1");
        let wrapped = NoSandbox.wrap(&command, &SandboxPolicy::danger_full_access()).unwrap();
        assert_eq!(wrapped.argv(), ["echo", "hi"]);
        assert_eq!(wrapped.cwd, dir.path().canonicalize().unwrap());
        assert_eq!(wrapped.env["A"], "1");
        assert_eq!(wrapped.backend, "none");
        assert!(wrapped.cleanup.paths().is_empty());
        assert!(NoSandbox.available().is_available());
    }

    #[test]
    fn no_sandbox_still_validates_the_command() {
        let policy = SandboxPolicy::danger_full_access();
        let error = NoSandbox.wrap(&SandboxCommand::new("", "/"), &policy).unwrap_err();
        assert!(matches!(error, SandboxError::InvalidCommand(_)));
    }
}
