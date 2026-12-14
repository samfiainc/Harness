//! Terminal-Bench task loading and isolated verifier execution.
//!
//! The adapter deliberately does not run an agent. Callers execute the agent in the attempt
//! workspace, then provide an explicit [`CommandPlan`] for independent verification.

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
