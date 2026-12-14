//! Async Language Server Protocol client.

#![forbid(unsafe_code)]

mod client;
mod error;
mod framing;

pub use client::{ClientOptions, LspClient};
pub use error::LspError;
pub use framing::{FramingError, FramingLimits, read_frame, write_frame};
pub use lsp_types;
