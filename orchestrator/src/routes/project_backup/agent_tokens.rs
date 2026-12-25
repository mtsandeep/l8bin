use axum::{
    Extension, Json,
    extract::{Path, State},
};
use axum_login::AuthSession;

use crate::AppState;
use crate::auth::backend::PasswordBackend;
use crate::auth::guard::TokenContext;
use litebin_common::agent_api::MintBackupTokenRequest;
use litebin_common::error::ApiError;

use super::caller_user_id;
use super::types::{AgentTokenRequest, AgentTokenResponse};

pub(super) async fn mint_agent_token_raw(
    state: &AppState,
    node_id: &str,
    project_ids: Vec<String>,
    ttl: u64,
    allow_import: bool,
    allow_replace: bool,
    allow_stage: bool,
) -> Result<AgentTokenResponse, ApiError> {
    let node_host: Option<(String,)> =
        sqlx::query_as("SELECT host FROM nodes WHERE id = ?").bind(node_id).fetch_optional(&state.db).await?;
    let Some((host,)) = node_host else {
        return Err(ApiError::not_found(format!("node '{node_id}' not found")));
    };
    let agent = crate::nodes::client::AgentClient::resolve(state, node_id)
        .await
        .map_err(|e| ApiError::internal(format!("agent unavailable: {e}")))?;
    let minted = agent
        .mint_backup_token(&MintBackupTokenRequest {
            project_ids,
            ttl_seconds: ttl,
            allow_import,
            allow_replace,
            allow_stage,
        })
        .await
        .map_err(|e| ApiError::internal(format!("agent backup token mint failed: {e}")))?;
    let _ = sqlx::query("UPDATE nodes SET backup_capable = 1 WHERE id = ?").bind(node_id).execute(&state.db).await;
    let ca_cert_pem = if state.config.ca_cert_path.is_empty() {
        String::new()
    } else {
        std::fs::read_to_string(&state.config.ca_cert_path).unwrap_or_default()
    };
    let endpoint = format!("https://{}/__l8b_backup", host.trim().trim_end_matches('/'));
    Ok(AgentTokenResponse {
        token: minted.token,
        expires_at: minted.expires_at,
        endpoint,
        ca_cert_pem,
        allow_import: minted.allow_import,
        allow_replace: minted.allow_replace,
        allow_stage: minted.allow_stage,
    })
}

#[utoipa::path(
    post,
    path = "/project-backup/nodes/{node_id}/agent-token",
    request_body = AgentTokenRequest,
    description = "Mint a short-lived backup-only token on a remote agent for selected projects.",
    params(("node_id" = String, Path, description = "Node ID")),
    responses((status = 200, body = AgentTokenResponse)),
    tag = "project-backup",
    security(("session_auth" = []), ("backup_token" = []))
)]
pub async fn mint_agent_token(
    State(state): State<AppState>,
    Path(node_id): Path<String>,
    auth_session: AuthSession<PasswordBackend>,
    token: Option<Extension<TokenContext>>,
    Json(payload): Json<AgentTokenRequest>,
) -> Result<Json<AgentTokenResponse>, ApiError> {
    let user_id = caller_user_id(&auth_session, token).await?;
    if node_id == "local" {
        return Err(ApiError::bad_request("local node does not use agent tokens"));
    }
    let mut project_ids: Vec<String> = Vec::new();
    for id in payload.project_ids {
        let id = id.trim().to_string();
        if id.is_empty() || project_ids.contains(&id) {
            continue;
        }
        project_ids.push(id);
    }
    if project_ids.is_empty() {
        return Err(ApiError::bad_request("project_ids must contain at least one project"));
    }
    for id in &project_ids {
        let row: Option<(Option<String>,)> =
            sqlx::query_as("SELECT node_id FROM projects WHERE id = ? AND user_id = ?")
                .bind(id)
                .bind(&user_id)
                .fetch_optional(&state.db)
                .await?;
        let Some((project_node,)) = row else {
            return Err(ApiError::not_found(format!("project '{id}' not found")));
        };
        if project_node.as_deref().unwrap_or("local") != node_id {
            return Err(ApiError::bad_request(format!("project '{id}' is not on node '{node_id}'")));
        }
    }
    let ttl = payload.ttl_seconds.unwrap_or(900).clamp(60, 3600);
    let response = mint_agent_token_raw(&state, &node_id, project_ids, ttl, payload.allow_import, false, false).await?;
    Ok(Json(response))
}
