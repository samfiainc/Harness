//! Language-server integration for Harness.
//!
//! [`LspManager`] runs the right language server for each file, keeps it in
//! sync with the files on disk, and answers diagnostics and navigation queries
//! in workspace coordinates. [`lsp_tools`] exposes that to the model, and
//! [`LspManager::diagnostics_after_edit`] is the hook a runtime calls after an
//! edit. [`LspClient`] is the underlying single-server protocol client.
//!
//! See the crate README for configuration and behaviour.

#![forbid(unsafe_code)]

mod client;
mod error;
mod framing;
mod manager;
mod model;
mod position;
mod roots;
mod servers;
#[cfg(test)]
mod test_support;
mod tools;

pub use client::{ClientOptions, DocumentSync, InitializeConfig, LspClient};
pub use error::LspError;
pub use framing::{FramingError, FramingLimits, read_frame, write_frame};
pub use lsp_types;
pub use manager::{
    FileReport, Listing, LspManager, ManagerOptions, ProcessLauncher, RestartPolicy,
    ServerLauncher, ServerState, ServerStatus, locate_symbol,
};
pub use model::{
    CodeActionSummary, EditPreview, FileDiagnostic, FileEdits, FileLocation, FilePosition,
    RenamePreview, Severity, SymbolEntry, display_path,
};
pub use position::{PositionEncoding, line_at};
pub use roots::{RootStrategy, find_root};
pub use servers::{
    CONFIG_RELATIVE_PATH, CommandResolver, ExtensionsConfig, LaunchCommand, LspConfig,
    PathResolver, ResolvedServer, ServerDefinition, ServerOverride, ServerRegistry,
};
pub use tools::{
    LspDefinition, LspDiagnostics, LspHover, LspReferences, LspRename, LspSymbols, lsp_tools,
};
