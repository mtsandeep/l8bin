use axum::{Json, extract::State, http::StatusCode, response::IntoResponse};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::AgentState;
use litebin_common::error::ApiError;
use litebin_common::version::INSTALL_URL;

const AGENT_UPDATER: &str = "l8b-updater-agent";

#[derive(Deserialize, Default)]
pub struct AgentUpdateRequest {
    #[serde(default)]
    pub restart: bool,
}

#[derive(Serialize)]
pub struct AgentUpdateStatusResponse {
    pub lines: Vec<String>,
    pub running: bool,
    pub exit_code: Option<i64>,
    pub pending_restart: bool,
    pub version: String,
}

async fn run_agent_updater(
    state: &AgentState,
    no_restart: bool,
    status_label: &str,
) -> Result<(StatusCode, Json<serde_json::Value>), ApiError> {
    if state.docker.is_updater_running(AGENT_UPDATER).await {
        return Err(ApiError::conflict("agent update already in progress"));
    }

    let Some(install_dir) = state.docker.self_install_dir("litebin-agent").await else {
        return Err(ApiError::bad_request(format!(
            "cannot detect agent host install directory — update via SSH: curl -fsSL {INSTALL_URL} | bash -s update"
        )));
    };

    if litebin_common::docker::is_windows_install_dir(&install_dir) {
        return Err(ApiError::bad_request(
            "agent self-update is not supported on Windows hosts — run `install-windows.ps1 -Update` on the host instead",
        ));
    }

    if let Err(e) = state.docker.spawn_updater_helper(AGENT_UPDATER, &install_dir, no_restart).await {
        return Err(ApiError::internal(format!("failed to start updater: {e}")));
    }

    Ok((StatusCode::ACCEPTED, Json(json!({ "status": status_label }))))
}

/// POST /update — stage (or immediately apply when `restart: true`) an agent update.
pub async fn trigger_update(
    State(state): State<AgentState>,
    body: Option<Json<AgentUpdateRequest>>,
) -> Result<(StatusCode, Json<serde_json::Value>), ApiError> {
    let restart = body.map(|b| b.restart).unwrap_or(false);
    let label = if restart { "restarting" } else { "staging" };
    run_agent_updater(&state, !restart, label).await
}

/// POST /update/restart — apply a staged agent update and restart the agent container.
pub async fn restart_agent(State(state): State<AgentState>) -> Result<(StatusCode, Json<serde_json::Value>), ApiError> {
    run_agent_updater(&state, false, "restarting").await
}

/// GET /update/status — return updater logs, running state, and pending_restart flag.
pub async fn update_status(State(state): State<AgentState>) -> impl IntoResponse {
    let (lines, running, exit_code) =
        state.docker.updater_container_status(AGENT_UPDATER, 200).await.unwrap_or((Vec::new(), false, None));
    let pending_restart = state.docker.has_pending_update(AGENT_UPDATER, "litebin-agent").await;
    (
        StatusCode::OK,
        Json(AgentUpdateStatusResponse {
            lines,
            running,
            exit_code,
            pending_restart,
            version: env!("CARGO_PKG_VERSION").to_string(),
        }),
    )
}
