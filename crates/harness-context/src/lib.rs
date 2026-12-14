//! Context-window management for long-running agent sessions.
//!
//! See the crate `README.md` for the overall strategy and the invariants every
//! transformation in this crate upholds.

#![forbid(unsafe_code)]

mod tokens;

pub use tokens::{
    ContentKind, IMAGE_TOKENS, MESSAGE_OVERHEAD_TOKENS, TokenLedger, UsageAccounting,
    classify_text, estimate_message, estimate_messages, estimate_text, estimate_tools,
    estimate_value,
};
