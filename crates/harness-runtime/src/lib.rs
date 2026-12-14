//! Event-sourced, cancellable agent execution.

#![forbid(unsafe_code)]

mod agent;
mod error;
mod file_store;
mod memory_store;
mod migration;
mod store;

pub use agent::{Agent, RunReport};
pub use error::RuntimeError;
pub use file_store::FileSessionStore;
pub use memory_store::MemoryStore;
pub use migration::{
    CURRENT_SCHEMA_VERSION, LEGACY_SCHEMA_VERSION, MigrationError, MigrationReport, VersionError,
    detect_schema_version, migrate_events_file, migrate_session_file,
};
pub use store::{SessionStore, SessionSummary, StoreError};
