//! Hooks: user-configured shell commands run at fixed points in the agent
//! lifecycle, able to observe, veto, or amend what the agent does.

mod config;

pub use config::{
    DEFAULT_HOOK_TIMEOUT, HOOKS_FILE_NAME, HookCommand, HookConfig, HookEventName, HookFile,
    HookGroup, MAX_GROUPS_PER_EVENT, MAX_HOOK_TIMEOUT, MAX_HOOKS_FILE_BYTES, MAX_HOOKS_PER_GROUP,
    Matcher, PROJECT_HOOKS_PATH, fingerprint, parse,
};
