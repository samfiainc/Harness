//! Headless remote-control API for the Harness runtime.
//!
//! [`Server::router`] exposes a versioned REST surface under `/v1`, durable
//! event replay, resumable server-sent event streams and a JSON-RPC WebSocket.
//! See the crate README for the route reference and `openapi.json` for the
//! machine-readable contract.

#![forbid(unsafe_code)]
// Scaffolding for the v1 API lands over several commits; removed once every piece is wired.
#![allow(dead_code)]

mod api;
mod config;
mod error;
mod feed;
mod openapi;
mod routes;
mod runs;
mod seams;
mod security;
mod server;
mod sse;
mod ws;

pub use api::runs::{AdmissionRequest, AdmissionResponse};
pub use config::{
    AuthToken, DEFAULT_PORT, ENV_ALLOWED_HOSTS, ENV_ALLOWED_ORIGINS, ENV_BIND, ENV_TOKEN,
    ServerConfig, ServerConfigError,
};
pub use error::{ApiError, PROBLEM_CONTENT_TYPE, ProblemDetails};
pub use openapi::OPENAPI_JSON;
pub use routes::{RouteInfo, RouteTimeout};
pub use runs::{RunStatus, RunView};
pub use seams::{
    ApprovalGateway, ApprovalGatewayError, ApprovalResponse, ApprovalVerdict,
    InMemoryApprovalGateway, InMemoryRunController, RunControlError, RunController, SessionDeleter,
    TombstoneDeleter,
};
pub use security::WS_BEARER_PROTOCOL_PREFIX;
pub use server::{Server, ServerBuilder};
pub use ws::WS_PROTOCOL;
