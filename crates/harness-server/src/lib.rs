//! Headless remote-control API for the Harness runtime.
//!
//! [`Server::router`] exposes a versioned REST surface under `/v1`, durable
//! event replay, resumable server-sent event streams and a JSON-RPC 2.0
//! WebSocket over one [`harness_runtime::Agent`]. [`Server::bind`] and
//! [`Server::serve`] add listening and graceful shutdown.
//!
//! * Every failure is an RFC 9457 problem document ([`ApiError`]) with a
//!   stable `code`.
//! * The server binds loopback, validates `Host` and `Origin`, and can require
//!   a bearer token ([`ServerConfig`]).
//! * Capabilities the runtime does not expose yet are reached through the
//!   [`ApprovalGateway`], [`RunController`] and [`SessionDeleter`] seams.
//!
//! The crate README is the route reference with curl examples, and
//! [`OPENAPI_JSON`] is the machine-readable contract.
//!
//! ```no_run
//! use std::sync::Arc;
//!
//! use harness_core::RuntimeConfig;
//! use harness_provider::ScriptedProvider;
//! use harness_runtime::{Agent, MemoryStore};
//! use harness_server::{Server, ServerConfig};
//! use harness_tools::ToolRegistry;
//!
//! # async fn run() -> Result<(), Box<dyn std::error::Error>> {
//! let agent = Agent::new(
//!     Arc::new(ScriptedProvider::text("hello")),
//!     Arc::new(MemoryStore::new()),
//!     ToolRegistry::new(),
//!     RuntimeConfig::default(),
//! );
//!
//! // Defaults overlaid with HARNESS_SERVER_* environment variables.
//! let server = Server::with_config(agent, ServerConfig::from_env()?)?;
//! let handle = server.bind().await?;
//! println!("listening on {}", handle.url());
//!
//! tokio::signal::ctrl_c().await?;
//! let report = handle.shutdown().await?;
//! println!("cancelled {} run(s)", report.cancelled_runs);
//! # Ok(())
//! # }
//! ```

#![forbid(unsafe_code)]

mod api;
mod config;
mod error;
mod feed;
mod openapi;
mod routes;
mod runs;
mod seams;
mod security;
mod serve;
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
    ApprovalGateway, ApprovalGatewayError, ApprovalResponse, ApprovalVerdict, GatewayApprovals,
    InMemoryApprovalGateway, InMemoryRunController, RunControlError, RunController, SessionDeleter,
    SteeringController, StoreDeleter, TombstoneDeleter,
};
pub use security::WS_BEARER_PROTOCOL_PREFIX;
pub use serve::{ServeError, ServerHandle, ShutdownReport};
pub use server::{Server, ServerBuilder};
pub use ws::WS_PROTOCOL;
