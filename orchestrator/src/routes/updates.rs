use std::sync::LazyLock;
use std::time::{Duration, Instant};

use axum::{
    Json,
    extract::{Path, Query, State},
    http::StatusCode,
    response::IntoResponse,
};
use futures_util::future::join_all;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::sync::RwLock;

use crate::AppState;
use crate::nodes::client::AgentClient;
use litebin_common::error::ApiError;
use litebin_common::types::{Node, NodeStatus};
use litebin_common::version::{INSTALL_URL, LatestRelease, fetch_latest_stable_release, is_newer_stable};

const UPDATE_CACHE_TTL: Duration = Duration::from_secs(60 * 60);
const MASTER_UPDATER: &str = "l8b-updater-master";

static LATEST_CACHE: LazyLock<RwLock<Option<(Instant, LatestRelease)>>> = LazyLock::new(|| RwLock::new(None));

#[derive(Deserialize)]
pub struct CheckUpdatesQuery {
    #[serde(default)]
    pub force: bool,
    /// Set false to skip probing agents (footer/settings badge just needs the release version).
    #[serde(default)]
    pub agents: Option<bool>,
}

#[derive(Deserialize, Default, utoipa::ToSchema)]
pub struct UpdateActionRequest {
    #[serde(default)]
    pub restart: bool,
}

#[derive(Serialize, utoipa::ToSchema)]
pub struct AgentUpdateInfo {
    pub id: String,
    pub name: String,
    pub status: NodeStatus,
    pub current_version: Option<String>,
    pub update_available: bool,
    pub updating: bool,
    pub pending_restart: bool,
}

#[derive(Serialize, utoipa::ToSchema)]
pub struct UpdateCheckResponse {
    pub current_version: String,
    pub latest_version: Option<String>,
    pub update_available: bool,
    pub release_url: Option<String>,
    pub can_self_update_master: bool,
    pub updating: bool,
    pub pending_restart: bool,
    pub check_error: Option<String>,
    pub agents: Vec<AgentUpdateInfo>,
}

async fn cached_latest_release(force: bool) -> Result<LatestRelease, String> {
    if !force {
        let guard = LATEST_CACHE.read().await;
        if let Some((at, rel)) = guard.as_ref()
            && at.elapsed() < UPDATE_CACHE_TTL
        {
            return Ok(rel.clone());
        }
    }

    let client = reqwest::Client::builder().timeout(Duration::from_secs(5)).build().map_err(|e| e.to_string())?;
    let rel = fetch_latest_stable_release(&client).await.map_err(|e| e.to_string())?;
    *LATEST_CACHE.write().await = Some((Instant::now(), rel.clone()));
    Ok(rel)
}

#[utoipa::path(
    get,
    path = "/updates",
    params(
        ("force" = Option<bool>, Query, description = "Bypass 1h GitHub release cache"),
        ("agents" = Option<bool>, Query, description = "Set false to skip agent update probes (version badge only)"),
    ),
    description = "Check for stable LiteBin updates for master and registered agents.",
    responses((status = 200, body = UpdateCheckResponse)),
    tag = "updates",
    security(("session_auth" = []), ("bearer_token" = []))
)]
pub async fn check_updates(State(state): State<AppState>, Query(query): Query<CheckUpdatesQuery>) -> impl IntoResponse {
    let current_version = env!("CARGO_PKG_VERSION").to_string();
    let (latest_res, install_dir, updating, pending_restart, nodes) = tokio::join!(
        cached_latest_release(query.force),
        state.docker.self_install_dir("litebin-orchestrator"),
        state.docker.is_updater_running(MASTER_UPDATER),
        state.docker.has_pending_update(MASTER_UPDATER, "litebin-orchestrator"),
        sqlx::query_as::<_, Node>("SELECT * FROM nodes WHERE id != 'local' ORDER BY created_at ASC")
            .fetch_all(&state.db)
    );

    let (latest_version, release_url, update_available, check_error) = match latest_res {
        Ok(rel) => {
            let avail = is_newer_stable(&current_version, &rel.version);
            (Some(rel.version), Some(rel.html_url), avail, None)
        }
        Err(e) => (None, None, false, Some(e)),
    };

    let target_ref = latest_version.as_deref().unwrap_or(&current_version);
    let nodes = if query.agents.unwrap_or(true) { nodes.unwrap_or_default() } else { Vec::new() };
    let agent_statuses = join_all(nodes.iter().map(|n| {
        let state = state.clone();
        async move {
            if n.status != NodeStatus::Online {
                return (false, false, None);
            }
            let Ok(client) = AgentClient::resolve(&state, &n.id).await else {
                return (false, false, None);
            };
            match client.update_status().await {
                Ok(s) => {
                    if let Some(ref live_ver) = s.version
                        && n.version.as_deref() != Some(live_ver.as_str())
                    {
                        let now = chrono::Utc::now().timestamp();
                        let _ = sqlx::query("UPDATE nodes SET version = ?, updated_at = ? WHERE id = ?")
                            .bind(live_ver)
                            .bind(now)
                            .bind(&n.id)
                            .execute(&state.db)
                            .await;
                    }
                    (s.running, s.pending_restart, s.version)
                }
                Err(_) => (false, false, None),
            }
        }
    }))
    .await;

    let agents = nodes
        .into_iter()
        .zip(agent_statuses)
        .map(|(n, (agent_updating, agent_pending_restart, live_version))| {
            let effective_version = live_version.or(n.version);
            let avail = effective_version.as_deref().is_some_and(|v| is_newer_stable(v, target_ref));
            AgentUpdateInfo {
                id: n.id,
                name: n.name,
                status: n.status,
                current_version: effective_version,
                update_available: avail,
                updating: agent_updating,
                pending_restart: agent_pending_restart,
            }
        })
        .collect();

    (
        StatusCode::OK,
        Json(UpdateCheckResponse {
            current_version,
            latest_version,
            update_available,
            release_url,
            can_self_update_master: install_dir
                .as_deref()
                .is_some_and(|d| !litebin_common::docker::is_windows_install_dir(d)),
            updating,
            pending_restart,
            check_error,
            agents,
        }),
    )
}

async fn run_master_updater(
    state: &AppState,
    no_restart: bool,
    status_label: &str,
) -> Result<(StatusCode, Json<serde_json::Value>), ApiError> {
    if state.docker.is_updater_running(MASTER_UPDATER).await {
        return Err(ApiError::conflict("master update already in progress"));
    }

    let Some(install_dir) = state.docker.self_install_dir("litebin-orchestrator").await else {
        return Err(ApiError::bad_request(format!(
            "cannot detect master install directory — update via SSH: curl -fsSL {INSTALL_URL} | bash -s update"
        )));
    };

    if litebin_common::docker::is_windows_install_dir(&install_dir) {
        return Err(ApiError::bad_request(
            "self-update is not supported on Windows hosts — run `install-windows.ps1 -Update` on the host instead",
        ));
    }

    if let Err(e) = state.docker.spawn_updater_helper(MASTER_UPDATER, &install_dir, no_restart).await {
        return Err(ApiError::internal(format!("failed to start updater: {e}")));
    }

    Ok((StatusCode::ACCEPTED, Json(json!({ "status": status_label }))))
}

#[utoipa::path(
    post,
    path = "/updates/master",
    description = "Download and stage a master update (or restart immediately when `restart: true`).",
    request_body(content = Option<UpdateActionRequest>, description = "Optional update options"),
    responses(
        (status = 202, description = "Master update started"),
        (status = 400, description = "Cannot self-update (non-Docker or source install)"),
        (status = 409, description = "Update already in progress"),
        (status = 500, description = "Failed to start updater"),
    ),
    tag = "updates",
    security(("session_auth" = []), ("bearer_token" = []))
)]
pub async fn update_master(
    State(state): State<AppState>,
    body: Option<Json<UpdateActionRequest>>,
) -> Result<(StatusCode, Json<serde_json::Value>), ApiError> {
    let restart = body.map(|b| b.restart).unwrap_or(false);
    let label = if restart { "restarting" } else { "staging" };
    run_master_updater(&state, !restart, label).await
}

#[utoipa::path(
    post,
    path = "/updates/master/restart",
    description = "Apply a staged master update and restart the master containers.",
    responses(
        (status = 202, description = "Master restart started"),
        (status = 400, description = "Cannot self-update (non-Docker or source install)"),
        (status = 409, description = "Update already in progress"),
        (status = 500, description = "Failed to start updater"),
    ),
    tag = "updates",
    security(("session_auth" = []), ("bearer_token" = []))
)]
pub async fn restart_master(State(state): State<AppState>) -> Result<(StatusCode, Json<serde_json::Value>), ApiError> {
    run_master_updater(&state, false, "restarting").await
}

#[derive(Serialize, utoipa::ToSchema)]
pub struct UpdateLogsResponse {
    pub lines: Vec<String>,
    pub running: bool,
    pub exit_code: Option<i64>,
}

#[utoipa::path(
    get,
    path = "/updates/master/logs",
    description = "Fetch logs and status from the running or recently finished master updater container.",
    responses(
        (status = 200, body = UpdateLogsResponse),
        (status = 404, description = "No updater container found"),
    ),
    tag = "updates",
    security(("session_auth" = []), ("bearer_token" = []))
)]
pub async fn master_update_logs(State(state): State<AppState>) -> Result<Json<UpdateLogsResponse>, ApiError> {
    let (lines, running, exit_code) = state
        .docker
        .updater_container_status(MASTER_UPDATER, 200)
        .await
        .map_err(|e| ApiError::not_found(e.to_string()))?;
    Ok(Json(UpdateLogsResponse { lines, running, exit_code }))
}

async fn resolve_remote_agent(state: &AppState, id: &str) -> Result<AgentClient, ApiError> {
    if id == "local" {
        return Err(ApiError::bad_request("use /updates/master endpoints to update the local master"));
    }
    AgentClient::resolve(state, id).await.map_err(|e| ApiError::not_found(e.to_string()))
}

#[utoipa::path(
    post,
    path = "/nodes/{id}/update",
    params(("id" = String, Path, description = "Agent node ID")),
    request_body(content = Option<UpdateActionRequest>, description = "Optional update options"),
    description = "Stage (or immediately apply when `restart: true`) a self-update on a remote agent node.",
    responses(
        (status = 202, description = "Agent update started"),
        (status = 400, description = "Invalid node"),
        (status = 409, description = "Agent update already in progress"),
        (status = 502, description = "Agent unreachable or failed"),
    ),
    tag = "updates",
    security(("session_auth" = []), ("bearer_token" = []))
)]
pub async fn update_agent_node(
    State(state): State<AppState>,
    Path(id): Path<String>,
    body: Option<Json<UpdateActionRequest>>,
) -> Result<(StatusCode, Json<serde_json::Value>), ApiError> {
    let agent = resolve_remote_agent(&state, &id).await?;

    let restart = body.map(|b| b.restart).unwrap_or(false);
    agent.trigger_update(restart).await?;

    let status_label = if restart { "restarting" } else { "staging" };
    Ok((StatusCode::ACCEPTED, Json(json!({ "status": status_label, "node_id": id }))))
}

#[utoipa::path(
    post,
    path = "/nodes/{id}/restart",
    params(("id" = String, Path, description = "Agent node ID")),
    description = "Apply a staged update and restart a remote agent node.",
    responses(
        (status = 202, description = "Agent restart started"),
        (status = 400, description = "Invalid node"),
        (status = 409, description = "Agent update already in progress"),
        (status = 502, description = "Agent unreachable or failed"),
    ),
    tag = "updates",
    security(("session_auth" = []), ("bearer_token" = []))
)]
pub async fn restart_agent_node(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<(StatusCode, Json<serde_json::Value>), ApiError> {
    let agent = resolve_remote_agent(&state, &id).await?;
    agent.restart_agent().await?;
    Ok((StatusCode::ACCEPTED, Json(json!({ "status": "restarting", "node_id": id }))))
}

#[utoipa::path(
    get,
    path = "/nodes/{id}/update/logs",
    params(("id" = String, Path, description = "Agent node ID")),
    description = "Fetch updater logs and pending-restart state from a remote agent node.",
    responses(
        (status = 200, body = UpdateLogsResponse),
        (status = 400, description = "Invalid node"),
        (status = 502, description = "Agent unreachable or failed"),
    ),
    tag = "updates",
    security(("session_auth" = []), ("bearer_token" = []))
)]
pub async fn agent_update_logs(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let agent = resolve_remote_agent(&state, &id).await?;
    let s = agent.update_status().await?;
    Ok(Json(json!({
        "lines": s.lines,
        "running": s.running,
        "exit_code": s.exit_code,
        "pending_restart": s.pending_restart,
    })))
}
