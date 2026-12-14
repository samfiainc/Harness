//! Terminal-Bench task loading and isolated verifier execution.
//!
//! The adapter deliberately does not run an agent. Callers execute the agent in the attempt
//! workspace, then provide an explicit [`CommandPlan`] for independent verification.

mod command;
mod error;
mod manifest;

pub use command::CommandPlan;
pub use error::EvalError;
pub use manifest::{TaskManifest, TerminalBenchTask, load_tasks};
