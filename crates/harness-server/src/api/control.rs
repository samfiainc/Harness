//! Routes that talk to a live run through the integration seams.

use axum::{
    Json,
    extract::{State, rejection::JsonRejection},
    http::StatusCode,
    response::IntoResponse,
};
use harness_core::{RunId, SessionId, ToolCallId};
use serde::{Deserialize, Serialize};

use super::{ApiPath, json, run_id, session_id};
use crate::{
    ApiError, ApprovalGatewayError, ApprovalResponse, ApprovalVerdict, RunControlError, Server,
};

const MAX_CALL_ID_BYTES: usize = 256;

/// Body of `POST /v1/sessions/{session_id}/approvals/{call_id}`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ApprovalRequest {
    pub(crate) decision: ApprovalVerdict,
    #[serde(default)]
    pub(crate) reason: Option<String>,
}

#[derive(Debug, Serialize)]
pub(crate) struct ApprovalReceipt {
    session_id: SessionId,
    call_id: ToolCallId,
    decision: ApprovalVerdict,
}

#[derive(Serialize)]
pub(crate) struct PendingApprovals {
    pending: Vec<ToolCallId>,
}

/// Body of `POST /v1/sessions/{session_id}/runs/{run_id}/steer`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SteerRequest {
    pub(crate) message: String,
}

pub(crate) fn call_id(value: &str) -> Result<ToolCallId, ApiError> {
    let valid = !value.is_empty()
        && value.len() <= MAX_CALL_ID_BYTES
        && value.chars().all(|character| !character.is_control() && !character.is_whitespace());
    if valid {
        Ok(ToolCallId::from(value))
    } else {
        Err(ApiError::bad_request("invalid_call_id", "invalid tool call identifier"))
    }
}

impl Server {
    /// Deliver an approval decision to the run waiting on `call_id`.
    pub(crate) async fn respond_to_approval(
        &self,
        session_id: SessionId,
        call_id: ToolCallId,
        request: ApprovalRequest,
    ) -> Result<ApprovalReceipt, ApiError> {
        self.load_session(session_id).await?;
        let decision = request.decision;
        let response = ApprovalResponse { decision, reason: request.reason };
        match self.approvals().respond(session_id, &call_id, response).await {
            Ok(()) => Ok(ApprovalReceipt { session_id, call_id, decision }),
            Err(ApprovalGatewayError::NotPending) => Err(ApiError::not_found(
                "approval_not_found",
                "no approval is pending for this tool call",
            )),
            Err(ApprovalGatewayError::Duplicate) => Err(ApiError::conflict(
                "approval_conflict",
                "the approval is already being resolved",
            )),
            Err(
                error @ (ApprovalGatewayError::Capacity | ApprovalGatewayError::Unavailable(_)),
            ) => {
                tracing::error!(%session_id, %error, "approval gateway failed");
                Err(ApiError::new(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "approval_gateway_unavailable",
                    "the approval could not be recorded; retry later",
                ))
            }
        }
    }

    /// Queue guidance for a run that is currently executing.
    pub(crate) async fn steer_run(
        &self,
        session_id: SessionId,
        run_id: RunId,
        message: String,
    ) -> Result<(), ApiError> {
        if message.trim().is_empty() {
            return Err(ApiError::unprocessable(
                "invalid_message",
                "message must contain non-whitespace characters",
            ));
        }
        self.require_active_run(session_id, run_id).await?;
        match self.controller().steer(session_id, run_id, message).await {
            Ok(()) => Ok(()),
            Err(RunControlError::QueueFull) => Err(ApiError::new(
                StatusCode::TOO_MANY_REQUESTS,
                "steering_queue_full",
                "the run has too many undelivered steering messages; retry later",
            )
            .with_retry_after(self.config().run_retry_after)),
            Err(RunControlError::Unsupported) => Err(ApiError::new(
                StatusCode::NOT_IMPLEMENTED,
                "steering_unsupported",
                "this runtime cannot steer a run that is already executing",
            )),
            Err(error @ RunControlError::Unavailable(_)) => {
                tracing::error!(%session_id, %run_id, %error, "run controller failed");
                Err(ApiError::new(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "run_controller_unavailable",
                    "the steering message could not be delivered; retry later",
                ))
            }
        }
    }
}

pub(crate) async fn respond(
    State(server): State<Server>,
    ApiPath((id, call)): ApiPath<(String, String)>,
    request: Result<Json<ApprovalRequest>, JsonRejection>,
) -> Result<Json<ApprovalReceipt>, ApiError> {
    let (id, call) = (session_id(&id)?, call_id(&call)?);
    Ok(Json(server.respond_to_approval(id, call, json(request)?).await?))
}

pub(crate) async fn pending(
    State(server): State<Server>,
    ApiPath(id): ApiPath<String>,
) -> Result<Json<PendingApprovals>, ApiError> {
    let id = session_id(&id)?;
    server.load_session(id).await?;
    let mut pending = server.approvals().pending(id).await;
    pending.sort();
    Ok(Json(PendingApprovals { pending }))
}

pub(crate) async fn steer(
    State(server): State<Server>,
    ApiPath((id, run)): ApiPath<(String, String)>,
    request: Result<Json<SteerRequest>, JsonRejection>,
) -> Result<impl IntoResponse, ApiError> {
    let (id, run) = (session_id(&id)?, run_id(&run)?);
    server.steer_run(id, run, json(request)?.message).await?;
    Ok(StatusCode::ACCEPTED)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn call_ids_are_bounded_printable_tokens() {
        assert_eq!(call_id("call_abc-123").unwrap(), ToolCallId::from("call_abc-123"));
        assert!(call_id(&"a".repeat(MAX_CALL_ID_BYTES)).is_ok());
        for bad in ["", " ", "a b", "tab\there", "nul\0", &"a".repeat(MAX_CALL_ID_BYTES + 1)] {
            assert_eq!(call_id(bad).unwrap_err().code(), "invalid_call_id");
        }
    }
}
