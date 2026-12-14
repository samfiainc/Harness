//! Versioned HTTP APIs over the durable Harness runtime.

#![forbid(unsafe_code)]

mod error;
mod server;

pub use error::ApiError;
pub use server::{AdmissionRequest, AdmissionResponse, Server, ServerConfig, ServerConfigError};
