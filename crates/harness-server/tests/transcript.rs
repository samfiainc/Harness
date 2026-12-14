mod common;

use std::sync::Arc;

use axum::http::{StatusCode, header::CONTENT_TYPE};
use common::{
    Fixture, PendingProvider, request, response_json, response_text, wait_for_cancellation,
};
use harness_core::{Session, SessionId, SessionStatus};
use harness_provider::{ScriptedProvider, text_response};
use harness_runtime::SessionStore;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

/// A session with two completed turns: four messages in total.
async fn conversation() -> (Fixture, Session) {
    let provider = Arc::new(ScriptedProvider::new([
        text_response("first answer", Default::default()),
        text_response("second answer", Default::default()),
    ]));
    let fixture = Fixture::new(provider);
    let mut session = fixture.create_session().await;
    fixture.agent.run(&mut session, "first question", CancellationToken::new()).await.unwrap();
    fixture.agent.run(&mut session, "second question", CancellationToken::new()).await.unwrap();
    (fixture, session)
}

fn texts(page: &Value) -> Vec<String> {
    page["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|message| message["content"][0]["text"].as_str().unwrap_or_default().to_owned())
        .collect()
}

#[tokio::test]
async fn messages_paginate_in_transcript_order() {
    let (fixture, session) = conversation().await;
    let base = format!("/v1/sessions/{}/messages", session.id);

    let (status, all) = fixture.get(&base).await;
    assert_eq!(status, StatusCode::OK, "{all}");
    assert_eq!(all["total"], 4);
    assert_eq!(all["next_cursor"], Value::Null);
    assert_eq!(all["messages"][0]["role"], "user");
    assert_eq!(all["messages"][1]["role"], "assistant");

    let mut collected = Vec::new();
    let mut uri = format!("{base}?limit=3");
    loop {
        let (status, page) = fixture.get(&uri).await;
        assert_eq!(status, StatusCode::OK, "{page}");
        collected.extend(page["messages"].as_array().unwrap().iter().cloned());
        match page["next_cursor"].as_str() {
            Some(cursor) => uri = format!("{base}?limit=3&cursor={cursor}"),
            None => break,
        }
    }
    assert_eq!(Value::Array(collected), all["messages"]);

    // Reading from the end is an empty page, not an error, so polling works.
    let (status, tail) = fixture.get(&format!("{base}?cursor=4")).await;
    assert_eq!(status, StatusCode::OK);
    assert!(texts(&tail).is_empty());
    assert_eq!(tail["next_cursor"], Value::Null);

    for (query, code) in [
        ("cursor=5", "invalid_cursor"),
        ("cursor=-1", "invalid_cursor"),
        ("cursor=abc", "invalid_cursor"),
        ("limit=0", "invalid_query"),
    ] {
        let (status, error) = fixture.get(&format!("{base}?{query}")).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{query}");
        assert_eq!(error["code"], code, "{query}");
    }
    let (status, error) = fixture.get(&format!("/v1/sessions/{}/messages", SessionId::new())).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(error["code"], "session_not_found");
}

#[tokio::test]
async fn fork_copies_history_into_an_independent_session() {
    let (fixture, session) = conversation().await;
    let response =
        fixture.send(request("POST", &format!("/v1/sessions/{}/fork", session.id))).await;
    let location = response.headers()["location"].to_str().unwrap().to_owned();
    let (status, forked) = response_json(response).await;
    assert_eq!(status, StatusCode::CREATED, "{forked}");
    assert_eq!(forked["source_session_id"], serde_json::to_value(session.id).unwrap());
    assert_ne!(forked["session"]["id"], serde_json::to_value(session.id).unwrap());
    assert_eq!(forked["session"]["messages"].as_array().unwrap().len(), 4);

    let fork_id: SessionId = serde_json::from_value(forked["session"]["id"].clone()).unwrap();
    assert_eq!(location, format!("/v1/sessions/{}", fork_id.into_uuid()));
    let source_events = fixture.store.events(session.id).await.unwrap();
    let fork_events = fixture.store.events(fork_id).await.unwrap();
    assert_eq!(fork_events.len(), source_events.len());
    assert!(fork_events.iter().all(|event| event.session_id == fork_id));

    let (_, listing) = fixture.get("/v1/sessions").await;
    assert_eq!(listing["sessions"].as_array().unwrap().len(), 2);

    let (status, error) = response_json(
        fixture.send(request("POST", &format!("/v1/sessions/{}/fork", SessionId::new()))).await,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(error["code"], "session_not_found");
}

#[tokio::test]
async fn forking_is_refused_mid_run_and_stale_running_snapshots_fork_as_idle() {
    let provider = PendingProvider::new();
    let fixture = Fixture::new(provider.clone());
    let session = fixture.create_session().await;
    let uri = format!("/v1/sessions/{}", session.id);
    let (_, run) = fixture.post(&format!("{uri}/runs"), json!({"prompt": "wait"})).await;
    provider.wait_started().await;

    let (status, error) =
        response_json(fixture.send(request("POST", &format!("{uri}/fork"))).await).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(error["code"], "session_busy");
    fixture
        .post(&format!("{uri}/runs/{}/cancel", run["run_id"].as_str().unwrap()), json!({}))
        .await;
    wait_for_cancellation(&*fixture.store, session.id).await;

    // A snapshot left "running" by a crashed process is not owned by this server.
    let mut stale = fixture.create_session().await;
    stale.status = SessionStatus::Running;
    fixture.store.save(&stale).await.unwrap();
    let (status, forked) = response_json(
        fixture.send(request("POST", &format!("/v1/sessions/{}/fork", stale.id))).await,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{forked}");
    assert_eq!(forked["session"]["status"], "idle");
    let fork_id: SessionId = serde_json::from_value(forked["session"]["id"].clone()).unwrap();
    assert_eq!(fixture.store.load(fork_id).await.unwrap().status, SessionStatus::Idle);
}

#[tokio::test]
async fn export_renders_json_and_markdown() {
    let (fixture, session) = conversation().await;
    let base = format!("/v1/sessions/{}/export", session.id);

    let response = fixture.send(request("GET", &base)).await;
    assert_eq!(response.headers()[CONTENT_TYPE], "application/json");
    let (status, exported) = response_json(response).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(exported["schema_version"], 1);
    assert_eq!(exported["session"]["messages"].as_array().unwrap().len(), 4);
    assert!(exported.get("events").is_none());

    let (_, with_events) = fixture.get(&format!("{base}?format=json&include_events=true")).await;
    let stored = fixture.store.events(session.id).await.unwrap().len();
    assert_eq!(with_events["events"].as_array().unwrap().len(), stored);

    let response = fixture.send(request("GET", &format!("{base}?format=markdown"))).await;
    assert_eq!(response.headers()[CONTENT_TYPE], "text/markdown; charset=utf-8");
    let (status, markdown) = response_text(response).await;
    assert_eq!(status, StatusCode::OK);
    assert!(markdown.contains("first question"), "{markdown}");
    assert!(markdown.contains("second answer"), "{markdown}");

    for (query, code) in
        [("format=pdf", "invalid_export_format"), ("include_events=maybe", "invalid_query")]
    {
        let (status, error) = fixture.get(&format!("{base}?{query}")).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{query}");
        assert_eq!(error["code"], code, "{query}");
    }
    let (status, _) = fixture.get(&format!("/v1/sessions/{}/export", SessionId::new())).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn large_content_is_exported_inline() {
    let big = "x".repeat(200 * 1024);
    let provider =
        Arc::new(ScriptedProvider::new([text_response(big.clone(), Default::default())]));
    let fixture = Fixture::new(provider);
    let mut session = fixture.create_session().await;
    fixture.agent.run(&mut session, "produce a lot", CancellationToken::new()).await.unwrap();

    let (status, exported) = fixture.get(&format!("/v1/sessions/{}/export", session.id)).await;
    assert_eq!(status, StatusCode::OK);
    assert!(exported.to_string().contains(&big));
}
