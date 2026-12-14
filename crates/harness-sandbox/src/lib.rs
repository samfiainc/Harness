//! OS-level sandboxing for commands run by the Harness agent.
//!
//! A [`SandboxPolicy`] says what a command may read, write and connect to. A
//! [`SandboxBackend`] turns a [`SandboxCommand`] plus a policy into a [`WrappedCommand`]: the same
//! command line prefixed with an OS sandbox launcher (`sandbox-exec` with a generated Seatbelt
//! profile on macOS, `bwrap` on Linux). [`Sandbox`] runs the result with bounded output, a
//! timeout and cancellation.
//!
//! Nothing here calls into the kernel directly, so the crate stays `#![forbid(unsafe_code)]`;
//! confinement is delegated to the platform launchers.
//!
//! Selection **fails closed**: a policy that asks for confinement never runs unconfined because
//! the platform sandbox is missing. Only [`SandboxMode::DangerFullAccess`] runs without one.
//!
//! ```no_run
//! use harness_sandbox::{Sandbox, SandboxCommand, SandboxPolicy, SpawnOptions};
//! use tokio_util::sync::CancellationToken;
//!
//! # async fn example() -> Result<(), harness_sandbox::SandboxError> {
//! let policy = SandboxPolicy::workspace_write("/path/to/workspace");
//! let sandbox = Sandbox::for_policy(&policy)?;
//! let command = SandboxCommand::new("cargo", "/path/to/workspace").arg("test");
//! let output = sandbox
//!     .run(&command, &policy, SpawnOptions::default(), CancellationToken::new())
//!     .await?;
//! if let Some(denial) = &output.denial {
//!     // Ask the user whether to retry with wider permissions.
//!     eprintln!("likely blocked by the sandbox: {}", denial.evidence);
//! }
//! # Ok(())
//! # }
//! ```
//!
//! See the crate README for the threat model, what is and is not protected, and the platform
//! matrix.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

mod backend;
mod bwrap;
mod command;
mod denial;
mod env;
mod error;
mod network;
mod output;
mod policy;
mod seatbelt;
mod seatbelt_profile;
mod spawn;

pub use backend::{Availability, NoSandbox, SandboxBackend, detect, select, select_from};
pub use bwrap::{
    BWRAP_LOCATIONS, Bubblewrap, FsProbe, LINUX_SYSTEM_READ_ROOTS, PathKind, PathProbe,
    build_args as bwrap_args,
};
pub use command::{Cleanup, SandboxCommand, WrappedCommand};
pub use denial::{DenialKind, SandboxDenial, detect_denial};
pub use env::{CORE_ENV_VARS, EnvInherit, EnvPolicy, SECRET_ENV_PATTERNS};
pub use error::{PolicyError, SandboxError};
pub use network::{HostRule, NetworkPolicy};
pub use output::CapturedOutput;
pub use policy::{SandboxMode, SandboxPolicy, SandboxPolicyBuilder, TmpDirPolicy};
pub use seatbelt::{SANDBOX_EXEC, Seatbelt};
pub use seatbelt_profile::{
    MACOS_SYSTEM_READ_ROOTS, build_profile as seatbelt_profile, sbpl_string,
};
pub use spawn::{
    DEFAULT_DRAIN_GRACE, DEFAULT_MAX_OUTPUT_BYTES, ExitSummary, Sandbox, SandboxOutput,
    SandboxedChild, SpawnOptions, Termination,
};
