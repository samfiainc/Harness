//! The hand-maintained OpenAPI 3.1 description served at `/v1/openapi.json`.
//!
//! `openapi.json` at the crate root is the source of truth for clients. The
//! tests below keep it honest: every route in the table must be described and
//! every described operation must be a registered route.

use axum::{
    http::{HeaderValue, header::CONTENT_TYPE},
    response::{IntoResponse, Response},
};

/// The OpenAPI document, exactly as served.
pub const OPENAPI_JSON: &str = include_str!("../openapi.json");

pub(crate) async fn document() -> Response {
    let mut response = OPENAPI_JSON.into_response();
    response.headers_mut().insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    response
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use serde_json::Value;

    use super::*;
    use crate::Server;

    const METHODS: [&str; 8] =
        ["get", "put", "post", "delete", "options", "head", "patch", "trace"];

    fn document() -> Value {
        serde_json::from_str(OPENAPI_JSON).expect("openapi.json must be valid JSON")
    }

    fn documented_operations(document: &Value) -> BTreeSet<(String, String)> {
        let mut operations = BTreeSet::new();
        for (path, item) in document["paths"].as_object().unwrap() {
            for (key, _) in item.as_object().unwrap() {
                assert!(
                    METHODS.contains(&key.as_str()) || key == "parameters",
                    "unexpected key {key} under {path}"
                );
                if METHODS.contains(&key.as_str()) {
                    operations.insert((key.to_uppercase(), path.clone()));
                }
            }
        }
        operations
    }

    #[test]
    fn the_document_and_the_route_table_describe_the_same_operations() {
        let registered: BTreeSet<(String, String)> = Server::routes()
            .into_iter()
            .map(|route| (route.method.to_owned(), route.path.to_owned()))
            .collect();
        assert_eq!(registered.len(), Server::routes().len(), "route table has duplicates");
        let documented = documented_operations(&document());

        let undocumented: Vec<_> = registered.difference(&documented).collect();
        let unregistered: Vec<_> = documented.difference(&registered).collect();
        assert!(undocumented.is_empty(), "routes missing from openapi.json: {undocumented:?}");
        assert!(unregistered.is_empty(), "openapi.json describes unknown routes: {unregistered:?}");
    }

    #[test]
    fn it_is_openapi_3_1_with_the_crate_version() {
        let document = document();
        assert_eq!(document["openapi"], "3.1.0");
        assert_eq!(document["info"]["version"], env!("CARGO_PKG_VERSION"));
    }

    #[test]
    fn operations_are_named_uniquely_and_declare_their_path_parameters() {
        let document = document();
        let mut ids = BTreeSet::new();
        for (path, item) in document["paths"].as_object().unwrap() {
            for (method, operation) in item.as_object().unwrap() {
                let id = operation["operationId"]
                    .as_str()
                    .unwrap_or_else(|| panic!("{method} {path} has no operationId"));
                assert!(ids.insert(id.to_owned()), "duplicate operationId {id}");
                assert!(
                    operation["responses"].as_object().is_some_and(|r| !r.is_empty()),
                    "{method} {path} declares no responses"
                );

                let declared: BTreeSet<String> = operation["parameters"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|parameter| resolve(&document, parameter))
                    .filter(|parameter| parameter["in"] == "path")
                    .map(|parameter| parameter["name"].as_str().unwrap().to_owned())
                    .collect();
                let templated: BTreeSet<String> = path
                    .split('/')
                    .filter_map(|segment| segment.strip_prefix('{')?.strip_suffix('}'))
                    .map(str::to_owned)
                    .collect();
                assert_eq!(declared, templated, "{method} {path} path parameters");
            }
        }
    }

    fn resolve<'a>(document: &'a Value, value: &'a Value) -> &'a Value {
        match value.get("$ref").and_then(Value::as_str) {
            Some(reference) => {
                let pointer = reference.strip_prefix('#').expect("only local references");
                document.pointer(pointer).unwrap_or_else(|| panic!("dangling $ref {reference}"))
            }
            None => value,
        }
    }

    #[test]
    fn every_reference_resolves() {
        fn walk(document: &Value, value: &Value, count: &mut usize) {
            match value {
                Value::Object(object) => {
                    if object.contains_key("$ref") {
                        resolve(document, value);
                        *count += 1;
                    }
                    object.values().for_each(|child| walk(document, child, count));
                }
                Value::Array(items) => items.iter().for_each(|child| walk(document, child, count)),
                _ => {}
            }
        }
        let document = document();
        let mut count = 0;
        walk(&document, &document, &mut count);
        assert!(count > 50, "expected the document to use shared components");
    }

    #[test]
    fn every_error_response_is_a_problem_document() {
        let document = document();
        for (name, response) in document["components"]["responses"].as_object().unwrap() {
            let schema = &response["content"]["application/problem+json"]["schema"];
            assert_eq!(schema["$ref"], "#/components/schemas/Problem", "{name}");
        }
        for (path, item) in document["paths"].as_object().unwrap() {
            for (method, operation) in item.as_object().unwrap() {
                for (status, response) in operation["responses"].as_object().unwrap() {
                    if status.starts_with('4') || status.starts_with('5') {
                        let reference = response["$ref"].as_str().unwrap_or_default();
                        assert!(
                            reference.starts_with("#/components/responses/"),
                            "{method} {path} {status} must use a shared problem response"
                        );
                    }
                }
            }
        }
    }
}
