use axum::{
    Json,
    extract::{State, rejection::JsonRejection},
    http::{StatusCode, header::LOCATION},
    response::IntoResponse,
};
use harness_core::{FinishReason, RunId, SessionId, Usage};
use harness_runtime::RunReport;
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use super::{ApiPath, json, run_id, session_id};
use crate::{ApiError, RunView, Server};

/// Body of `POST /v1/sessions/{session_id}/runs` and the legacy admissions route.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AdmissionRequest {
    pub prompt: String,
}

/// Body of a successful synchronous admission.
#[derive(Debug, Serialize)]
pub struct AdmissionResponse {
    pub session_id: SessionId,
    pub run_id: RunId,
    pub reason: FinishReason,
    pub usage: Usage,
    pub steps: usize,
    pub response: String,
}

impl AdmissionResponse {
    fn new(session_id: SessionId, report: RunReport) -> Self {
        Self {
            session_id,
            run_id: report.run_id,
            reason: report.reason,
            usage: report.usage,
            steps: report.steps,
            response: report.response,
        }
    }
}

impl Server {
    /// Start a run and wait only until the runtime has assigned its id.
    pub(crate) async fn begin_run(
        &self,
        session_id: SessionId,
        prompt: String,
    ) -> Result<RunView, ApiError> {
        let handle = self.start_run(session_id, prompt).await?;
        handle
            .started
            .await
            .map_err(|_| ApiError::internal("run task ended without reporting its start"))?
    }
}

pub(crate) async fn start(
    State(server): State<Server>,
    ApiPath(id): ApiPath<String>,
    request: Result<Json<AdmissionRequest>, JsonRejection>,
) -> Result<impl IntoResponse, ApiError> {
    let id = session_id(&id)?;
    let request = json(request)?;
    let run = server.begin_run(id, request.prompt).await?;
    let location = format!("/v1/sessions/{}/runs/{}", id.into_uuid(), run.run_id.into_uuid());
    Ok((StatusCode::ACCEPTED, [(LOCATION, location)], Json(run)))
}

pub(crate) async fn show(
    State(server): State<Server>,
    ApiPath((id, run)): ApiPath<(String, String)>,
) -> Result<Json<RunView>, ApiError> {
    Ok(Json(server.run_status(session_id(&id)?, run_id(&run)?).await?))
}

pub(crate) async fn cancel(
    State(server): State<Server>,
    ApiPath((id, run)): ApiPath<(String, String)>,
) -> Result<impl IntoResponse, ApiError> {
    let view = server.cancel_run(session_id(&id)?, run_id(&run)?).await?;
    Ok((StatusCode::ACCEPTED, Json(view)))
}

/// Legacy synchronous run: responds once the run has finished. If the client
/// disconnects or the route times out, the run is cancelled.
pub(crate) async fn admit(
    State(server): State<Server>,
    ApiPath(id): ApiPath<String>,
    request: Result<Json<AdmissionRequest>, JsonRejection>,
) -> Result<Json<AdmissionResponse>, ApiError> {
    let id = session_id(&id)?;
    let request = json(request)?;
    let handle = server.start_run(id, request.prompt).await?;
    let cancel_on_drop = CancelOnDrop(handle.cancel);
    let report = handle
        .done
        .await
        .map_err(|_| ApiError::internal("run task ended without reporting an outcome"))??;
    drop(cancel_on_drop);
    Ok(Json(AdmissionResponse::new(id, report)))
}

struct CancelOnDrop(CancellationToken);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.cancel();
    }
}
