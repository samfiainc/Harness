//! Stable, UI-independent domain types for Harness.
//!
//! The core crate deliberately has no networking, filesystem, or async runtime
//! dependencies. Provider adapters and frontends exchange these types.

#![forbid(unsafe_code)]

mod config;
mod cost;
mod effect;
mod event;
mod id;
mod message;
mod replace;
mod session;
mod settings;
mod tool;
mod usage;

pub use config::{DEFAULT_SYSTEM_PROMPT, RuntimeConfig};
pub use cost::{Cost, MICROS_PER_MINOR_UNIT, ModelPricing, RunCost, TOKENS_PER_PRICE_UNIT};
pub use effect::{
    EffectFingerprint, FileDeleteEffect, FileReadEffect, FileWriteEffect, FileWriteMode,
    NetworkDestination, NetworkEffect, NetworkProtocol, ParseEffectFingerprintError,
    PreparedEffect, ProcessEffect,
};
pub use event::{Event, EventKind, FinishReason};
pub use id::{EventId, MessageId, RunId, SessionId, TaskId, ToolCallId};
pub use message::{ContentPart, Message, Role};
pub use replace::replace_file;
pub use session::{Session, SessionStatus};
pub use settings::{
    DEFAULT_PROFILE_NAME, ENVIRONMENT_OVERRIDES, EnvironmentOverride, EnvironmentValue,
    MAX_TOOL_OUTPUT_BYTES, MAX_TOOL_TIMEOUT_SECS, MIN_TOOL_OUTPUT_BYTES, MIN_TOOL_TIMEOUT_SECS,
    Profile, ProfileError, SETTINGS_VERSION, SettingField, Settings, SettingsError,
    environment_override,
};
pub use tool::{ToolCall, ToolKind, ToolResult, ToolSpec};
pub use usage::Usage;
