mod common;

use std::sync::Arc;

use axum::http::StatusCode;
use common::{Fixture, PendingProvider, json_request, request, wait_for_cancellation};
use harness_core::{SessionId, SessionStatus};
use harness_provider::{ScriptedProvider, text_response};
use harness_runtime::SessionStore;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio_util::sync::CancellationToken;

fn ids(page: &Value) -> Vec<String> {
    page["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|session| session["id"].as_str().unwrap().to_owned())
        .collect()
}

#[tokio::test]
async fn listing_paginates_newest_first_without_gaps_or_repeats() {
    let fixture = Fixture::new(Arc::new(ScriptedProvider::default()));
    let mut created = Vec::new();
    for _ in 0..5 {
        created.push(fixture.create_session().await.id.into_uuid().to_string());
    }

    let mut seen = Vec::new();
    let mut uri = "/v1/sessions?limit=2".to_owned();
    let mut pages = 0;
    loop {
        let (status, page) = fixture.get(&uri).await;
        assert_eq!(status, StatusCode::OK, "{page}");
        let page_ids = ids(&page);
        assert!(page_ids.len() <= 2);
        seen.extend(page_ids);
        pages += 1;
        match page["next_cursor"].as_str() {
            Some(cursor) => uri = format!("/v1/sessions?limit=2&cursor={cursor}"),
            None => break,
        }
    }
    assert_eq!(pages, 3);
    let mut expected = created.clone();
    expected.sort();
    let mut sorted = seen.clone();
    sorted.sort();
    assert_eq!(sorted, expected, "every session appears exactly once");

    // Newest first: timestamps never increase along the listing.
    let (_, all) = fixture.get("/v1/sessions").await;
    let stamps: Vec<&str> = all["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|session| session["updated_at"].as_str().unwrap())
        .collect();
    assert!(stamps.windows(2).all(|pair| pair[0] >= pair[1]), "{stamps:?}");
    assert_eq!(all["next_cursor"], Value::Null);

    // A page that ends exactly on the last item reports no further page.
    let (_, exact) = fixture.get("/v1/sessions?limit=5").await;
    assert_eq!(ids(&exact).len(), 5);
    assert_eq!(exact["next_cursor"], Value::Null);
}

#[tokio::test]
async fn listing_filters_by_status_and_workspace() {
    let fixture = Fixture::new(Arc::new(ScriptedProvider::default()));
    let idle = fixture.create_session().await;
    let mut failed = fixture.create_session().await;
    // The scripted provider has no responses, so this run fails the session.
    let _ = fixture.agent.run(&mut failed, "fail", CancellationToken::new()).await;
    assert_eq!(fixture.store.load(failed.id).await.unwrap().status, SessionStatus::Failed);
    let elsewhere = TempDir::new().unwrap();
    let other = fixture.agent.create_session(elsewhere.path().to_path_buf()).await.unwrap();

    let (_, page) = fixture.get("/v1/sessions?status=failed").await;
    assert_eq!(ids(&page), [failed.id.into_uuid().to_string()]);
    let (_, page) = fixture.get("/v1/sessions?status=running").await;
    assert!(ids(&page).is_empty());

    // Both the path as given and its canonical form select the session.
    for path in [elsewhere.path().to_path_buf(), dunce::canonicalize(elsewhere.path()).unwrap()] {
        let uri = format!("/v1/sessions?workspace={}", path.display());
        let (status, page) = fixture.get(&uri).await;
        assert_eq!(status, StatusCode::OK, "{page}");
        assert_eq!(ids(&page), [other.id.into_uuid().to_string()]);
    }

    let uri =
        format!("/v1/sessions?status=idle&workspace={}&limit=1", fixture.workspace().display());
    let (_, page) = fixture.get(&uri).await;
    assert_eq!(ids(&page), [idle.id.into_uuid().to_string()]);
    assert_eq!(page["next_cursor"], Value::Null);

    let (_, page) = fixture.get("/v1/sessions?workspace=/definitely/not/a/workspace").await;
    assert!(ids(&page).is_empty());
}

#[tokio::test]
async fn listing_rejects_malformed_parameters() {
    let fixture = Fixture::new(Arc::new(ScriptedProvider::default()));
    for (uri, code) in [
        ("/v1/sessions?limit=0", "invalid_query"),
        ("/v1/sessions?limit=-1", "invalid_query"),
        ("/v1/sessions?limit=many", "invalid_query"),
        ("/v1/sessions?status=sleeping", "invalid_query"),
        ("/v1/sessions?workspace=", "invalid_query"),
        ("/v1/sessions?cursor=garbage", "invalid_cursor"),
        ("/v1/sessions?cursor=1.2", "invalid_cursor"),
    ] {
        let (status, error) = fixture.get(uri).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{uri}: {error}");
        assert_eq!(error["code"], code, "{uri}");
    }
    // Oversized limits are clamped rather than rejected.
    let (status, _) = fixture.get("/v1/sessions?limit=100000000000").await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn creating_a_session_returns_its_location_and_validates_the_workspace() {
    let fixture = Fixture::new(Arc::new(ScriptedProvider::default()));
    let response = fixture
        .send(json_request("POST", "/v1/sessions", json!({"workspace": fixture.workspace()})))
        .await;
    assert_eq!(response.status(), StatusCode::CREATED);
    let location = response.headers()["location"].to_str().unwrap().to_owned();
    let (status, shown) = fixture.get(&location).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(shown["status"], "idle");

    let (status, error) =
        fixture.post("/v1/sessions", json!({"workspace": "/definitely/not/a/workspace"})).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(error["code"], "invalid_workspace");
    let (status, error) = fixture.post("/v1/sessions", json!({"workspace": "/", "x": 1})).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(error["code"], "invalid_request");
}

#[tokio::test]
async fn deleted_sessions_disappear_from_every_route() {
    let fixture =
        Fixture::new(Arc::new(ScriptedProvider::new([text_response("x", Default::default())])));
    let session = fixture.create_session().await;
    let keep = fixture.create_session().await;
    let uri = format!("/v1/sessions/{}", session.id);

    let response = fixture.send(request("DELETE", &uri)).await;
    assert_eq!(response.status(), StatusCode::NO_CONTENT);

    let (status, error) = fixture.get(&uri).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(error["code"], "session_not_found");
    let (_, page) = fixture.get("/v1/sessions").await;
    assert_eq!(ids(&page), [keep.id.into_uuid().to_string()]);
    let (status, _) = fixture.post(&format!("{uri}/runs"), json!({"prompt": "x"})).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Deleting again, or deleting something that never existed, is a 404.
    assert_eq!(fixture.send(request("DELETE", &uri)).await.status(), StatusCode::NOT_FOUND);
    let missing = format!("/v1/sessions/{}", SessionId::new());
    assert_eq!(fixture.send(request("DELETE", &missing)).await.status(), StatusCode::NOT_FOUND);
    assert_eq!(
        fixture.send(request("DELETE", "/v1/sessions/nope")).await.status(),
        StatusCode::BAD_REQUEST
    );
}

#[tokio::test]
async fn deleting_removes_the_session_from_the_store() {
    let fixture = Fixture::new(Arc::new(ScriptedProvider::default()));
    let session = fixture.create_session().await;
    let keep = fixture.create_session().await;
    let uri = format!("/v1/sessions/{}", session.id);

    assert_eq!(fixture.send(request("DELETE", &uri)).await.status(), StatusCode::NO_CONTENT);

    // Gone from storage, not merely hidden by this server process.
    assert!(fixture.store.load(session.id).await.is_err(), "the store still holds the session");
    let listed: Vec<_> = fixture.store.list().await.unwrap().into_iter().map(|s| s.id).collect();
    assert_eq!(listed, [keep.id]);
}

#[tokio::test]
async fn a_session_with_an_active_run_cannot_be_deleted() {
    let provider = PendingProvider::new();
    let fixture = Fixture::new(provider.clone());
    let session = fixture.create_session().await;
    let uri = format!("/v1/sessions/{}", session.id);
    let (status, run) = fixture.post(&format!("{uri}/runs"), json!({"prompt": "wait"})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{run}");
    provider.wait_started().await;

    let (status, error) = common::response_json(fixture.send(request("DELETE", &uri)).await).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(error["code"], "session_busy");

    let cancel = format!("{uri}/runs/{}/cancel", run["run_id"].as_str().unwrap());
    fixture.post(&cancel, json!({})).await;
    wait_for_cancellation(&*fixture.store, session.id).await;
    fixture.wait_for_run(session.id, run["run_id"].as_str().unwrap()).await;
    assert_eq!(fixture.send(request("DELETE", &uri)).await.status(), StatusCode::NO_CONTENT);
}
