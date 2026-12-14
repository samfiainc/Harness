//! Async Language Server Protocol client.

#![forbid(unsafe_code)]

mod client;
mod error;
mod framing;
mod position;
mod roots;
mod servers;
#[cfg(test)]
mod test_support;

pub use client::{ClientOptions, DocumentSync, InitializeConfig, LspClient};
pub use error::LspError;
pub use framing::{FramingError, FramingLimits, read_frame, write_frame};
pub use lsp_types;
pub use position::{PositionEncoding, line_at};
pub use roots::{RootStrategy, find_root};
pub use servers::{
    CONFIG_RELATIVE_PATH, CommandResolver, ExtensionsConfig, LaunchCommand, LspConfig,
    PathResolver, ResolvedServer, ServerDefinition, ServerOverride, ServerRegistry,
};
