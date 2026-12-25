use axum::{
    Json,
    extract::{Path, State},
    http::StatusCode,
    response::{IntoResponse, Response},
};

use crate::AppState;
use litebin_common::agent_api::{BackupCacheCleanRequest, BackupCacheCleanResponse, BackupCacheUsage};
use litebin_common::error::ApiError;
use litebin_common::types::Node;

#[utoipa::path(
    get,
    path = "/nodes/{id}/backup-cache",
    description = "Report disk usage of LiteBin-managed backup caches on a node.",
    params(("id" = String, Path, description = "Node ID")),
    responses((status = 200, body = BackupCacheUsage), (status = 404, description = "Node not found")),
    tag = "nodes",
    security(("session_auth" = [])),
)]
pub async fn get_node_backup_cache(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Response, ApiError> {
    if id == "local" {
        let usage = tokio::task::spawn_blocking(litebin_common::docker::backup_cache_usage)
            .await
            .map_err(|e| ApiError::internal(format!("cache usage task failed: {e}")))?;
        return Ok((StatusCode::OK, Json(usage)).into_response());
    }
    let node = sqlx::query_as::<_, Node>("SELECT * FROM nodes WHERE id = ?")
        .bind(&id)
        .fetch_optional(&state.db)
        .await?
        .ok_or_else(|| ApiError::not_found(format!("node '{id}' not found")))?;
    let client = crate::nodes::client::get_node_client(&state.node_clients, &id)
        .map_err(|e| ApiError::service_unavailable(format!("node client not available: {e}")))?;
    let agent = crate::nodes::client::AgentClient::new(client, &node, &state.config);
    let usage = agent
        .backup_cache_usage()
        .await
        .map_err(|e| ApiError::service_unavailable(format!("failed to read backup cache on agent: {e}")))?;
    Ok((StatusCode::OK, Json(usage)).into_response())
}

#[utoipa::path(
    post,
    path = "/nodes/{id}/backup-cache/clean",
    request_body = BackupCacheCleanRequest,
    description = "Remove selected LiteBin-managed backup caches on a node.",
    params(("id" = String, Path, description = "Node ID")),
    responses((status = 200, body = BackupCacheCleanResponse), (status = 404, description = "Node not found")),
    tag = "nodes",
    security(("session_auth" = [])),
)]
pub async fn clean_node_backup_cache(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<BackupCacheCleanRequest>,
) -> Result<Response, ApiError> {
    if !req.image_cache && !req.rustic_cache {
        return Err(ApiError::bad_request("select at least one cache to clear"));
    }
    if id == "local" {
        if crate::routes::project_backup::has_active_local_backup() {
            return Err(ApiError::conflict("a local backup is currently running; try again when it finishes"));
        }
        let result = tokio::task::spawn_blocking(move || litebin_common::docker::clean_backup_caches(&req))
            .await
            .map_err(|e| ApiError::internal(format!("cache clean task failed: {e}")))?;
        return Ok((StatusCode::OK, Json(result)).into_response());
    }
    let node = sqlx::query_as::<_, Node>("SELECT * FROM nodes WHERE id = ?")
        .bind(&id)
        .fetch_optional(&state.db)
        .await?
        .ok_or_else(|| ApiError::not_found(format!("node '{id}' not found")))?;
    let client = crate::nodes::client::get_node_client(&state.node_clients, &id)
        .map_err(|e| ApiError::service_unavailable(format!("node client not available: {e}")))?;
    let agent = crate::nodes::client::AgentClient::new(client, &node, &state.config);
    let result = agent.clean_backup_cache(&req).await.map_err(|e| match e {
        crate::nodes::client::AgentClientError::Status { code, body } if code == StatusCode::CONFLICT => {
            ApiError::conflict(litebin_common::error::error_message(&body))
        }
        e => ApiError::service_unavailable(format!("failed to clean backup cache on agent: {e}")),
    })?;
    Ok((StatusCode::OK, Json(result)).into_response())
}
