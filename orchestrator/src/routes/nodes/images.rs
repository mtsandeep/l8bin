use axum::{
    Json,
    extract::{Path, Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use serde::{Deserialize, Serialize};

use crate::AppState;
use litebin_common::error::ApiError;
use litebin_common::types::{ImageStats, Node};

/// `node_layers` cache TTL.
const NODE_LAYERS_TTL_SECS: i64 = 60;

#[derive(Serialize, utoipa::ToSchema)]
pub struct NodeImageStatsResponse {
    pub node_id: String,
    pub node_name: String,
    pub image_stats: ImageStats,
}

#[utoipa::path(
    get,
    path = "/nodes/image-stats",
    description = "Image statistics (counts, sizes, dangling) for each node.",
    responses(
        (status = 200, description = "Image statistics per node", body = Vec<NodeImageStatsResponse>),
        (status = 500, description = "Internal server error"),
    ),
    tag = "nodes",
    security(("session_auth" = [])),
)]
pub async fn node_image_stats(State(state): State<AppState>) -> impl IntoResponse {
    let mut results = Vec::new();

    // Local node
    let stats = state.docker.image_stats().await;
    let name = sqlx::query_scalar::<_, String>("SELECT name FROM nodes WHERE id = 'local'")
        .fetch_optional(&state.db)
        .await
        .ok()
        .flatten()
        .unwrap_or_else(|| "local".to_string());

    results.push(NodeImageStatsResponse { node_id: "local".to_string(), node_name: name, image_stats: stats });

    // Remote nodes: query online nodes only (offline ones have no agent and would
    // hang on connect), concurrently with a short timeout so one slow node stalls
    // at most 5s.
    let nodes =
        match sqlx::query_as::<_, Node>("SELECT * FROM nodes WHERE id != 'local' AND status = 'online' ORDER BY name")
            .fetch_all(&state.db)
            .await
        {
            Ok(nodes) => nodes,
            Err(e) => {
                tracing::warn!(error = %e, "failed to fetch remote nodes for image stats");
                return (StatusCode::OK, Json(results)).into_response();
            }
        };

    let fetches = nodes.iter().map(|node| {
        let node_id = node.id.clone();
        let node_name = node.name.clone();
        let node_clients = state.node_clients.clone();
        let config = state.config.clone();
        async move {
            let client = crate::nodes::client::get_node_client(&node_clients, &node_id).ok()?;
            let agent = crate::nodes::client::AgentClient::new(client, node, &config);
            let health = match agent.health_within(litebin_common::timeouts::AGENT_REPORT).await {
                Ok(h) => h,
                Err(crate::nodes::client::AgentClientError::Status { code, .. }) => {
                    tracing::warn!(node_id = %node_id, status = %code, "agent returned non-success for image stats");
                    return None;
                }
                Err(_) => return None,
            };
            Some(NodeImageStatsResponse { node_id, node_name, image_stats: health.image_stats })
        }
    });

    for r in futures_util::future::join_all(fetches).await.into_iter().flatten() {
        results.push(r);
    }

    (StatusCode::OK, Json(results)).into_response()
}

#[utoipa::path(
    post,
    path = "/nodes/{id}/images/prune",
    description = "Prune dangling images on a node and report reclaimed bytes.",
    params(
        ("id" = String, Path, description = "Node ID"),
    ),
    responses(
        (status = 200, description = "Images pruned"),
        (status = 404, description = "Node not found"),
        (status = 500, description = "Internal server error"),
        (status = 503, description = "Service unavailable"),
    ),
    tag = "nodes",
    security(("session_auth" = [])),
)]
pub async fn prune_node_images(State(state): State<AppState>, Path(id): Path<String>) -> Result<Response, ApiError> {
    if id == "local" {
        let reclaimed = state
            .docker
            .prune_dangling_images()
            .await
            .map_err(|e| ApiError::internal(format!("failed to prune images: {e}")))?;
        Ok((StatusCode::OK, Json(serde_json::json!({ "bytes_reclaimed": reclaimed }))).into_response())
    } else {
        let node = sqlx::query_as::<_, Node>("SELECT * FROM nodes WHERE id = ?")
            .bind(&id)
            .fetch_optional(&state.db)
            .await?
            .ok_or_else(|| ApiError::not_found(format!("node '{}' not found", id)))?;

        let client = crate::nodes::client::get_node_client(&state.node_clients, &id)
            .map_err(|e| ApiError::service_unavailable(format!("node client not available: {e}")))?;

        let agent = crate::nodes::client::AgentClient::new(client, &node, &state.config);
        let body = agent
            .prune_images()
            .await
            .map_err(|e| ApiError::service_unavailable(format!("failed to prune images on agent: {e}")))?;
        Ok((StatusCode::OK, body).into_response())
    }
}

// ── Image layers ─────────────────────────────────────────────────────────────

#[derive(Deserialize, utoipa::IntoParams)]
pub struct LayersQueryParams {
    /// Bypass the cached inventory.
    pub refresh: Option<bool>,
}

#[derive(Serialize, utoipa::ToSchema)]
pub struct NodeLayersResponse {
    pub node_id: String,
    /// Sorted layer diffIDs present in the node's Docker store.
    pub layers: Vec<String>,
    /// RFC 3339, UTC.
    pub refreshed_at: String,
}

#[derive(Deserialize, utoipa::ToSchema)]
pub struct LayerCheckRequest {
    /// Layer diffIDs (`sha256:…`) to look for.
    pub layers: Vec<String>,
}

#[derive(Serialize, utoipa::ToSchema)]
pub struct LayerCheckResponse {
    pub present: Vec<String>,
    pub missing: Vec<String>,
}

/// Read the inventory from Docker (local) or the agent.
async fn fetch_node_layers(state: &AppState, node_id: &str) -> Result<Vec<String>, ApiError> {
    if node_id == "local" {
        return state
            .docker
            .node_layer_inventory()
            .await
            .map_err(|e| ApiError::internal(format!("failed to read local image layers: {e}")));
    }

    let node = sqlx::query_as::<_, Node>("SELECT * FROM nodes WHERE id = ?")
        .bind(node_id)
        .fetch_optional(&state.db)
        .await?
        .ok_or_else(|| ApiError::not_found(format!("node '{node_id}' not found")))?;

    let client = crate::nodes::client::get_node_client(&state.node_clients, node_id)
        .map_err(|e| ApiError::service_unavailable(format!("node client not available: {e}")))?;

    let agent = crate::nodes::client::AgentClient::new(client, &node, &state.config);
    let resp = agent
        .image_layers_all()
        .await
        .map_err(|e| ApiError::service_unavailable(format!("failed to read layer inventory from agent: {e}")))?;
    Ok(resp.layers)
}

/// Cached node inventory; refreshed when stale or `refresh` is set.
async fn node_layers_cached(state: &AppState, node_id: &str, refresh: bool) -> Result<(Vec<String>, i64), ApiError> {
    let cached: Option<(String, i64)> =
        sqlx::query_as("SELECT layers, refreshed_at FROM node_layers WHERE node_id = ?")
            .bind(node_id)
            .fetch_optional(&state.db)
            .await?;

    let now = chrono::Utc::now().timestamp();
    if !refresh
        && let Some((layers_json, refreshed_at)) = &cached
        && now - *refreshed_at < NODE_LAYERS_TTL_SECS
        && let Ok(layers) = serde_json::from_str::<Vec<String>>(layers_json)
    {
        return Ok((layers, *refreshed_at));
    }

    let layers = fetch_node_layers(state, node_id).await?;
    let layers_json =
        serde_json::to_string(&layers).map_err(|e| ApiError::internal(format!("failed to encode layers: {e}")))?;
    sqlx::query(
        "INSERT INTO node_layers (node_id, layers, refreshed_at) VALUES (?, ?, ?) \
         ON CONFLICT(node_id) DO UPDATE SET layers = excluded.layers, refreshed_at = excluded.refreshed_at",
    )
    .bind(node_id)
    .bind(&layers_json)
    .bind(now)
    .execute(&state.db)
    .await?;

    Ok((layers, now))
}

fn rfc3339_utc(epoch_secs: i64) -> String {
    chrono::DateTime::<chrono::Utc>::from_timestamp(epoch_secs, 0)
        .map(|dt| dt.to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
        .unwrap_or_default()
}

/// Layer inventory for a node (cached; refreshes from the node when stale).
pub async fn node_layer_inventory(state: &AppState, node_id: &str) -> Result<Vec<String>, ApiError> {
    Ok(node_layers_cached(state, node_id, false).await?.0)
}

#[utoipa::path(
    get,
    path = "/nodes/{id}/layers",
    description = "Layer diffIDs present in a node's Docker store (briefly cached).",
    params(
        ("id" = String, Path, description = "Node ID"),
        LayersQueryParams,
    ),
    responses(
        (status = 200, description = "Layer inventory", body = NodeLayersResponse),
        (status = 404, description = "Node not found"),
        (status = 500, description = "Internal server error"),
        (status = 503, description = "Node unavailable"),
    ),
    tag = "nodes",
    security(("session_auth" = []), ("bearer_token" = [])),
)]
pub async fn node_layers(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(params): Query<LayersQueryParams>,
) -> Result<Json<NodeLayersResponse>, ApiError> {
    let (layers, refreshed_at) = node_layers_cached(&state, &id, params.refresh.unwrap_or(false)).await?;
    Ok(Json(NodeLayersResponse { node_id: id, layers, refreshed_at: rfc3339_utc(refreshed_at) }))
}

#[utoipa::path(
    post,
    path = "/nodes/{id}/layers/check",
    description = "Split layer diffIDs into those the node has and those it misses.",
    params(
        ("id" = String, Path, description = "Node ID"),
        LayersQueryParams,
    ),
    request_body = LayerCheckRequest,
    responses(
        (status = 200, description = "Present / missing layer split", body = LayerCheckResponse),
        (status = 400, description = "Invalid layer list"),
        (status = 404, description = "Node not found"),
        (status = 500, description = "Internal server error"),
        (status = 503, description = "Node unavailable"),
    ),
    tag = "nodes",
    security(("session_auth" = []), ("bearer_token" = [])),
)]
pub async fn check_node_layers(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(params): Query<LayersQueryParams>,
    Json(req): Json<LayerCheckRequest>,
) -> Result<Json<LayerCheckResponse>, ApiError> {
    if let Some(bad) = req.layers.iter().find(|l| !l.starts_with("sha256:")) {
        return Err(ApiError::bad_request(format!("layers must be diffIDs (sha256:…); got '{bad}'")));
    }

    let (inventory, _) = node_layers_cached(&state, &id, params.refresh.unwrap_or(false)).await?;
    let have: std::collections::HashSet<&str> = inventory.iter().map(String::as_str).collect();

    let mut present = Vec::new();
    let mut missing = Vec::new();
    for layer in &req.layers {
        if have.contains(layer.as_str()) {
            present.push(layer.clone());
        } else {
            missing.push(layer.clone());
        }
    }
    Ok(Json(LayerCheckResponse { present, missing }))
}
