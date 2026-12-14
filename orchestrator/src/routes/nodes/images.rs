use axum::{
    Json,
    extract::{Path, State},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use serde::Serialize;

use crate::AppState;
use litebin_common::error::ApiError;
use litebin_common::types::{ImageStats, Node};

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
