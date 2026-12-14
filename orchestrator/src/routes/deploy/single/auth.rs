use axum::http::HeaderMap;
use axum_login::AuthSession;
use litebin_common::error::ApiError;

use crate::AppState;
use crate::auth::backend::PasswordBackend;

use super::types::DeployRequest;

/// Authenticate via session or deploy token.
pub(super) async fn authenticate(
    auth_session: &AuthSession<PasswordBackend>,
    state: &AppState,
    headers: &HeaderMap,
    project_id: &str,
) -> Result<String, ApiError> {
    match auth_session.user().await.as_ref() {
        Some(u) => Ok(u.id.clone()),
        None => match crate::auth::extract_deploy_token(state, headers, project_id).await {
            Some(uid) => Ok(uid),
            None => {
                Err(ApiError::unauthorized("Authentication required. Use session login or provide a deploy token."))
            }
        },
    }
}

/// Validate project ID: reserved subdomains, DNS-safe label, alias conflicts.
pub(super) async fn validate_project_id(state: &AppState, payload: &DeployRequest) -> Result<(), ApiError> {
    if payload.project_id == state.platform.dashboard_subdomain() {
        return Err(ApiError::bad_request("This ID is reserved"));
    }
    if payload.project_id == state.platform.poke_subdomain() {
        return Err(ApiError::bad_request("This ID is reserved"));
    }
    if !crate::validation::is_valid_project_id(&payload.project_id) {
        return Err(ApiError::bad_request(
            "Project ID must be 1-63 lowercase letters, digits, or hyphens (no leading/trailing hyphens)",
        ));
    }

    // Reject project IDs that conflict with existing alias routes
    let alias_conflict: Option<String> = sqlx::query_scalar(
        "SELECT project_id FROM project_routes WHERE route_type = 'alias' AND subdomain = ? LIMIT 1",
    )
    .bind(&payload.project_id)
    .fetch_optional(&state.db)
    .await
    .unwrap_or(None);

    if let Some(pid) = alias_conflict {
        return Err(ApiError::conflict(format!(
            "project ID '{}' is already used as an alias for project '{}'",
            payload.project_id, pid
        )));
    }

    Ok(())
}
