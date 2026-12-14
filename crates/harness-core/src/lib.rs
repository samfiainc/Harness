//! Stable, UI-independent domain types for Harness.
//!
//! The core crate deliberately has no networking, filesystem, or async runtime
//! dependencies. Provider adapters and frontends exchange these types.

#![forbid(unsafe_code)]

mod config;
mod effect;
mod cost;
mod event;
mod id;
mod message;
mod session;
mod tool;
mod usage;

pub use config::{DEFAULT_SYSTEM_PROMPT, RuntimeConfig};
pub use effect::{
    EffectFingerprint, FileDeleteEffect, FileReadEffect, FileWriteEffect, FileWriteMode,
    NetworkDestination, NetworkEffect, NetworkProtocol, ParseEffectFingerprintError,
    PreparedEffect, ProcessEffect,
};
pub use cost::{Cost, MICROS_PER_MINOR_UNIT, ModelPricing, RunCost, TOKENS_PER_PRICE_UNIT};
pub use event::{Event, EventKind, FinishReason};
pub use id::{EventId, MessageId, RunId, SessionId, TaskId, ToolCallId};
pub use message::{ContentPart, Message, Role};
pub use session::{Session, SessionStatus};
pub use tool::{ToolCall, ToolResult, ToolSpec};
pub use usage::Usage;
