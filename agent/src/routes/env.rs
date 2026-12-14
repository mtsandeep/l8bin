//! Orchestrator-facing read/write of this node's project `.env` files.

use axum::{
    Json,
    extract::{Query, State},
};
use serde::Deserialize;
use serde_json::json;

use litebin_common::agent_api::{EnvFileResponse, EnvWriteRequest};
use litebin_common::error::ApiError;

use super::containers::env::{env_has_changed, projects_dir, read_env_raw};
use crate::AgentState;

#[derive(Deserialize)]
pub struct EnvQuery {
    pub project_id: String,
}

/// GET /internal/env?project_id=… — raw `.env` content + pending-changes flag.
pub async fn get_env(State(_state): State<AgentState>, Query(q): Query<EnvQuery>) -> Json<EnvFileResponse> {
    let content = read_env_raw(&q.project_id);
    let has_pending_changes = env_has_changed(&q.project_id);
    Json(EnvFileResponse { content, has_pending_changes })
}

/// POST /internal/env — replace the project's `.env` (0600).
pub async fn write_env(
    State(_state): State<AgentState>,
    Json(req): Json<EnvWriteRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    if req.project_id.is_empty() || req.project_id.contains('/') || req.project_id.contains('\\') {
        return Err(ApiError::bad_request("invalid project id"));
    }
    if req.content.len() > MAX_ENV_BYTES {
        return Err(ApiError::payload_too_large(format!("env file exceeds {} bytes", MAX_ENV_BYTES)));
    }

    let project_dir = projects_dir().join(&req.project_id);
    std::fs::create_dir_all(&project_dir)
        .map_err(|e| ApiError::internal(format!("failed to create project directory: {e}")))?;

    let env_path = project_dir.join(".env");
    std::fs::write(&env_path, &req.content).map_err(|e| ApiError::internal(format!("failed to write .env: {e}")))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&env_path, std::fs::Permissions::from_mode(0o600));
    }

    tracing::info!(project = %req.project_id, bytes = req.content.len(), "runtime .env updated via orchestrator");
    Ok(Json(json!({"status": "updated"})))
}

const MAX_ENV_BYTES: usize = 64 * 1024;
