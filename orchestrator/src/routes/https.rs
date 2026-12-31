use axum::{
    Json,
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
};
use axum_login::AuthSession;
use litebin_common::error::ApiError;
use serde::Deserialize;

use crate::AppState;
use crate::auth::backend::PasswordBackend;
use crate::https::HttpsResponse;

#[utoipa::path(
    get,
    path = "/projects/{id}/https",
    description = "Whether the project's URL has a working certificate: ready, pending, dns (the host doesn't point here), failed or none.",
    params(
        ("id" = String, Path, description = "Project ID"),
    ),
    responses(
        (status = 200, body = HttpsResponse),
    ),
    tag = "projects",
    security(("session_auth" = []), ("bearer_token" = []))
)]
pub async fn project_https(
    State(state): State<AppState>,
    Path(project_id): Path<String>,
) -> Result<Json<HttpsResponse>, ApiError> {
    Ok(Json(crate::https::status(&state, &project_id).await?))
}

#[derive(Deserialize, utoipa::ToSchema)]
pub struct PrepareHttpsRequest {
    /// Where the project is about to be deployed, if it has no node yet.
    pub node_id: Option<String>,
}

#[utoipa::path(
    post,
    path = "/projects/{id}/https",
    description = "Start getting the certificate for the project's URL in the background. Clients call this when they start to build; a deploy does it anyway.",
    params(
        ("id" = String, Path, description = "Project ID"),
    ),
    request_body = PrepareHttpsRequest,
    responses(
        (status = 202, description = "Accepted, also when there is nothing to do"),
        (status = 401, description = "Authentication required"),
    ),
    tag = "deploy",
    security(("session_auth" = []), ("bearer_token" = []))
)]
pub async fn prepare_project_https(
    auth_session: AuthSession<PasswordBackend>,
    State(state): State<AppState>,
    Path(project_id): Path<String>,
    headers: HeaderMap,
    Json(req): Json<PrepareHttpsRequest>,
) -> Result<StatusCode, ApiError> {
    if auth_session.user().await.is_none()
        && crate::auth::extract_deploy_token(&state, &headers, &project_id).await.is_none()
    {
        return Err(ApiError::unauthorized("Authentication required"));
    }
    crate::https::prepare(&state, &project_id, req.node_id.as_deref()).await;
    Ok(StatusCode::ACCEPTED)
}
