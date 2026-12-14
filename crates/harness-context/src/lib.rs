//! Context-window management for long-running agent sessions.
//!
//! See the crate `README.md` for the overall strategy and the invariants every
//! transformation in this crate upholds.

#![forbid(unsafe_code)]

mod budget;
mod compact;
mod cut;
mod files;
mod manager;
mod overflow;
mod prune;
mod render;
mod summary;
mod tokens;
mod transcript;
mod truncate;

#[cfg(test)]
#[path = "../tests/common/mod.rs"]
mod testkit;
#[cfg(test)]
#[path = "../tests/common/provider.rs"]
mod testprovider;

pub use budget::{ContextBudget, ContextStatus};
pub use compact::{
    CompactionConfig, CompactionResult, ContextError, SummaryStrategy, compact_messages,
};
pub use cut::{CutPoint, choose_cut};
pub use files::{
    FileOp, FileOpKind, FileRecord, FileTracker, RestorationPlan, RestoreFile, file_ops,
};
pub use manager::{CompactionReport, ContextConfig, ContextManager};
pub use overflow::is_context_overflow;
pub use prune::{PRUNED_PREFIX, PruneConfig, PruneReport, is_pruned, prune_tool_results};
pub use summary::{
    ExistingSummary, SUMMARY_METADATA_KEY, SUMMARY_SECTIONS, SUMMARY_SYSTEM_PROMPT, SUMMARY_TAG,
    parse_summary_message,
};
pub use tokens::{
    ContentKind, IMAGE_TOKENS, MESSAGE_OVERHEAD_TOKENS, TokenLedger, UsageAccounting,
    classify_text, estimate_message, estimate_messages, estimate_text, estimate_tools,
    estimate_value,
};
pub use transcript::{TranscriptError, tool_result_is_error, validate_transcript};
pub use truncate::truncate_tool_results;
