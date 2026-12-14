//! Error types.

use std::path::PathBuf;

/// A policy that cannot be enforced as written.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum PolicyError {
    /// A path was relative.
    #[error("{field} path `{}` must be absolute", path.display())]
    NotAbsolute {
        /// Policy field the path came from.
        field: &'static str,
        /// Offending path.
        path: PathBuf,
    },
    /// A path contained a `..` component.
    #[error("{field} path `{}` must not contain `..`", path.display())]
    ParentTraversal {
        /// Policy field the path came from.
        field: &'static str,
        /// Offending path.
        path: PathBuf,
    },
    /// A path was not valid UTF-8.
    #[error("{field} path `{}` is not valid UTF-8", path.display())]
    NotUtf8 {
        /// Policy field the path came from.
        field: &'static str,
        /// Offending path.
        path: PathBuf,
    },
    /// A path contained a control character.
    #[error("{field} path `{}` contains a control character", path.display())]
    ControlCharacter {
        /// Policy field the path came from.
        field: &'static str,
        /// Offending path.
        path: PathBuf,
    },
    /// The filesystem root was requested as a writable root.
    #[error(
        "the filesystem root `/` cannot be a writable root; use `danger-full-access` if that is \
         really intended"
    )]
    RootWritable,
    /// Writable roots were supplied with a read-only policy.
    #[error("a read-only policy cannot have writable roots; use `workspace-write`")]
    WritableRootsInReadOnly,
    /// A path that must exist could not be resolved.
    #[error("{field} path `{}` cannot be resolved: {reason}", path.display())]
    Unresolvable {
        /// Policy field the path came from.
        field: &'static str,
        /// Offending path.
        path: PathBuf,
        /// Operating system error text.
        reason: String,
    },
    /// A network host rule could not be parsed.
    #[error("invalid network host rule `{rule}`: {reason}")]
    InvalidHost {
        /// The rule as written.
        rule: String,
        /// Why it was rejected.
        reason: &'static str,
    },
    /// An environment variable name or pattern was malformed.
    #[error("invalid environment variable name or pattern `{0}`")]
    InvalidEnvName(String),
    /// An environment variable value contained a NUL byte.
    #[error("environment variable `{0}` has a value containing a NUL byte")]
    InvalidEnvValue(String),
}

/// Errors produced while preparing or running a sandboxed command.
#[derive(Debug, thiserror::Error)]
pub enum SandboxError {
    /// The policy failed validation.
    #[error("invalid sandbox policy: {0}")]
    InvalidPolicy(#[from] PolicyError),
    /// No usable sandbox exists and the policy does not permit running without one.
    #[error("sandbox unavailable: {reason}. {remedy}")]
    Unavailable {
        /// Why the sandbox cannot be used.
        reason: String,
        /// What the operator can do about it.
        remedy: String,
    },
    /// The backend exists but cannot enforce part of the policy.
    #[error("the `{backend}` sandbox cannot enforce this policy: {reason}. {remedy}")]
    Unsupported {
        /// Backend name.
        backend: &'static str,
        /// The part of the policy that cannot be enforced.
        reason: String,
        /// What the operator can do about it.
        remedy: String,
    },
    /// The command itself was malformed.
    #[error("invalid sandboxed command: {0}")]
    InvalidCommand(String),
    /// An operating system call failed.
    #[error("failed to {action}: {source}")]
    Io {
        /// What was being attempted.
        action: String,
        /// Underlying error.
        #[source]
        source: std::io::Error,
    },
}

impl SandboxError {
    pub(crate) fn io(action: impl Into<String>, source: std::io::Error) -> Self {
        Self::Io { action: action.into(), source }
    }
}
