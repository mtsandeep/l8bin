use axum::{
    Json,
    extract::{Query, State},
    http::StatusCode,
};
use axum_login::AuthSession;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::AppState;
use crate::auth::backend::PasswordBackend;
use crate::db::models::{DeployToken, DeployTokenResponse};
use litebin_common::error::ApiError;
use litebin_common::types::TokenScope;

#[derive(Deserialize, utoipa::ToSchema)]
pub struct CreateTokenRequest {
    pub project_id: Option<String>,
    pub name: Option<String>,
    pub label: Option<String>,
    pub expires_at: Option<i64>,
    /// Cumulative access level: read, deploy (default), manage, or admin.
    pub scope: Option<TokenScope>,
    /// Orthogonal backup capability: limited to backup/export/import routes.
    #[serde(default)]
    pub backup: bool,
}

#[derive(Deserialize, utoipa::ToSchema)]
pub struct UpdateTokenRequest {
    /// Custom label for the token; send null or empty string to clear it.
    pub label: Option<String>,
}

fn normalize_label(label: Option<String>) -> Option<String> {
    label.map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

#[derive(Serialize, utoipa::ToSchema)]
pub struct CreateTokenResponse {
    pub token: String,
    pub token_info: DeployTokenResponse,
}

#[derive(Deserialize, utoipa::ToSchema)]
pub struct ListTokensQuery {
    pub project_id: Option<String>,
}

#[utoipa::path(
    post,
    path = "/deploy-tokens",
    request_body = CreateTokenRequest,
    description = "Create a deploy token (CI/CD auth); the plaintext token is returned once.",
    responses(
        (status = 201, description = "Token created", body = CreateTokenResponse),
        (status = 401, description = "Unauthorized"),
        (status = 404, description = "Project not found"),
        (status = 500, description = "Internal server error"),
    ),
    tag = "deploy-tokens",
    security(("session_auth" = [])),
)]
pub async fn create_token(
    auth_session: AuthSession<PasswordBackend>,
    State(state): State<AppState>,
    Json(payload): Json<CreateTokenRequest>,
) -> Result<(StatusCode, Json<CreateTokenResponse>), ApiError> {
    let user_id = match auth_session.user().await {
        Some(u) => u.id,
        None => return Err(ApiError::unauthorized("Authentication required")),
    };

    // If project-scoped, verify project belongs to user
    if let Some(ref pid) = payload.project_id {
        let project: Option<(String,)> = sqlx::query_as("SELECT id FROM projects WHERE id = ? AND user_id = ?")
            .bind(pid)
            .bind(&user_id)
            .fetch_optional(&state.db)
            .await
            .map_err(|e| {
                tracing::error!(error = %e, project_id = %pid, "failed to look up project for deploy token");
                ApiError::from(e)
            })?;

        if project.is_none() {
            return Err(ApiError::not_found("Project not found"));
        }
    }

    // Generate 32-byte random token (64 hex chars, 256-bit entropy)
    let token_bytes: [u8; 32] = rand::random();
    let token = hex::encode(token_bytes);

    // Hash with SHA-256 for storage
    let token_hash = hex::encode(Sha256::digest(token.as_bytes()));

    let now = chrono::Utc::now().timestamp();
    let token_id = uuid::Uuid::new_v4().to_string();
    let scope = payload.scope.unwrap_or_default();
    let label = normalize_label(payload.label);

    sqlx::query(
        "INSERT INTO deploy_tokens (id, user_id, project_id, token_hash, name, label, created_at, expires_at, scope, backup) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&token_id)
    .bind(&user_id)
    .bind(&payload.project_id)
    .bind(&token_hash)
    .bind(&payload.name)
    .bind(&label)
    .bind(now)
    .bind(payload.expires_at)
    .bind(scope)
    .bind(payload.backup)
    .execute(&state.db)
    .await
    .map_err(|e| {
        tracing::error!(error = %e, "failed to create deploy token");
        ApiError::internal(format!("failed to create token: {e}"))
    })?;

    let token_info = DeployTokenResponse {
        id: token_id,
        name: payload.name,
        label,
        project_id: payload.project_id,
        scope,
        backup: payload.backup,
        last_used_at: None,
        expires_at: payload.expires_at,
        created_at: now,
    };

    Ok((StatusCode::CREATED, Json(CreateTokenResponse { token, token_info })))
}

#[utoipa::path(
    get,
    path = "/deploy-tokens",
    description = "List deploy tokens, optionally filtered by project. Token values are never returned.",
    params(
        ("project_id" = Option<String>, Query, description = "Filter by project ID"),
    ),
    responses(
        (status = 200, description = "List of deploy tokens", body = Vec<crate::db::models::DeployTokenResponse>),
        (status = 401, description = "Unauthorized"),
    ),
    tag = "deploy-tokens",
    security(("session_auth" = [])),
)]
pub async fn list_tokens(
    auth_session: AuthSession<PasswordBackend>,
    State(state): State<AppState>,
    Query(params): Query<ListTokensQuery>,
) -> Result<Json<Vec<DeployTokenResponse>>, ApiError> {
    let user_id = match auth_session.user().await {
        Some(u) => u.id,
        None => return Err(ApiError::unauthorized("Authentication required")),
    };

    let tokens: Vec<DeployToken> = if let Some(ref pid) = params.project_id {
        // Show global tokens + tokens scoped to this project
        sqlx::query_as(
            "SELECT * FROM deploy_tokens WHERE user_id = ? AND (project_id IS NULL OR project_id = ?) ORDER BY created_at DESC",
        )
        .bind(&user_id)
        .bind(pid)
        .fetch_all(&state.db)
        .await
        .unwrap_or_default()
    } else {
        // No filter — show all tokens for this user
        sqlx::query_as("SELECT * FROM deploy_tokens WHERE user_id = ? ORDER BY created_at DESC")
            .bind(&user_id)
            .fetch_all(&state.db)
            .await
            .unwrap_or_default()
    };

    let response: Vec<DeployTokenResponse> = tokens.into_iter().map(Into::into).collect();
    Ok(Json(response))
}

#[utoipa::path(
    delete,
    path = "/deploy-tokens/{id}",
    description = "Revoke a deploy token; clients using it stop authenticating immediately.",
    params(
        ("id" = String, Path, description = "Token ID"),
    ),
    responses(
        (status = 204, description = "Token revoked"),
        (status = 401, description = "Unauthorized"),
        (status = 404, description = "Token not found"),
        (status = 500, description = "Internal server error"),
    ),
    tag = "deploy-tokens",
    security(("session_auth" = [])),
)]
pub async fn revoke_token(
    auth_session: AuthSession<PasswordBackend>,
    State(state): State<AppState>,
    axum::extract::Path(token_id): axum::extract::Path<String>,
) -> Result<StatusCode, ApiError> {
    let user_id = match auth_session.user().await {
        Some(u) => u.id,
        None => return Err(ApiError::unauthorized("Authentication required")),
    };

    let result = sqlx::query("DELETE FROM deploy_tokens WHERE id = ? AND user_id = ?")
        .bind(&token_id)
        .bind(&user_id)
        .execute(&state.db)
        .await
        .map_err(|e| {
            tracing::warn!(token_id = %token_id, error = %e, "failed to revoke deploy token");
            ApiError::from(e)
        })?;

    if result.rows_affected() == 0 {
        return Err(ApiError::not_found("Token not found"));
    }

    Ok(StatusCode::NO_CONTENT)
}

#[utoipa::path(
    patch,
    path = "/deploy-tokens/{id}",
    request_body = UpdateTokenRequest,
    description = "Update a deploy token's label without changing its name or secret.",
    params(
        ("id" = String, Path, description = "Token ID"),
    ),
    responses(
        (status = 200, description = "Token updated", body = crate::db::models::DeployTokenResponse),
        (status = 401, description = "Unauthorized"),
        (status = 404, description = "Token not found"),
        (status = 500, description = "Internal server error"),
    ),
    tag = "deploy-tokens",
    security(("session_auth" = [])),
)]
pub async fn update_token(
    auth_session: AuthSession<PasswordBackend>,
    State(state): State<AppState>,
    axum::extract::Path(token_id): axum::extract::Path<String>,
    Json(payload): Json<UpdateTokenRequest>,
) -> Result<Json<DeployTokenResponse>, ApiError> {
    let user_id = match auth_session.user().await {
        Some(u) => u.id,
        None => return Err(ApiError::unauthorized("Authentication required")),
    };

    let label = normalize_label(payload.label);
    let updated: Option<DeployToken> =
        sqlx::query_as("UPDATE deploy_tokens SET label = ? WHERE id = ? AND user_id = ? RETURNING *")
            .bind(&label)
            .bind(&token_id)
            .bind(&user_id)
            .fetch_optional(&state.db)
            .await
            .map_err(|e| {
                tracing::warn!(token_id = %token_id, error = %e, "failed to update deploy token label");
                ApiError::from(e)
            })?;

    match updated {
        Some(token) => Ok(Json(token.into())),
        None => Err(ApiError::not_found("Token not found")),
    }
}
