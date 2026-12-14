//! The route table: the single source of truth for what the server exposes.
//!
//! The router, the per-route timeouts and the OpenAPI parity test are all
//! derived from [`table`], so a route cannot exist without being listed.

use std::time::Duration;

use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Request},
    handler::Handler,
    http::{Method, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{MethodFilter, MethodRouter, on},
};
use serde::Serialize;

use crate::{ApiError, Server, api, sse, ws};

/// Which time limit applies to a route.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RouteTimeout {
    /// [`ServerConfig::request_timeout`](crate::ServerConfig::request_timeout).
    Standard,
    /// [`ServerConfig::admission_timeout`](crate::ServerConfig::admission_timeout).
    Admission,
    /// Long-lived stream: only establishing it is bound by the standard limit.
    Streaming,
}

/// One registered `(method, path)` pair.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RouteInfo {
    pub method: &'static str,
    /// Path template in axum and OpenAPI syntax, e.g. `/v1/sessions/{session_id}`.
    pub path: &'static str,
    pub timeout: RouteTimeout,
}

struct Route {
    info: RouteInfo,
    handler: MethodRouter<Server>,
}

fn route<H, T>(method: Method, path: &'static str, timeout: RouteTimeout, handler: H) -> Route
where
    H: Handler<T, Server>,
    T: 'static,
{
    let (name, filter) = match method {
        Method::POST => ("POST", MethodFilter::POST),
        Method::DELETE => ("DELETE", MethodFilter::DELETE),
        Method::PUT => ("PUT", MethodFilter::PUT),
        Method::PATCH => ("PATCH", MethodFilter::PATCH),
        _ => ("GET", MethodFilter::GET),
    };
    Route { info: RouteInfo { method: name, path, timeout }, handler: on(filter, handler) }
}

fn table() -> Vec<Route> {
    use RouteTimeout::{Admission, Standard, Streaming};
    vec![
        route(Method::GET, "/v1/health", Standard, health),
        route(Method::GET, "/v1/version", Standard, version),
        route(Method::GET, "/v1/openapi.json", Standard, crate::openapi::document),
        route(Method::GET, "/v1/sessions", Standard, api::sessions::list),
        route(Method::POST, "/v1/sessions", Standard, api::sessions::create),
        route(Method::GET, "/v1/sessions/{session_id}", Standard, api::sessions::show),
        route(Method::DELETE, "/v1/sessions/{session_id}", Standard, api::sessions::delete),
        route(
            Method::GET,
            "/v1/sessions/{session_id}/messages",
            Standard,
            api::transcript::messages,
        ),
        route(Method::POST, "/v1/sessions/{session_id}/fork", Standard, api::transcript::fork),
        route(Method::GET, "/v1/sessions/{session_id}/export", Standard, api::transcript::export),
        route(Method::POST, "/v1/sessions/{session_id}/runs", Standard, api::runs::start),
        route(Method::GET, "/v1/sessions/{session_id}/runs/{run_id}", Standard, api::runs::show),
        route(
            Method::POST,
            "/v1/sessions/{session_id}/runs/{run_id}/cancel",
            Standard,
            api::runs::cancel,
        ),
        route(
            Method::POST,
            "/v1/sessions/{session_id}/runs/{run_id}/steer",
            Standard,
            api::control::steer,
        ),
        route(Method::GET, "/v1/sessions/{session_id}/approvals", Standard, api::control::pending),
        route(
            Method::POST,
            "/v1/sessions/{session_id}/approvals/{call_id}",
            Standard,
            api::control::respond,
        ),
        route(Method::POST, "/v1/sessions/{session_id}/admissions", Admission, api::runs::admit),
        route(Method::GET, "/v1/sessions/{session_id}/events", Standard, sse::session_events),
        route(Method::GET, "/v1/sessions/{session_id}/stream", Streaming, sse::session_stream),
        route(Method::GET, "/v1/events", Streaming, sse::global_stream),
        route(Method::GET, "/v1/ws", Streaming, ws::upgrade),
    ]
}

impl Server {
    /// Every `(method, path)` the router serves, in registration order.
    #[must_use]
    pub fn routes() -> Vec<RouteInfo> {
        table().into_iter().map(|route| route.info).collect()
    }

    /// Build the HTTP router. All public routes are rooted at `/v1`.
    pub fn router(&self) -> Router {
        let config = self.config();
        let mut router = Router::new();
        for Route { info, handler } in table() {
            let limit = match info.timeout {
                RouteTimeout::Admission => config.admission_timeout,
                RouteTimeout::Standard | RouteTimeout::Streaming => config.request_timeout,
            };
            let handler =
                handler.layer(middleware::from_fn(move |request: Request, next: Next| {
                    enforce_timeout(limit, request, next)
                }));
            router = router.route(info.path, handler);
        }
        router
            .fallback(not_found)
            .method_not_allowed_fallback(method_not_allowed)
            .layer(DefaultBodyLimit::max(config.max_body_bytes))
            // Outermost: nothing, not even a 404, is answered before the guard.
            .layer(middleware::from_fn_with_state(self.clone(), crate::security::guard))
            .with_state(self.clone())
    }
}

/// Bound the time to produce a response. Streaming bodies are not affected:
/// the limit covers only the handler, which returns as soon as the stream is set up.
async fn enforce_timeout(limit: Duration, request: Request, next: Next) -> Response {
    match tokio::time::timeout(limit, next.run(request)).await {
        Ok(response) => response,
        Err(_) => ApiError::new(
            StatusCode::GATEWAY_TIMEOUT,
            "request_timeout",
            "the request exceeded the server time limit",
        )
        .into_response(),
    }
}

#[derive(Serialize)]
struct HealthResponse {
    status: &'static str,
    version: &'static str,
}

async fn health() -> Json<HealthResponse> {
    Json(HealthResponse { status: "ok", version: env!("CARGO_PKG_VERSION") })
}

#[derive(Serialize)]
struct VersionResponse {
    name: &'static str,
    version: &'static str,
    api_version: &'static str,
    json_rpc: &'static str,
}

async fn version() -> Json<VersionResponse> {
    Json(VersionResponse {
        name: env!("CARGO_PKG_NAME"),
        version: env!("CARGO_PKG_VERSION"),
        api_version: "v1",
        json_rpc: "2.0",
    })
}

async fn not_found() -> ApiError {
    ApiError::not_found("route_not_found", "the requested route does not exist")
}

async fn method_not_allowed() -> ApiError {
    ApiError::new(
        StatusCode::METHOD_NOT_ALLOWED,
        "method_not_allowed",
        "the route does not support this HTTP method",
    )
}
