//! Context-window management for long-running agent sessions.
//!
//! See the crate `README.md` for the overall strategy and the invariants every
//! transformation in this crate upholds.

#![forbid(unsafe_code)]

mod budget;
mod cut;
mod files;
mod prune;
mod tokens;
mod transcript;
mod truncate;

#[cfg(test)]
#[path = "../tests/common/mod.rs"]
mod testkit;

pub use budget::{ContextBudget, ContextStatus};
pub use cut::{CutPoint, choose_cut};
pub use files::{
    FileOp, FileOpKind, FileRecord, FileTracker, RestorationPlan, RestoreFile, file_ops,
};
pub use prune::{PRUNED_PREFIX, PruneConfig, PruneReport, is_pruned, prune_tool_results};
pub use tokens::{
    ContentKind, IMAGE_TOKENS, MESSAGE_OVERHEAD_TOKENS, TokenLedger, UsageAccounting,
    classify_text, estimate_message, estimate_messages, estimate_text, estimate_tools,
    estimate_value,
};
pub use transcript::{TranscriptError, tool_result_is_error, validate_transcript};
pub use truncate::truncate_tool_results;
