//! Async Language Server Protocol client.

#![forbid(unsafe_code)]

mod framing;

pub use framing::{FramingError, FramingLimits, read_frame, write_frame};
