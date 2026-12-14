//! Event-sourced, cancellable agent execution.

#![forbid(unsafe_code)]

mod agent;
mod error;
mod file_store;
mod memory_store;
mod policy;
mod store;

pub use agent::{Agent, RunReport};
pub use error::RuntimeError;
pub use file_store::FileSessionStore;
pub use memory_store::MemoryStore;
pub use policy::{
    ArgvMatcher, CommandEffect, EffectMatcher, EffectRequest, NetworkEffect, NetworkMatcher,
    PathAccess, PathEffect, PathMatcher, Policy, PolicyDecision, PolicyError, PolicyRule,
};
pub use store::{SessionStore, SessionSummary, StoreError};
