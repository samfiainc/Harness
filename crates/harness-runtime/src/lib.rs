//! Event-sourced, cancellable agent execution.

#![forbid(unsafe_code)]

mod agent;
mod error;
mod export;
mod file_store;
mod memory_store;
mod store;

pub use agent::{Agent, RunReport};
pub use error::RuntimeError;
pub use export::{
    ArtifactReference, DEFAULT_MAX_INLINE_BYTES, ExportArtifact, ExportError, ExportOptions,
    NoRedaction, SecretRedactor, TRANSCRIPT_SCHEMA_VERSION, TranscriptExport, export_json,
    export_markdown,
};
pub use file_store::FileSessionStore;
pub use memory_store::MemoryStore;
pub use store::{SessionStore, SessionSummary, StoreError};
