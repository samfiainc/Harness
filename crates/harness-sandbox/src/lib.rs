//! OS-level sandboxing for commands run by the Harness agent.
//!
//! See the crate README for the threat model and platform matrix.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

mod backend;
mod command;
mod env;
mod error;
mod network;
mod policy;

pub use backend::{Availability, NoSandbox, SandboxBackend};
pub use command::{Cleanup, SandboxCommand, WrappedCommand};
pub use env::{CORE_ENV_VARS, EnvInherit, EnvPolicy, SECRET_ENV_PATTERNS};
pub use error::{PolicyError, SandboxError};
pub use network::{HostRule, NetworkPolicy};
pub use policy::{SandboxMode, SandboxPolicy, SandboxPolicyBuilder, TmpDirPolicy};
