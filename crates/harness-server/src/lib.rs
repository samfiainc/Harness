//! Versioned HTTP APIs over the durable Harness runtime.
//!
//! [`Server::router`] exposes health and session resources under `/v1`, accepts
//! prompts at `/v1/sessions/{id}/admissions`, and streams durable events from
//! `/v1/sessions/{id}/events`. SSE event IDs are per-session sequence numbers.
//! Clients can resume with `?after={sequence}` or `Last-Event-ID`; unavailable
//! cursors return a structured `resync_required` error, while live stream gaps
//! produce an SSE `resync` notification followed by durable replay.

#![forbid(unsafe_code)]

mod config;
mod error;
mod events;
mod seams;
mod server;

pub use config::{
    AuthToken, DEFAULT_PORT, ENV_ALLOWED_HOSTS, ENV_ALLOWED_ORIGINS, ENV_BIND, ENV_TOKEN,
    ServerConfig, ServerConfigError,
};
pub use error::{ApiError, PROBLEM_CONTENT_TYPE, ProblemDetails};
pub use seams::{
    ApprovalGateway, ApprovalGatewayError, ApprovalResponse, ApprovalVerdict,
    InMemoryApprovalGateway, InMemoryRunController, RunControlError, RunController, SessionDeleter,
    TombstoneDeleter,
};
pub use server::{AdmissionRequest, AdmissionResponse, Server};
