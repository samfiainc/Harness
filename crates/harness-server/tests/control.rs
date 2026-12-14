mod common;

use std::sync::Arc;

use async_trait::async_trait;
use axum::http::StatusCode;
use common::{Fixture, PendingProvider, wait_for_cancellation};
use harness_core::{RunId, SessionId, ToolCallId};
use harness_provider::ScriptedProvider;
use harness_server::{
    ApprovalGateway, ApprovalGatewayError, ApprovalResponse, ApprovalVerdict,
    InMemoryApprovalGateway, InMemoryRunController, RunControlError, RunController,
};
use serde_json::json;

#[tokio::test]
async fn approvals_are_delivered_once_through_the_gateway() {
    let gateway = Arc::new(InMemoryApprovalGateway::new());
    let fixture = Fixture::build(Arc::new(ScriptedProvider::default()), |builder| {
        builder.approval_gateway(gateway.clone())
    });
    let session = fixture.create_session().await;
    let base = format!("/v1/sessions/{}/approvals", session.id);

    // The runtime side registers the pending approval and waits for the answer.
    let approve = gateway.request(session.id, ToolCallId::from("call_write")).unwrap();
    let deny = gateway.request(session.id, ToolCallId::from("call_shell")).unwrap();
    let (status, pending) = fixture.get(&base).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(pending["pending"], json!(["call_shell", "call_write"]));

    let (status, receipt) =
        fixture.post(&format!("{base}/call_write"), json!({"decision": "approve"})).await;
    assert_eq!(status, StatusCode::OK, "{receipt}");
    assert_eq!(receipt["decision"], "approve");
    assert_eq!(receipt["call_id"], "call_write");
    assert_eq!(
        approve.await.unwrap(),
        ApprovalResponse { decision: ApprovalVerdict::Approve, reason: None }
    );

    let body = json!({"decision": "deny", "reason": "too risky"});
    let (status, _) = fixture.post(&format!("{base}/call_shell"), body.clone()).await;
    assert_eq!(status, StatusCode::OK);
    let answer = deny.await.unwrap();
    assert_eq!(answer.decision, ApprovalVerdict::Deny);
    assert_eq!(answer.reason.as_deref(), Some("too risky"));

    // Answering twice, or answering something that was never asked, is a 404.
    let (status, error) = fixture.post(&format!("{base}/call_shell"), body).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(error["code"], "approval_not_found");
    let (_, pending) = fixture.get(&base).await;
    assert_eq!(pending["pending"], json!([]));
}

#[tokio::test]
async fn approval_requests_are_validated() {
    let gateway = Arc::new(InMemoryApprovalGateway::new());
    let fixture = Fixture::build(Arc::new(ScriptedProvider::default()), |builder| {
        builder.approval_gateway(gateway.clone())
    });
    let session = fixture.create_session().await;
    let other = fixture.create_session().await;
    let _pending = gateway.request(session.id, ToolCallId::from("call_1")).unwrap();
    let uri = format!("/v1/sessions/{}/approvals/call_1", session.id);

    for (body, status, code) in [
        (json!({"decision": "maybe"}), StatusCode::UNPROCESSABLE_ENTITY, "invalid_request"),
        (json!({}), StatusCode::UNPROCESSABLE_ENTITY, "invalid_request"),
        (
            json!({"decision": "approve", "x": 1}),
            StatusCode::UNPROCESSABLE_ENTITY,
            "invalid_request",
        ),
    ] {
        let (actual, error) = fixture.post(&uri, body.clone()).await;
        assert_eq!(actual, status, "{body}");
        assert_eq!(error["code"], code, "{body}");
    }

    // An approval cannot be answered through a different session.
    let wrong = format!("/v1/sessions/{}/approvals/call_1", other.id);
    let (status, error) = fixture.post(&wrong, json!({"decision": "approve"})).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(error["code"], "approval_not_found");

    let missing = format!("/v1/sessions/{}/approvals/call_1", SessionId::new());
    let (status, error) = fixture.post(&missing, json!({"decision": "approve"})).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(error["code"], "session_not_found");

    let long = format!("/v1/sessions/{}/approvals/{}", session.id, "a".repeat(300));
    let (status, error) = fixture.post(&long, json!({"decision": "approve"})).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(error["code"], "invalid_call_id");

    // The valid request still succeeds after all the rejected ones.
    let (status, _) = fixture.post(&uri, json!({"decision": "approve"})).await;
    assert_eq!(status, StatusCode::OK);
}

struct BrokenGateway;

#[async_trait]
impl ApprovalGateway for BrokenGateway {
    async fn respond(
        &self,
        _: SessionId,
        _: &ToolCallId,
        _: ApprovalResponse,
    ) -> Result<(), ApprovalGatewayError> {
        Err(ApprovalGatewayError::Unavailable(["db", "password", "hunter2"].join("-")))
    }

    async fn pending(&self, _: SessionId) -> Vec<ToolCallId> {
        Vec::new()
    }
}

#[tokio::test]
async fn gateway_failures_are_503_without_internal_detail() {
    let fixture = Fixture::build(Arc::new(ScriptedProvider::default()), |builder| {
        builder.approval_gateway(Arc::new(BrokenGateway))
    });
    let session = fixture.create_session().await;
    let uri = format!("/v1/sessions/{}/approvals/call_1", session.id);
    let (status, error) = fixture.post(&uri, json!({"decision": "approve"})).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(error["code"], "approval_gateway_unavailable");
    assert!(!error.to_string().contains("hunter2"), "{error}");
}

#[tokio::test]
async fn steering_reaches_only_the_active_run_and_is_bounded() {
    let controller = Arc::new(InMemoryRunController::with_limits(2, 8));
    let provider = PendingProvider::new();
    let fixture =
        Fixture::build(provider.clone(), |builder| builder.run_controller(controller.clone()));
    let session = fixture.create_session().await;
    let runs = format!("/v1/sessions/{}/runs", session.id);
    let (_, run) = fixture.post(&runs, json!({"prompt": "work"})).await;
    let run_id = run["run_id"].as_str().unwrap().to_owned();
    let parsed: RunId = run_id.parse().unwrap();
    provider.wait_started().await;
    let steer = format!("{runs}/{run_id}/steer");

    for message in ["use the other file", "and add tests"] {
        let (status, _) = common::response_text(
            fixture.send(common::json_request("POST", &steer, json!({"message": message}))).await,
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED);
    }
    let response =
        fixture.send(common::json_request("POST", &steer, json!({"message": "third"}))).await;
    assert_eq!(response.headers()["retry-after"], "1");
    let (status, error) = common::response_json(response).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(error["code"], "steering_queue_full");
    assert_eq!(controller.drain(parsed), ["use the other file", "and add tests"]);

    let (status, error) = fixture.post(&steer, json!({"message": "  "})).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(error["code"], "invalid_message");
    let unknown = format!("{runs}/{}/steer", RunId::new());
    let (status, error) = fixture.post(&unknown, json!({"message": "x"})).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(error["code"], "run_not_found");

    // Once the run has ended its mailbox is released and steering is a conflict.
    fixture.send(common::json_request("POST", &steer, json!({"message": "late"}))).await;
    fixture.post(&format!("{runs}/{run_id}/cancel"), json!({})).await;
    wait_for_cancellation(&*fixture.store, session.id).await;
    fixture.wait_for_run(session.id, &run_id).await;
    assert!(controller.drain(parsed).is_empty());
    let (status, error) = fixture.post(&steer, json!({"message": "x"})).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(error["code"], "run_not_active");
}

struct NoSteering;

#[async_trait]
impl RunController for NoSteering {
    async fn steer(&self, _: SessionId, _: RunId, _: String) -> Result<(), RunControlError> {
        Err(RunControlError::Unsupported)
    }
}

#[tokio::test]
async fn runtimes_without_steering_answer_501() {
    let provider = PendingProvider::new();
    let fixture =
        Fixture::build(provider.clone(), |builder| builder.run_controller(Arc::new(NoSteering)));
    let session = fixture.create_session().await;
    let runs = format!("/v1/sessions/{}/runs", session.id);
    let (_, run) = fixture.post(&runs, json!({"prompt": "work"})).await;
    let run_id = run["run_id"].as_str().unwrap();
    provider.wait_started().await;

    let (status, error) =
        fixture.post(&format!("{runs}/{run_id}/steer"), json!({"message": "x"})).await;
    assert_eq!(status, StatusCode::NOT_IMPLEMENTED);
    assert_eq!(error["code"], "steering_unsupported");

    fixture.post(&format!("{runs}/{run_id}/cancel"), json!({})).await;
    wait_for_cancellation(&*fixture.store, session.id).await;
}
