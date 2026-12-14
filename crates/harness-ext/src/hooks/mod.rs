//! Hooks: user-configured shell commands run at fixed points in the agent
//! lifecycle, able to observe, veto, or amend what the agent does.

mod config;
mod event;
mod outcome;
mod runner;

pub use config::{
    DEFAULT_HOOK_TIMEOUT, HOOKS_FILE_NAME, HookCommand, HookConfig, HookEventName, HookFile,
    HookGroup, MAX_GROUPS_PER_EVENT, MAX_HOOK_TIMEOUT, MAX_HOOKS_FILE_BYTES, MAX_HOOKS_PER_GROUP,
    Matcher, PROJECT_HOOKS_PATH, fingerprint, parse,
};
pub use event::{HookEvent, HookInput, MAX_HOOK_PAYLOAD_BYTES};
pub use outcome::{
    HookDecision, HookOutcome, HookRun, HookStatus, MAX_ADDITIONAL_CONTEXT_BYTES, MAX_REASON_BYTES,
};
pub use runner::{
    COMPAT_PROJECT_DIR_VAR, HOOK_EVENT_VAR, HookLimits, HookRunner, PROJECT_DIR_VAR, PlannedHook,
};
