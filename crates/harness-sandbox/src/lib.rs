//! OS-level sandboxing for commands run by the Harness agent.
//!
//! See the crate README for the threat model and platform matrix.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

mod error;

pub use error::{PolicyError, SandboxError};
