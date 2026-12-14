mod common;

use std::sync::Arc;

use axum::http::{StatusCode, header::CONTENT_TYPE};
use common::{Fixture, request, response_json};
use harness_core::{RunId, SessionId};
use harness_provider::ScriptedProvider;
use harness_server::{OPENAPI_JSON, Server};
use serde_json::Value;

#[tokio::test]
async fn the_document_is_served_verbatim_as_json() {
    let fixture = Fixture::new(Arc::new(ScriptedProvider::default()));
    let response = fixture.send(request("GET", "/v1/openapi.json")).await;
    assert_eq!(response.headers()[CONTENT_TYPE], "application/json");
    let (status, served) = response_json(response).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(served, serde_json::from_str::<Value>(OPENAPI_JSON).unwrap());
    assert_eq!(served["openapi"], "3.1.0");
}

fn concrete(path: &str) -> String {
    path.replace("{session_id}", &SessionId::new().to_string())
        .replace("{run_id}", &RunId::new().to_string())
        .replace("{call_id}", "call_1")
}

/// The route table is what the OpenAPI parity test compares against, so prove
/// the table itself matches what the router actually serves.
#[tokio::test]
async fn every_listed_route_is_served_and_nothing_else_is() {
    let fixture = Fixture::new(Arc::new(ScriptedProvider::default()));
    let routes = Server::routes();
    assert!(routes.len() >= 20);

    for route in &routes {
        let uri = concrete(route.path);
        let response = fixture.send(request(route.method, &uri)).await;
        let status = response.status();
        assert_ne!(status, StatusCode::METHOD_NOT_ALLOWED, "{} {uri}", route.method);
        if status == StatusCode::NOT_FOUND {
            let (_, problem) = response_json(response).await;
            assert_ne!(problem["code"], "route_not_found", "{} {uri} is not routed", route.method);
        }
    }

    // Methods the table does not list for a path are refused by the router.
    for route in &routes {
        for method in ["GET", "POST", "DELETE", "PUT", "PATCH"] {
            let listed =
                routes.iter().any(|other| other.path == route.path && other.method == method);
            if listed {
                continue;
            }
            let uri = concrete(route.path);
            let (status, problem) = response_json(fixture.send(request(method, &uri)).await).await;
            assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED, "{method} {uri}");
            assert_eq!(problem["code"], "method_not_allowed");
        }
    }

    for uri in ["/", "/v1", "/v1/", "/health", "/sessions", "/v2/health", "/v1/sessions/x/unknown"]
    {
        let (status, problem) = response_json(fixture.send(request("GET", uri)).await).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{uri}");
        assert_eq!(problem["code"], "route_not_found", "{uri}");
    }
}
