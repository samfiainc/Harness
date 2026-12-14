//! Versioned HTTP APIs over the durable Harness runtime.
//!
//! [`Server::router`] exposes health and session resources under `/v1`, accepts
//! prompts at `/v1/sessions/{id}/admissions`, and streams durable events from
//! `/v1/sessions/{id}/events`. SSE event IDs are per-session sequence numbers.
//! Clients can resume with `?after={sequence}` or `Last-Event-ID`; unavailable
//! cursors return a structured `resync_required` error, while live stream gaps
//! produce an SSE `resync` notification followed by durable replay.

#![forbid(unsafe_code)]
// Scaffolding for the v1 API lands over several commits; removed once every piece is wired.
#![allow(dead_code)]

mod api;
mod config;
mod error;
mod events;
mod routes;
mod runs;
mod seams;
mod server;

pub use api::runs::{AdmissionRequest, AdmissionResponse};
pub use config::{
    AuthToken, DEFAULT_PORT, ENV_ALLOWED_HOSTS, ENV_ALLOWED_ORIGINS, ENV_BIND, ENV_TOKEN,
    ServerConfig, ServerConfigError,
};
pub use error::{ApiError, PROBLEM_CONTENT_TYPE, ProblemDetails};
pub use routes::{RouteInfo, RouteTimeout};
pub use runs::{RunStatus, RunView};
pub use seams::{
    ApprovalGateway, ApprovalGatewayError, ApprovalResponse, ApprovalVerdict,
    InMemoryApprovalGateway, InMemoryRunController, RunControlError, RunController, SessionDeleter,
    TombstoneDeleter,
};
pub use server::{Server, ServerBuilder};
