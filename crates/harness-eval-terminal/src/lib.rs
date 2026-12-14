//! Terminal-Bench task loading and isolated verifier execution.
//!
//! The adapter deliberately does not run an agent. Callers execute the agent in the attempt
//! workspace, then provide an explicit [`CommandPlan`] for independent verification.
//!
//! Command plans isolate argv, working directory, environment, and process-group cleanup. They
//! are not an OS security sandbox; benchmark and verifier code must run in an appropriate external
//! sandbox when it is untrusted.

#![forbid(unsafe_code)]

mod artifact;
mod command;
mod error;
mod fs;
mod manifest;
mod verifier;

pub use artifact::{Attempt, AttemptPhase, AttemptRecord, AttemptStore, ResumeClassification};
pub use command::CommandPlan;
pub use error::EvalError;
pub use manifest::{TaskManifest, TerminalBenchTask, load_tasks};
pub use verifier::{CapturedOutput, VerifierOutcome, VerifierResult};
