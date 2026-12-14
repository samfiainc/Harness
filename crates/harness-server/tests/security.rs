mod common;

use std::sync::Arc;

use axum::{
    body::Body,
    http::{Request, StatusCode},
};
use common::{Fixture, response_json, response_text};
use harness_provider::ScriptedProvider;
use harness_server::{AuthToken, ServerConfig};
use serde_json::json;
use tokio_tungstenite::{
    connect_async,
    tungstenite::{self, client::IntoClientRequest},
};

/// Assembled at runtime so no credential-looking literal lives in the source.
fn token() -> String {
    ["integration", "test", "bearer", "0123456789abcdef"].join("-")
}

fn fixture(config: ServerConfig) -> Fixture {
    Fixture::with_config(Arc::new(ScriptedProvider::default()), config)
}

fn get(uri: &str, headers: &[(&str, &str)]) -> Request<Body> {
    with_headers(Request::builder().uri(uri), headers).body(Body::empty()).unwrap()
}

fn with_headers(
    mut builder: axum::http::request::Builder,
    headers: &[(&str, &str)],
) -> axum::http::request::Builder {
    for (name, value) in headers {
        builder = builder.header(*name, *value);
    }
    builder
}

#[tokio::test]
async fn unknown_host_names_are_refused_to_stop_dns_rebinding() {
    let fixture = fixture(ServerConfig::default());
    for host in ["localhost", "localhost:4096", "LocalHost", "127.0.0.1:4096", "[::1]:4096"] {
        let response = fixture.send(get("/v1/health", &[("host", host)])).await;
        assert_eq!(response.status(), StatusCode::OK, "{host}");
    }
    // In-process and HTTP/1.0 clients that send no Host at all are not browsers.
    assert_eq!(fixture.send(get("/v1/health", &[])).await.status(), StatusCode::OK);

    for host in [
        "attacker.example",
        "attacker.example:4096",
        "localhost.attacker.example",
        "127.0.0.1.attacker.example",
        "0.0.0.0:4096",
        "192.168.1.10",
        "localhost:notaport",
        "",
    ] {
        for uri in ["/v1/health", "/v1/sessions", "/v1/does-not-exist"] {
            let response = fixture.send(get(uri, &[("host", host)])).await;
            let (status, error) = response_json(response).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{host} {uri}");
            assert_eq!(error["code"], "host_not_allowed", "{host} {uri}");
        }
    }

    let (status, error) = response_json(
        fixture
            .send(get("/v1/health", &[("host", "localhost"), ("host", "attacker.example")]))
            .await,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(error["code"], "invalid_host");

    // Absolute-form targets and HTTP/2 authorities are checked as well.
    let response = fixture.send(get("http://attacker.example/v1/health", &[])).await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let response = fixture.send(get("http://localhost:4096/v1/health", &[])).await;
    assert_eq!(response.status(), StatusCode::OK);
}

#[tokio::test]
async fn additional_host_names_must_be_configured() {
    let fixture = fixture(ServerConfig {
        allowed_hosts: vec!["Agent.Internal:8443".into()],
        ..ServerConfig::default()
    });
    for (host, expected) in [
        ("agent.internal", StatusCode::OK),
        ("AGENT.internal:9000", StatusCode::OK),
        ("localhost", StatusCode::OK),
        ("other.internal", StatusCode::FORBIDDEN),
    ] {
        let response = fixture.send(get("/v1/health", &[("host", host)])).await;
        assert_eq!(response.status(), expected, "{host}");
    }
}

#[tokio::test]
async fn browser_origins_are_refused_unless_allow_listed() {
    let fixture = fixture(ServerConfig::default());
    let session = fixture.create_session().await;
    for origin in
        ["https://attacker.example", "http://localhost:3000", "http://127.0.0.1:4096", "null", ""]
    {
        let response = fixture.send(get("/v1/sessions", &[("origin", origin)])).await;
        assert!(response.headers().get("access-control-allow-origin").is_none());
        let (status, error) = response_json(response).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{origin}");
        assert_eq!(error["code"], "origin_not_allowed", "{origin}");
    }

    // A drive-by form POST cannot start work: it never reaches the handler.
    let request = with_headers(
        Request::builder().method("POST").uri(format!("/v1/sessions/{}/fork", session.id)),
        &[("origin", "https://attacker.example")],
    )
    .body(Body::empty())
    .unwrap();
    assert_eq!(fixture.send(request).await.status(), StatusCode::FORBIDDEN);
    let (_, listing) = fixture.get("/v1/sessions").await;
    assert_eq!(listing["sessions"].as_array().unwrap().len(), 1, "nothing was forked");

    // Fetch metadata catches cross-site requests that omit Origin.
    for (site, expected) in [
        ("cross-site", StatusCode::FORBIDDEN),
        ("same-site", StatusCode::FORBIDDEN),
        ("same-origin", StatusCode::OK),
        ("none", StatusCode::OK),
    ] {
        let response = fixture.send(get("/v1/sessions", &[("sec-fetch-site", site)])).await;
        assert_eq!(response.status(), expected, "{site}");
    }

    // Preflights from unknown origins fail too, so the browser blocks the real request.
    let preflight = with_headers(
        Request::builder().method("OPTIONS").uri("/v1/sessions"),
        &[("origin", "https://attacker.example"), ("access-control-request-method", "POST")],
    )
    .body(Body::empty())
    .unwrap();
    assert_eq!(fixture.send(preflight).await.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn allow_listed_origins_get_cors_headers_and_preflight_answers() {
    let fixture = fixture(ServerConfig {
        allowed_origins: vec!["http://localhost:5173".into()],
        ..ServerConfig::default()
    });
    let origin = ("origin", "http://localhost:5173");

    let response = fixture.send(get("/v1/sessions", &[origin])).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["access-control-allow-origin"], "http://localhost:5173");
    assert_eq!(response.headers()["access-control-expose-headers"], "location, retry-after");
    assert_eq!(response.headers()["vary"], "origin");

    let preflight = with_headers(
        Request::builder().method("OPTIONS").uri("/v1/sessions"),
        &[origin, ("access-control-request-method", "POST")],
    )
    .body(Body::empty())
    .unwrap();
    let response = fixture.send(preflight).await;
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    assert_eq!(response.headers()["access-control-allow-origin"], "http://localhost:5173");
    assert_eq!(response.headers()["access-control-allow-methods"], "GET, POST, DELETE, OPTIONS");
    assert_eq!(
        response.headers()["access-control-allow-headers"],
        "authorization, content-type, last-event-id"
    );
    assert_eq!(response.headers()["access-control-max-age"], "600");

    // Errors are readable by the allowed origin as well.
    let response = fixture.send(get("/v1/nope", &[origin])).await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert_eq!(response.headers()["access-control-allow-origin"], "http://localhost:5173");

    // Other origins, including near misses, stay locked out.
    for other in
        ["http://localhost:5174", "https://localhost:5173", "http://localhost:5173.evil.example"]
    {
        let response = fixture.send(get("/v1/sessions", &[("origin", other)])).await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN, "{other}");
    }
}

#[tokio::test]
async fn every_response_is_hardened() {
    let fixture = fixture(ServerConfig::default());
    for uri in ["/v1/health", "/v1/nope"] {
        let response = fixture.send(get(uri, &[])).await;
        assert_eq!(response.headers()["x-content-type-options"], "nosniff", "{uri}");
        assert_eq!(response.headers()["cache-control"], "no-store", "{uri}");
    }
}

#[tokio::test]
async fn bearer_auth_guards_everything_but_health() {
    let secret = token();
    let fixture = fixture(ServerConfig {
        auth_token: Some(AuthToken::new(&secret).unwrap()),
        ..ServerConfig::default()
    });
    let bearer = format!("Bearer {secret}");

    assert_eq!(fixture.send(get("/v1/health", &[])).await.status(), StatusCode::OK);

    for uri in ["/v1/sessions", "/v1/version", "/v1/openapi.json", "/v1/events", "/v1/nope"] {
        let response = fixture.send(get(uri, &[])).await;
        assert_eq!(response.headers()["www-authenticate"], r#"Bearer realm="harness""#, "{uri}");
        assert_eq!(response.headers()["content-type"], "application/problem+json");
        let (status, error) = response_json(response).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{uri}");
        assert_eq!(error["code"], "unauthorized", "{uri}");
    }

    let wrong_values = [
        format!("Bearer {secret}x"),
        format!("Bearer {}", &secret[..secret.len() - 1]),
        format!("Bearer x{}", &secret[1..]),
        "Bearer".to_owned(),
        "Bearer ".to_owned(),
        format!("Basic {secret}"),
        secret.clone(),
    ];
    for value in &wrong_values {
        let response = fixture.send(get("/v1/sessions", &[("authorization", value)])).await;
        assert_eq!(
            response.headers()["www-authenticate"],
            r#"Bearer realm="harness", error="invalid_token""#
        );
        let (status, body) = response_text(response).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{value}");
        assert!(body.contains("invalid_token"), "{body}");
        assert!(!body.contains(&secret), "the configured token must never be echoed");
        assert!(
            !body.contains(value.as_str()) || value.len() < 8,
            "credentials must not be echoed"
        );
    }

    for value in [bearer.clone(), format!("bearer {secret}"), format!("BEARER  {secret} ")] {
        let response = fixture.send(get("/v1/sessions", &[("authorization", &value)])).await;
        assert_eq!(response.status(), StatusCode::OK, "{value}");
    }

    // Mutations are guarded exactly like reads.
    let unauthenticated = common::json_request("POST", "/v1/sessions", json!({"workspace": "/"}));
    assert_eq!(fixture.send(unauthenticated).await.status(), StatusCode::UNAUTHORIZED);
    assert!(fixture.store_is_empty().await);
}

#[tokio::test]
async fn the_websocket_accepts_header_or_subprotocol_tokens_and_checks_origin() {
    let secret = token();
    let fixture = fixture(ServerConfig {
        auth_token: Some(AuthToken::new(&secret).unwrap()),
        allowed_origins: vec!["http://localhost:5173".into()],
        ..ServerConfig::default()
    });
    let address = common::serve(fixture.app.clone()).await;
    let url = format!("ws://{address}/v1/ws");
    let status_of = |result: Result<_, tungstenite::Error>| match result {
        Ok(_) => 101,
        Err(tungstenite::Error::Http(response)) => response.status().as_u16(),
        Err(other) => panic!("unexpected handshake failure: {other}"),
    };

    assert_eq!(status_of(connect_async(&url).await), 401);

    let mut request = url.as_str().into_client_request().unwrap();
    request.headers_mut().insert("authorization", format!("Bearer {secret}").parse().unwrap());
    assert_eq!(status_of(connect_async(request).await), 101);

    // Browsers cannot set Authorization on upgrades; they offer the token as a subprotocol.
    let mut request = url.as_str().into_client_request().unwrap();
    request.headers_mut().insert(
        "sec-websocket-protocol",
        format!("harness.v1, harness.bearer.{secret}").parse().unwrap(),
    );
    request.headers_mut().insert("origin", "http://localhost:5173".parse().unwrap());
    let (_, response) = connect_async(request).await.unwrap();
    assert_eq!(response.headers()["sec-websocket-protocol"], "harness.v1");

    let mut request = url.as_str().into_client_request().unwrap();
    request
        .headers_mut()
        .insert("sec-websocket-protocol", "harness.v1, harness.bearer.wrong".parse().unwrap());
    assert_eq!(status_of(connect_async(request).await), 401);

    // A valid token does not excuse a hostile page: CORS does not protect WebSockets.
    let mut request = url.as_str().into_client_request().unwrap();
    request.headers_mut().insert("authorization", format!("Bearer {secret}").parse().unwrap());
    request.headers_mut().insert("origin", "https://attacker.example".parse().unwrap());
    assert_eq!(status_of(connect_async(request).await), 403);

    // The subprotocol token is only honoured on the WebSocket route.
    let response = fixture
        .send(get(
            "/v1/sessions",
            &[("sec-websocket-protocol", &format!("harness.bearer.{secret}"))],
        ))
        .await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}
