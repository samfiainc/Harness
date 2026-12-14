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
mod harbor;
mod manifest;
mod task;
mod verifier;

pub use artifact::{Attempt, AttemptPhase, AttemptRecord, AttemptStore, ResumeClassification};
pub use command::CommandPlan;
pub use error::EvalError;
pub use harbor::{
    DEFAULT_VERIFIER_TIMEOUT_SEC, FALLBACK_AGENT_TIMEOUT_SEC, HARBOR_CONFIG_FILE,
    HARBOR_INSTRUCTION_FILE, HARBOR_SOLUTION_SCRIPT, HARBOR_TEST_SCRIPT, HarborConfig,
    HarborEnvironment, HarborSection, HarborTask, HarborTaskInfo, REWARD_JSON_FILE,
    REWARD_TEXT_FILE, Reward, load_harbor_tasks,
};
pub use manifest::{
    DEFAULT_MAX_AGENT_TIMEOUT_SEC, DEFAULT_MAX_TEST_TIMEOUT_SEC, TaskManifest, TerminalBenchTask,
    load_tasks,
};
pub use task::{HostExecution, SUITE_NOTE, host_suite};
pub use verifier::{CapturedOutput, VerifierOutcome, VerifierResult};
