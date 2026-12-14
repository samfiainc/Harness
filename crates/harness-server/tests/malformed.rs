//! Hostile and malformed input: whatever arrives, the server must answer with
//! a problem document (never a panic, an empty error or a non-JSON 5xx).

mod common;

use std::sync::Arc;

use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode, header::CONTENT_TYPE},
};
use common::{Fixture, response_text};
use harness_core::SessionId;
use harness_provider::ScriptedProvider;
use harness_runtime::SessionStore;
use harness_server::{Server, ServerConfig};
use serde_json::Value;
use tower::ServiceExt;

/// Deterministic xorshift generator: the corpus is identical on every run.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, bound: usize) -> usize {
        (self.next() % bound as u64) as usize
    }

    fn pick<'a, T: ?Sized>(&mut self, items: &[&'a T]) -> &'a T {
        items[self.below(items.len())]
    }

    fn bytes(&mut self, max: usize) -> Vec<u8> {
        let length = self.below(max + 1);
        (0..length).map(|_| self.next() as u8).collect()
    }
}

/// Send a request and check the universal error contract.
async fn probe(app: &Router, request: Request<Body>, context: &str) -> (StatusCode, Option<Value>) {
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let content_type = response
        .headers()
        .get(CONTENT_TYPE)
        .map(|value| value.to_str().unwrap().to_owned())
        .unwrap_or_default();
    if content_type.starts_with("text/event-stream") {
        return (status, None);
    }
    let (_, body) = response_text(response).await;
    assert_ne!(status, StatusCode::INTERNAL_SERVER_ERROR, "{context}: {body}");
    if status.is_client_error() || status.is_server_error() {
        assert_eq!(content_type, "application/problem+json", "{context}: {body}");
        let problem: Value = serde_json::from_str(&body)
            .unwrap_or_else(|error| panic!("{context}: body is not JSON ({error}): {body:?}"));
        let code = problem["code"].as_str().unwrap_or_else(|| panic!("{context}: no code"));
        assert!(!code.is_empty() && code.bytes().all(|b| b.is_ascii_lowercase() || b == b'_'));
        assert_eq!(problem["status"], status.as_u16(), "{context}");
        assert_eq!(problem["type"], format!("urn:harness:problem:{code}"), "{context}");
        assert!(problem["title"].is_string() && problem["detail"].is_string(), "{context}");
        return (status, Some(problem));
    }
    (status, None)
}

const BODIES: [&str; 22] = [
    "",
    " ",
    "null",
    "true",
    "0",
    "-1e999",
    "\"\"",
    "[]",
    "{}",
    "{",
    "}",
    "{\"prompt\":",
    "{\"prompt\":null}",
    "{\"prompt\":[]}",
    "{\"prompt\":{\"a\":1}}",
    "{\"prompt\":\"ok\",\"prompt\":\"dup\"}",
    "{\"workspace\":\"\"}",
    "{\"workspace\":\"\\u0000\"}",
    "{\"workspace\":\"../../../../etc\"}",
    "{\"decision\":\"approve\",\"reason\":42}",
    "{\"message\":\"\\ud83d\"}",
    "\u{feff}{\"prompt\":\"bom\"}",
];

const SEGMENTS: [&str; 18] = [
    "x",
    "0",
    "-1",
    "null",
    "..",
    "%2e%2e",
    "%00",
    "%ff",
    "%",
    "ses_",
    "ses_zzzz",
    "00000000-0000-0000-0000-000000000000",
    "ses_00000000000000000000000000000000",
    "{session_id}",
    "a b",
    "\u{202e}",
    "'; DROP TABLE sessions;--",
    "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
];

const QUERIES: [&str; 16] = [
    "",
    "?",
    "?limit=",
    "?limit=-1",
    "?limit=1e9",
    "?limit=18446744073709551616",
    "?limit=1&limit=2",
    "?cursor=%00",
    "?cursor=1.2.3",
    "?after=-0",
    "?after=18446744073709551615",
    "?after=%F0%9F%92%A5",
    "?format=",
    "?include_events=1",
    "?status=%22idle%22",
    "?workspace=%2F..%2F..&status=",
];

fn encode(segment: &str) -> String {
    // Keep already-encoded probes as they are; escape what a URI cannot carry.
    segment
        .bytes()
        .map(|byte| match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'%' | b'{' | b'}' => {
                (byte as char).to_string()
            }
            other => format!("%{other:02X}"),
        })
        .collect()
}

#[tokio::test]
async fn every_route_survives_malformed_ids_queries_and_bodies() {
    let fixture = Fixture::new(Arc::new(ScriptedProvider::default()));
    let existing = fixture.create_session().await.id.to_string();
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    let mut requests = 0;

    for route in Server::routes() {
        // The WebSocket and stream routes are exercised through their own suites;
        // here they still must reject plain malformed requests cleanly.
        for round in 0..40 {
            let session =
                if round % 3 == 0 { existing.clone() } else { encode(rng.pick(&SEGMENTS)) };
            let path = route
                .path
                .replace("{session_id}", &session)
                .replace("{run_id}", &encode(rng.pick(&SEGMENTS)))
                .replace("{call_id}", &encode(rng.pick(&SEGMENTS)));
            let uri = format!("{path}{}", rng.pick(&QUERIES));
            let Ok(uri) = uri.parse::<axum::http::Uri>() else { continue };

            let mut builder = Request::builder().method(route.method).uri(uri.clone());
            if rng.below(4) != 0 {
                let content_type = rng.pick(&[
                    "application/json",
                    "text/plain",
                    "application/json; charset=x",
                    "",
                ]);
                builder = builder.header(CONTENT_TYPE, content_type);
            }
            if rng.below(3) == 0 {
                builder =
                    builder.header("last-event-id", rng.pick(&["", "-1", "x", "1e3", "999999"]));
            }
            let body = match rng.below(3) {
                0 => Body::from(rng.pick(&BODIES)),
                1 => Body::from(rng.bytes(96)),
                _ => Body::empty(),
            };
            let context = format!("{} {uri}", route.method);
            probe(&fixture.app, builder.body(body).unwrap(), &context).await;
            requests += 1;
        }
    }
    assert!(requests > 700, "only {requests} requests were generated");

    // The server is still fully functional afterwards.
    let (status, health) = fixture.get("/v1/health").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(health["status"], "ok");
    // (The fuzzed session itself may legitimately have been deleted by a DELETE probe.)
    let (status, created) =
        fixture.post("/v1/sessions", serde_json::json!({"workspace": fixture.workspace()})).await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let (status, _) =
        fixture.get(&format!("/v1/sessions/{}", created["id"].as_str().unwrap())).await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn undecodable_path_segments_are_problems_not_plain_text() {
    let fixture = Fixture::new(Arc::new(ScriptedProvider::default()));
    for uri in ["/v1/sessions/%ff", "/v1/sessions/%ff/runs/%fe", "/v1/sessions/%c3%28/stream"] {
        let request = Request::builder().uri(uri).body(Body::empty()).unwrap();
        let (status, problem) = probe(&fixture.app, request, uri).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{uri}");
        assert_eq!(problem.unwrap()["code"], "invalid_path", "{uri}");
    }
}

#[tokio::test]
async fn hostile_headers_are_rejected_as_problems() {
    let fixture = Fixture::new(Arc::new(ScriptedProvider::default()));
    let cases: [(&str, &[u8]); 12] = [
        ("host", b"\xff\xfe"),
        ("host", &[b'a'; 600]),
        ("host", b"[::1"),
        ("host", b"localhost:99999"),
        ("origin", b"\xff"),
        ("origin", b"javascript:alert(1)"),
        ("origin", b"http://localhost:4096/path"),
        ("sec-fetch-site", b"\xff"),
        ("sec-fetch-site", b"cross-site"),
        ("authorization", b"\xff\xff"),
        ("last-event-id", b"\xff"),
        ("accept", b"\xff"),
    ];
    for (name, value) in cases {
        let request = Request::builder()
            .uri(format!("/v1/sessions/{}/stream", SessionId::new()))
            .header(name, axum::http::HeaderValue::from_bytes(value).unwrap())
            .body(Body::empty())
            .unwrap();
        let (status, problem) = probe(&fixture.app, request, name).await;
        assert!(status.is_client_error(), "{name}: {status}");
        assert!(problem.is_some());
    }
}

#[tokio::test]
async fn oversized_bodies_are_cut_off_at_the_configured_limit() {
    let fixture = Fixture::with_config(
        Arc::new(ScriptedProvider::default()),
        ServerConfig { max_body_bytes: 1024, ..ServerConfig::default() },
    );
    let session = fixture.create_session().await;
    let huge = format!(r#"{{"prompt":"{}"}}"#, "a".repeat(64 * 1024));
    for (method, uri) in [
        ("POST", "/v1/sessions".to_owned()),
        ("POST", format!("/v1/sessions/{}/runs", session.id)),
        ("POST", format!("/v1/sessions/{}/admissions", session.id)),
        ("POST", format!("/v1/sessions/{}/approvals/call_1", session.id)),
    ] {
        let request = Request::builder()
            .method(method)
            .uri(&uri)
            .header(CONTENT_TYPE, "application/json")
            .body(Body::from(huge.clone()))
            .unwrap();
        let (status, problem) = probe(&fixture.app, request, &uri).await;
        assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE, "{uri}");
        assert_eq!(problem.unwrap()["code"], "payload_too_large");
    }
    // No run was started by any of the rejected requests.
    assert_eq!(fixture.store.events(session.id).await.unwrap().len(), 1);
}

#[tokio::test]
async fn deeply_nested_json_is_rejected_without_exhausting_the_stack() {
    let fixture = Fixture::new(Arc::new(ScriptedProvider::default()));
    let nested = format!("{}{}", "[".repeat(20_000), "]".repeat(20_000));
    let request = Request::builder()
        .method("POST")
        .uri("/v1/sessions")
        .header(CONTENT_TYPE, "application/json")
        .body(Body::from(nested))
        .unwrap();
    let (status, problem) = probe(&fixture.app, request, "nested").await;
    assert!(status.is_client_error());
    assert!(problem.is_some());
}
