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

/// The sandbox backend native to this platform: Seatbelt on macOS, bubblewrap on Linux, and
/// [`NoSandbox`] elsewhere.
///
/// The result is not probed; call [`SandboxBackend::available`] or use [`select`], which fails
/// closed when the backend cannot be used.
#[must_use]
pub fn detect() -> Box<dyn SandboxBackend> {
    #[cfg(target_os = "macos")]
    {
        Box::new(crate::seatbelt::Seatbelt::new())
    }
    #[cfg(target_os = "linux")]
    {
        Box::new(crate::bwrap::Bubblewrap::new())
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        Box::new(NoSandbox)
    }
}

/// Choose the backend that will enforce `policy` on this machine.
///
/// [`NoSandbox`] is returned only for [`SandboxMode::DangerFullAccess`]. Any other policy gets
/// the platform backend, and if that backend is missing or broken the call **fails closed** with
/// [`SandboxError::Unavailable`] instead of quietly running unconfined.
///
/// [`SandboxMode::DangerFullAccess`]: crate::SandboxMode::DangerFullAccess
pub fn select(policy: &SandboxPolicy) -> Result<Box<dyn SandboxBackend>, SandboxError> {
    select_from(policy, detect())
}

/// [`select`] with an explicit platform backend, for callers that configure their own and for
/// tests.
pub fn select_from(
    policy: &SandboxPolicy,
    platform: Box<dyn SandboxBackend>,
) -> Result<Box<dyn SandboxBackend>, SandboxError> {
    if !policy.is_sandboxed() {
        return Ok(Box::new(NoSandbox));
    }
    if platform.name() == NO_SANDBOX {
        return Err(SandboxError::Unavailable {
            reason: format!("no sandbox backend exists for {}", std::env::consts::OS),
            remedy: FULL_ACCESS_REMEDY.into(),
        });
    }
    match platform.available() {
        Availability::Available => Ok(platform),
        Availability::Unavailable { reason, remedy } => Err(SandboxError::Unavailable {
            reason: format!("the `{}` backend cannot be used: {reason}", platform.name()),
            remedy: format!("{remedy}. {FULL_ACCESS_REMEDY}"),
        }),
    }
}

const FULL_ACCESS_REMEDY: &str = "Alternatively the user can explicitly approve running without \
                                  a sandbox (`danger-full-access`)";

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
        assert_eq!(wrapped.cwd, dunce::canonicalize(dir.path()).unwrap());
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

    #[derive(Debug)]
    struct Fake(&'static str, Availability);

    impl SandboxBackend for Fake {
        fn name(&self) -> &'static str {
            self.0
        }

        fn available(&self) -> Availability {
            self.1.clone()
        }

        fn wrap(
            &self,
            command: &SandboxCommand,
            policy: &SandboxPolicy,
        ) -> Result<WrappedCommand, SandboxError> {
            NoSandbox.wrap(command, policy)
        }
    }

    #[test]
    fn full_access_selects_no_sandbox_even_when_the_platform_backend_is_broken() {
        let broken = Box::new(Fake("fake", Availability::unavailable("broken", "fix it")));
        let selected = select_from(&SandboxPolicy::danger_full_access(), broken).unwrap();
        assert_eq!(selected.name(), "none");
    }

    #[test]
    fn confining_policies_select_the_platform_backend_when_it_works() {
        let working = Box::new(Fake("fake", Availability::Available));
        let selected = select_from(&SandboxPolicy::read_only(), working).unwrap();
        assert_eq!(selected.name(), "fake");
    }

    #[test]
    fn selection_fails_closed_with_an_actionable_error() {
        let broken =
            Box::new(Fake("fake", Availability::unavailable("userns disabled", "Enable it")));
        let error = select_from(&SandboxPolicy::read_only(), broken).unwrap_err();
        let SandboxError::Unavailable { reason, remedy } = &error else {
            panic!("expected Unavailable, got {error}");
        };
        assert!(reason.contains("`fake`") && reason.contains("userns disabled"));
        assert!(remedy.starts_with("Enable it. ") && remedy.contains("danger-full-access"));
    }

    #[test]
    fn selection_never_falls_back_to_no_sandbox_for_a_confining_policy() {
        let error = select_from(&SandboxPolicy::read_only(), Box::new(NoSandbox)).unwrap_err();
        assert!(matches!(error, SandboxError::Unavailable { .. }));
    }

    #[test]
    fn detect_returns_the_platform_backend() {
        let expected = if cfg!(target_os = "macos") {
            "seatbelt"
        } else if cfg!(target_os = "linux") {
            "bubblewrap"
        } else {
            "none"
        };
        assert_eq!(detect().name(), expected);
    }
}
