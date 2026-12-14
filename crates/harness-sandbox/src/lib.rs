//! OS-level sandboxing for commands run by the Harness agent.
//!
//! See the crate README for the threat model and platform matrix.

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
