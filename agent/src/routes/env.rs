//! Orchestrator-facing read/write of this node's project `.env` files.

use axum::{
    Json,
    extract::{Query, State},
};
use serde::Deserialize;
use serde_json::json;

use litebin_common::agent_api::{EnvFileResponse, EnvFilesWriteRequest, EnvWriteRequest};
use litebin_common::compose_env_file::is_flat_env_file_name;
use litebin_common::error::ApiError;

use super::containers::env::{env_has_changed, projects_dir, read_env_raw};
use crate::AgentState;

#[derive(Deserialize)]
pub struct EnvQuery {
    pub project_id: String,
}

/// GET /internal/env?project_id=… — raw `.env` content + pending-changes flag.
pub async fn get_env(
    State(_state): State<AgentState>,
    Query(q): Query<EnvQuery>,
) -> Result<Json<EnvFileResponse>, ApiError> {
    // `read_env_raw` creates the project dir (and a placeholder .env) on
    // demand — same filesystem trust boundary as the writers below.
    if !litebin_common::validation::is_valid_project_id(&q.project_id) {
        return Err(ApiError::bad_request("invalid project id"));
    }
    let content = read_env_raw(&q.project_id);
    let has_pending_changes = env_has_changed(&q.project_id);
    Ok(Json(EnvFileResponse { content, has_pending_changes }))
}

/// POST /internal/env — replace the project's `.env` (0600).
pub async fn write_env(
    State(_state): State<AgentState>,
    Json(req): Json<EnvWriteRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    if !litebin_common::validation::is_valid_project_id(&req.project_id) {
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
const MAX_ENV_FILES_TOTAL_BYTES: usize = 2 * 1024 * 1024;

/// POST /internal/env-files — write flat env files beside the project's `compose.yaml`
/// so compose `env_file:` references resolve on this node. Names are confined to a
/// single safe path component (subdirectory references must be placed manually).
pub async fn write_env_files(
    State(_state): State<AgentState>,
    Json(req): Json<EnvFilesWriteRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    if !litebin_common::validation::is_valid_project_id(&req.project_id) {
        return Err(ApiError::bad_request("invalid project id"));
    }
    if req.files.is_empty() {
        return Err(ApiError::bad_request("no files provided"));
    }
    for file in &req.files {
        if !is_flat_env_file_name(&file.name) {
            return Err(ApiError::bad_request(format!("invalid env file name '{}'", file.name)));
        }
        if file.content.len() > MAX_ENV_BYTES {
            return Err(ApiError::payload_too_large(format!(
                "env file '{}' exceeds {} bytes",
                file.name, MAX_ENV_BYTES
            )));
        }
    }
    let total: usize = req.files.iter().map(|f| f.content.len()).sum();
    if total > MAX_ENV_FILES_TOTAL_BYTES {
        return Err(ApiError::payload_too_large(format!(
            "env files total {total} bytes exceeds the {MAX_ENV_FILES_TOTAL_BYTES} byte per-request limit"
        )));
    }

    let project_dir = projects_dir().join(&req.project_id);
    std::fs::create_dir_all(&project_dir)
        .map_err(|e| ApiError::internal(format!("failed to create project directory: {e}")))?;

    for file in &req.files {
        let path = project_dir.join(&file.name);
        std::fs::write(&path, &file.content)
            .map_err(|e| ApiError::internal(format!("failed to write '{}': {e}", file.name)))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
        }
    }

    tracing::info!(project = %req.project_id, count = req.files.len(), "env files uploaded via orchestrator");
    Ok(Json(json!({"status": "updated", "written": req.files.len()})))
}
