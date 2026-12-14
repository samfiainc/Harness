//! The request guard: `Host` and `Origin` validation, CORS and bearer auth.
//!
//! A local agent server is reachable from every web page the user visits.
//! Two browser-borne attacks matter:
//!
//! * **DNS rebinding** – a hostile site re-points its own name at 127.0.0.1
//!   and then talks to the server "same-origin". The browser still sends the
//!   attacker's name in `Host`, so only known host names are accepted.
//! * **Drive-by cross-origin requests** – a page fires requests (including
//!   WebSocket upgrades, which CORS does not cover) at `localhost`. Browsers
//!   label these with `Origin` and `Sec-Fetch-Site`; anything not on the
//!   allow-list is refused before it reaches a handler.
//!
//! Non-browser clients (CLIs, IDE extensions, CI) send neither header and are
//! unaffected; they are authenticated by the optional bearer token.

use axum::{
    extract::{Request, State},
    http::{
        HeaderMap, HeaderValue, Method, StatusCode, Uri,
        header::{
            ACCESS_CONTROL_ALLOW_HEADERS, ACCESS_CONTROL_ALLOW_METHODS,
            ACCESS_CONTROL_ALLOW_ORIGIN, ACCESS_CONTROL_EXPOSE_HEADERS, ACCESS_CONTROL_MAX_AGE,
            ACCESS_CONTROL_REQUEST_METHOD, AUTHORIZATION, CACHE_CONTROL, CONTENT_TYPE, HOST,
            ORIGIN, SEC_WEBSOCKET_PROTOCOL, VARY, WWW_AUTHENTICATE, X_CONTENT_TYPE_OPTIONS,
        },
    },
    middleware::Next,
    response::{IntoResponse, Response},
};

use crate::{
    ApiError, AuthToken, Server, ServerConfig,
    config::{normalize_host, normalize_origin},
};

/// Prefix of the WebSocket subprotocol that carries a bearer token, for
/// browser clients that cannot set an `Authorization` header on upgrades.
pub const WS_BEARER_PROTOCOL_PREFIX: &str = "harness.bearer.";

const LOOPBACK_HOSTS: [&str; 3] = ["localhost", "127.0.0.1", "[::1]"];
const HEALTH_PATH: &str = "/v1/health";
const WS_PATH: &str = "/v1/ws";
const CORS_METHODS: &str = "GET, POST, DELETE, OPTIONS";
const CORS_HEADERS: &str = "authorization, content-type, last-event-id";
const CORS_EXPOSED: &str = "location, retry-after";
const CORS_MAX_AGE_SECS: &str = "600";

pub(crate) async fn guard(State(server): State<Server>, request: Request, next: Next) -> Response {
    let config = server.config();
    let origin = match check(config, &request) {
        Ok(origin) => origin,
        Err(error) => return harden(error.into_response(), None),
    };

    let preflight = request.method() == Method::OPTIONS
        && origin.is_some()
        && request.headers().contains_key(ACCESS_CONTROL_REQUEST_METHOD);
    if preflight {
        // Preflights never carry credentials, so they are answered before auth.
        let mut response = StatusCode::NO_CONTENT.into_response();
        let headers = response.headers_mut();
        headers.insert(ACCESS_CONTROL_ALLOW_METHODS, HeaderValue::from_static(CORS_METHODS));
        headers.insert(ACCESS_CONTROL_ALLOW_HEADERS, HeaderValue::from_static(CORS_HEADERS));
        headers.insert(ACCESS_CONTROL_MAX_AGE, HeaderValue::from_static(CORS_MAX_AGE_SECS));
        return harden(response, origin);
    }

    if let Some(token) = &config.auth_token {
        if let Err(error) = authenticate(token, &request) {
            return harden(error.into_response(), origin);
        }
    }
    harden(next.run(request).await, origin)
}

/// Validate `Host` and `Origin`. Returns the allowed origin to echo in CORS
/// headers, if the request came from one.
fn check(config: &ServerConfig, request: &Request) -> Result<Option<HeaderValue>, ApiError> {
    check_host(config, request.headers(), request.uri())?;
    check_origin(config, request.headers())
}

fn host_allowed(config: &ServerConfig, value: &str) -> bool {
    normalize_host(value).is_some_and(|host| {
        LOOPBACK_HOSTS.contains(&host.as_str()) || config.allowed_hosts.contains(&host)
    })
}

fn check_host(config: &ServerConfig, headers: &HeaderMap, uri: &Uri) -> Result<(), ApiError> {
    let forbidden = || {
        ApiError::new(
            StatusCode::FORBIDDEN,
            "host_not_allowed",
            "the Host header does not name this server; add the name to allowed_hosts if it should",
        )
    };
    let mut hosts = headers.get_all(HOST).iter();
    let host = hosts.next();
    if hosts.next().is_some() {
        return Err(ApiError::bad_request("invalid_host", "multiple Host headers are not allowed"));
    }
    // A request without any host information cannot come from a browser, so it
    // cannot be a rebinding attempt; HTTP/1.0 clients and in-process callers
    // legitimately omit it.
    if let Some(host) = host {
        let host = host.to_str().map_err(|_| forbidden())?;
        if !host_allowed(config, host) {
            return Err(forbidden());
        }
    }
    // HTTP/2 `:authority` and absolute-form request targets.
    if let Some(authority) = uri.authority() {
        if !host_allowed(config, authority.as_str()) {
            return Err(forbidden());
        }
    }
    Ok(())
}

fn check_origin(
    config: &ServerConfig,
    headers: &HeaderMap,
) -> Result<Option<HeaderValue>, ApiError> {
    let forbidden = || {
        ApiError::new(
            StatusCode::FORBIDDEN,
            "origin_not_allowed",
            "cross-origin browser requests are only accepted from origins in allowed_origins",
        )
    };
    let mut origins = headers.get_all(ORIGIN).iter();
    let origin = origins.next();
    if origins.next().is_some() {
        return Err(forbidden());
    }
    if let Some(origin) = origin {
        let allowed = origin
            .to_str()
            .ok()
            .and_then(normalize_origin)
            .is_some_and(|origin| config.allowed_origins.contains(&origin));
        return if allowed { Ok(Some(origin.clone())) } else { Err(forbidden()) };
    }
    // No Origin: browsers omit it on some "simple" cross-site GETs, but still
    // disclose the relationship through fetch metadata.
    let cross_site = headers
        .get("sec-fetch-site")
        .and_then(|value| value.to_str().ok())
        .is_some_and(|site| !matches!(site.trim(), "same-origin" | "none"));
    if cross_site { Err(forbidden()) } else { Ok(None) }
}

fn authenticate(token: &AuthToken, request: &Request) -> Result<(), ApiError> {
    if request.uri().path() == HEALTH_PATH && request.method() == Method::GET {
        return Ok(());
    }
    let presented = bearer_credentials(request.headers()).or_else(|| {
        (request.uri().path() == WS_PATH)
            .then(|| websocket_protocol_token(request.headers()))
            .flatten()
    });
    match presented {
        Some(candidate) if token.verify(candidate) => Ok(()),
        Some(_) => Err(ApiError::new(
            StatusCode::UNAUTHORIZED,
            "invalid_token",
            "the bearer token was not accepted",
        )
        .with_header(
            WWW_AUTHENTICATE,
            HeaderValue::from_static(r#"Bearer realm="harness", error="invalid_token""#),
        )),
        None => Err(ApiError::new(
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            "this server requires an Authorization: Bearer token",
        )
        .with_header(WWW_AUTHENTICATE, HeaderValue::from_static(r#"Bearer realm="harness""#))),
    }
}

/// The credentials of an `Authorization: Bearer ...` header, if one is present.
/// A header with another scheme yields an empty credential, which never verifies.
fn bearer_credentials(headers: &HeaderMap) -> Option<&[u8]> {
    let value = headers.get(AUTHORIZATION)?.as_bytes();
    let split = value.iter().position(|byte| *byte == b' ').unwrap_or(value.len());
    let (scheme, rest) = value.split_at(split);
    if scheme.eq_ignore_ascii_case(b"bearer") { Some(rest.trim_ascii()) } else { Some(&[]) }
}

fn websocket_protocol_token(headers: &HeaderMap) -> Option<&[u8]> {
    headers
        .get_all(SEC_WEBSOCKET_PROTOCOL)
        .iter()
        .flat_map(|value| value.as_bytes().split(|byte| *byte == b','))
        .find_map(|protocol| {
            protocol.trim_ascii().strip_prefix(WS_BEARER_PROTOCOL_PREFIX.as_bytes())
        })
}

/// Replace any error the framework produced on its own (for example an
/// extractor rejection) with a problem document, so clients only ever have
/// to understand one error shape. The original body is logged, not forwarded.
fn normalize(response: Response) -> Response {
    let status = response.status();
    let is_problem = response
        .headers()
        .get(CONTENT_TYPE)
        .is_some_and(|value| value.as_bytes() == crate::PROBLEM_CONTENT_TYPE.as_bytes());
    if is_problem || !(status.is_client_error() || status.is_server_error()) {
        return response;
    }
    let (code, detail) = match status {
        StatusCode::NOT_FOUND => ("route_not_found", "the requested route does not exist"),
        StatusCode::METHOD_NOT_ALLOWED => {
            ("method_not_allowed", "the route does not support this HTTP method")
        }
        StatusCode::PAYLOAD_TOO_LARGE => {
            ("payload_too_large", "the request body exceeds the configured limit")
        }
        StatusCode::UNSUPPORTED_MEDIA_TYPE => {
            ("unsupported_media_type", "the request body must be application/json")
        }
        StatusCode::REQUEST_TIMEOUT | StatusCode::GATEWAY_TIMEOUT => {
            ("request_timeout", "the request exceeded the server time limit")
        }
        status if status.is_client_error() => ("bad_request", "the request could not be processed"),
        _ => ("internal_error", "the server could not complete the request"),
    };
    tracing::debug!(%status, code, "normalised a non-problem error response");
    ApiError::new(status, code, detail).into_response()
}

/// Add CORS headers for an allowed origin and conservative defaults to every response.
fn harden(response: Response, origin: Option<HeaderValue>) -> Response {
    let mut response = normalize(response);
    let headers = response.headers_mut();
    headers.insert(X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    if !headers.contains_key(CACHE_CONTROL) {
        headers.insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    }
    // Responses differ by origin whether or not this one carried the header.
    headers.append(VARY, HeaderValue::from_static("origin"));
    if let Some(origin) = origin {
        headers.insert(ACCESS_CONTROL_ALLOW_ORIGIN, origin);
        headers.insert(ACCESS_CONTROL_EXPOSE_HEADERS, HeaderValue::from_static(CORS_EXPOSED));
    }
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(pairs: &[(&'static str, &str)]) -> HeaderMap {
        let mut map = HeaderMap::new();
        for (name, value) in pairs {
            map.append(*name, HeaderValue::from_str(value).unwrap());
        }
        map
    }

    #[test]
    fn bearer_credentials_are_extracted_case_insensitively() {
        let get = |value: &str| {
            bearer_credentials(&headers(&[("authorization", value)])).map(<[u8]>::to_vec)
        };
        assert_eq!(get("Bearer abc"), Some(b"abc".to_vec()));
        assert_eq!(get("bearer   abc  "), Some(b"abc".to_vec()));
        assert_eq!(get("BEARER abc"), Some(b"abc".to_vec()));
        assert_eq!(get("Bearer"), Some(Vec::new()));
        assert_eq!(get("Basic abc"), Some(Vec::new()));
        assert_eq!(get("Bearerabc"), Some(Vec::new()));
        assert_eq!(bearer_credentials(&HeaderMap::new()), None);
    }

    #[test]
    fn websocket_tokens_are_read_from_the_offered_subprotocols() {
        let offered = headers(&[("sec-websocket-protocol", "harness.v1, harness.bearer.tok123")]);
        assert_eq!(websocket_protocol_token(&offered), Some(&b"tok123"[..]));
        let split = headers(&[
            ("sec-websocket-protocol", "harness.v1"),
            ("sec-websocket-protocol", "harness.bearer.tok456"),
        ]);
        assert_eq!(websocket_protocol_token(&split), Some(&b"tok456"[..]));
        let none = headers(&[("sec-websocket-protocol", "harness.v1")]);
        assert_eq!(websocket_protocol_token(&none), None);
    }

    #[test]
    fn framework_errors_are_normalised_into_problems() {
        for (status, code) in [
            (StatusCode::BAD_REQUEST, "bad_request"),
            (StatusCode::NOT_FOUND, "route_not_found"),
            (StatusCode::METHOD_NOT_ALLOWED, "method_not_allowed"),
            (StatusCode::PAYLOAD_TOO_LARGE, "payload_too_large"),
            (StatusCode::IM_A_TEAPOT, "bad_request"),
            (StatusCode::INTERNAL_SERVER_ERROR, "internal_error"),
            (StatusCode::BAD_GATEWAY, "internal_error"),
        ] {
            let leaked = "internal detail that must not be forwarded";
            let response = normalize((status, leaked).into_response());
            assert_eq!(response.status(), status);
            assert_eq!(response.headers()[CONTENT_TYPE], crate::PROBLEM_CONTENT_TYPE);
            let error = ApiError::new(status, code, "");
            assert_eq!(error.code(), code);
        }
        // Successful responses and existing problems pass through untouched.
        let ok = normalize((StatusCode::OK, "fine").into_response());
        assert_eq!(ok.headers()[CONTENT_TYPE], "text/plain; charset=utf-8");
        let problem = ApiError::conflict("session_busy", "busy").into_response();
        assert_eq!(normalize(problem).status(), StatusCode::CONFLICT);
    }

    #[test]
    fn only_loopback_and_configured_hosts_are_accepted() {
        let config =
            ServerConfig { allowed_hosts: vec!["dev.internal".into()], ..Default::default() };
        for ok in ["localhost", "LOCALHOST:4096", "127.0.0.1:1", "[::1]:4096", "dev.internal:8443"]
        {
            assert!(host_allowed(&config, ok), "{ok}");
        }
        for bad in [
            "evil.example",
            "localhost.evil.example",
            "127.0.0.1.evil.example",
            "evil.example:4096",
            "0.0.0.0",
            "127.0.0.2",
            "localhost@evil.example",
            "",
        ] {
            assert!(!host_allowed(&config, bad), "{bad}");
        }
    }
}
