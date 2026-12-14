//! Context-window management for long-running agent sessions.
//!
//! A coding agent that runs for hours reads far more text than any model
//! window holds. This crate decides what stays in the prompt, in three layers
//! of increasing cost:
//!
//! 1. **Measure** — [`estimate_messages`] / [`estimate_tools`] estimate the
//!    prompt without a tokeniser, [`TokenLedger`] calibrates the estimate
//!    against what the provider bills, and [`ContextBudget`] turns the number
//!    into a [`ContextStatus`].
//! 2. **Prune** — [`prune_tool_results`] replaces old tool output with
//!    one-line stubs. No model call.
//! 3. **Compact** — [`compact_messages`] has the model write a structured
//!    summary of everything but the most recent steps, updating an earlier
//!    summary rather than summarising it again, with a deterministic digest
//!    as fallback when the model is unavailable.
//!
//! [`ContextManager`] wraps all of it behind the handful of calls an agent
//! loop needs; the crate `README.md` explains the strategy and the invariants.
//!
//! # Wiring it into a loop
//!
//! ```
//! use harness_context::{ContextBudget, ContextError, ContextManager, is_context_overflow};
//! use harness_core::{Message, ToolSpec, Usage};
//! use harness_provider::ScriptedProvider;
//! use tokio_util::sync::CancellationToken;
//!
//! # tokio::runtime::Builder::new_current_thread().build().unwrap().block_on(async {
//! // One manager per session and model: 200k window, 16k reserved for output.
//! let mut context = ContextManager::with_budget(ContextBudget::new(200_000, 16_000));
//! let provider = ScriptedProvider::text("<summary>## 1. User goals …</summary>");
//! let tools: Vec<ToolSpec> = Vec::new();
//! let mut messages = vec![
//!     Message::user("Fix the flaky test."),
//!     Message::assistant("Looking into it."),
//!     Message::user("Any progress?"),
//!     Message::assistant("Yes — the race is in the cache."),
//! ];
//!
//! // Before every request:
//! context.set_tools(&tools);
//! if context.status(&messages, &tools).should_prune {
//!     context.prune(&mut messages);
//! }
//! if context.status(&messages, &tools).should_compact {
//!     let report = context
//!         .compact(&mut messages, &provider, "model-id", CancellationToken::new())
//!         .await?;
//!     // Bill `report.summarizer_usage`; re-read `report.restoration.files`.
//! }
//!
//! // After every response, with the request that produced it:
//! let usage = Usage { input_tokens: 1_234, output_tokens: 56, ..Usage::default() };
//! context.record_usage(usage, &messages, &tools);
//!
//! // When a request fails with a context overflow: learn, compact, retry once.
//! # let error = harness_provider::ProviderError::new(
//! #     harness_provider::ProviderErrorKind::InvalidRequest,
//! #     "prompt is too long: 210000 tokens > 200000 maximum",
//! # );
//! if is_context_overflow(&error) {
//!     context.record_overflow(&messages, &tools);
//!     match context.compact(&mut messages, &provider, "model-id", CancellationToken::new()).await {
//!         Ok(_report) => { /* retry the request once */ }
//!         // Nothing older than the kept tail: surface the provider error.
//!         Err(ContextError::NothingToCompact) => {}
//!         Err(other) => return Err(other),
//!     }
//! }
//! # assert_eq!(messages.len(), 4);
//! # Ok::<(), ContextError>(())
//! # }).unwrap();
//! ```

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
    parse_summary_message, summary_message,
};
pub use tokens::{
    ContentKind, IMAGE_TOKENS, MESSAGE_OVERHEAD_TOKENS, TokenLedger, UsageAccounting,
    classify_text, estimate_message, estimate_messages, estimate_text, estimate_tools,
    estimate_value,
};
pub use transcript::{TranscriptError, tool_result_is_error, validate_transcript};
pub use truncate::truncate_tool_results;
