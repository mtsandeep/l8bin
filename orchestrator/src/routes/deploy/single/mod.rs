mod auth;
mod background;
mod core;
mod types;

use axum::{Json, extract::State, http::HeaderMap};
use axum_login::AuthSession;
use litebin_common::error::ApiError;

use crate::AppState;
use crate::auth::backend::PasswordBackend;

use auth::{authenticate, validate_project_id};
use core::execute_deploy;
pub use types::{DeployRequest, DeployResponse};

#[utoipa::path(
    post,
    path = "/deploy",
    request_body = DeployRequest,
    description = "Deploy a new single-service project; fails with 409 if the project already exists.",
    responses(
        (status = 200, description = "Deployment started", body = DeployResponse),
        (status = 401, description = "Authentication required"),
        (status = 400, description = "Invalid request"),
        (status = 409, description = "Project already exists"),
        (status = 500, description = "Internal server error"),
    ),
    tag = "deploy",
    security(("session_auth" = []), ("bearer_token" = [])),
)]
pub async fn deploy_create(
    auth_session: AuthSession<PasswordBackend>,
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(payload): Json<DeployRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let user_id = authenticate(&auth_session, &state, &headers, &payload.project_id).await?;
    validate_project_id(&state, &payload).await?;

    // Check project doesn't already exist
    let exists: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM projects WHERE id = ?")
        .bind(&payload.project_id)
        .fetch_one(&state.db)
        .await
        .map_err(|e| {
            tracing::error!(project_id = %payload.project_id, error = %e, "deploy: failed to check project existence");
            ApiError::from(e)
        })?;
    if exists > 0 {
        return Err(ApiError::conflict("Project already exists"));
    }

    execute_deploy(state, user_id, payload, false).await
}

#[utoipa::path(
    put,
    path = "/deploy",
    request_body = DeployRequest,
    description = "Redeploy an existing single-service project (upserts, creating if missing).",
    responses(
        (status = 200, description = "Deployment started", body = DeployResponse),
        (status = 401, description = "Authentication required"),
        (status = 400, description = "Invalid request"),
        (status = 500, description = "Internal server error"),
    ),
    tag = "deploy",
    security(("session_auth" = []), ("bearer_token" = [])),
)]
pub async fn deploy_update(
    auth_session: AuthSession<PasswordBackend>,
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(payload): Json<DeployRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let user_id = authenticate(&auth_session, &state, &headers, &payload.project_id).await?;
    validate_project_id(&state, &payload).await?;
    execute_deploy(state, user_id, payload, true).await
}
