mod cache;
mod connect;
mod images;

use axum::{
    Json,
    extract::{Path, State},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use serde::{Deserialize, Serialize};
use sha2::Digest;
use std::sync::Arc;

use crate::AppState;
use crate::nodes::client::build_node_client;
use litebin_common::error::ApiError;
use litebin_common::types::{Node, NodeStatus};

pub use cache::*;
pub use connect::*;
pub use images::*;

#[derive(Deserialize, utoipa::ToSchema)]
pub struct CreateNodeRequest {
    pub name: String,
    pub host: String,
    pub agent_port: Option<i64>,
    pub region: Option<String>,
    pub public_ip: Option<String>,
}

#[derive(Deserialize, utoipa::ToSchema)]
pub struct UpdateNodeRequest {
    pub name: Option<String>,
    pub host: Option<String>,
    pub agent_port: Option<i64>,
    pub region: Option<String>,
    pub public_ip: Option<String>,
}

// Kept for the OpenAPI document — handlers return `ApiError`. A doc comment
// here would become the schema's public description.
#[derive(Serialize, utoipa::ToSchema)]
pub struct ErrorResponse {
    pub error: String,
}

#[derive(Serialize, utoipa::ToSchema)]
pub struct ConflictResponse {
    pub error: String,
    pub project_ids: Vec<String>,
}

#[derive(Serialize, utoipa::ToSchema)]
pub struct NodeResponse {
    #[serde(flatten)]
    pub node: Node,
    pub recommended: bool,
}

fn recommended_node_id(nodes: &[Node]) -> Option<String> {
    let online: Vec<&Node> = nodes.iter().filter(|n| n.status == NodeStatus::Online).collect();
    if online.is_empty() {
        return None;
    }

    const MIN_DISK_FREE: i64 = 2 * 1024 * 1024 * 1024; // 2 GB

    let best = online.iter().min_by_key(|n| {
        let total = n.total_memory.unwrap_or(0).max(1);
        let available = n.available_memory.unwrap_or(0);
        let mem_used_pct = ((total.saturating_sub(available)) * 100) / total;
        let load_score = mem_used_pct + (n.container_count * 10);
        let disk_penalty = if n.disk_free.unwrap_or(0) < MIN_DISK_FREE { 1000 } else { 0 };
        load_score + disk_penalty
    });

    best.map(|n| n.id.clone())
}

#[utoipa::path(
    get,
    path = "/nodes",
    description = "List all nodes with health/resource info; flags the recommended node for new deploys.",
    responses(
        (status = 200, description = "List of nodes", body = Vec<NodeResponse>),
        (status = 500, description = "Internal server error"),
    ),
    tag = "nodes",
    security(("session_auth" = [])),
)]
pub async fn list_nodes(State(state): State<AppState>) -> Result<Json<Vec<NodeResponse>>, ApiError> {
    let nodes = sqlx::query_as::<_, Node>("SELECT * FROM nodes ORDER BY created_at ASC").fetch_all(&state.db).await?;
    let rec_id = recommended_node_id(&nodes);
    let response: Vec<NodeResponse> =
        nodes.into_iter().map(|node| NodeResponse { recommended: rec_id.as_deref() == Some(&node.id), node }).collect();
    Ok(Json(response))
}

#[utoipa::path(
    post,
    path = "/nodes",
    request_body = CreateNodeRequest,
    description = "Register an agent node; returns the agent secret once for configuring the agent.",
    responses(
        (status = 201, description = "Node created"),
        (status = 500, description = "Internal server error"),
    ),
    tag = "nodes",
    security(("session_auth" = [])),
)]
pub async fn create_node(
    State(state): State<AppState>,
    Json(req): Json<CreateNodeRequest>,
) -> Result<(StatusCode, Json<serde_json::Value>), ApiError> {
    let agent_port = req.agent_port.unwrap_or(5083);

    // Generate a new node ID and shared secret
    let node_id = uuid::Uuid::new_v4().to_string();
    let agent_secret = hex::encode(sha2::Sha256::digest(uuid::Uuid::new_v4().to_string()));
    let now = chrono::Utc::now().timestamp();
    let region = req.region.clone();

    // Insert node with pending_setup status — no health check yet
    sqlx::query(
        r#"
        INSERT INTO nodes (id, name, host, public_ip, agent_port, region, status, fail_count, agent_secret, created_at, updated_at)
        VALUES (?, ?, ?, ?, ?, ?, 'pending_setup', 0, ?, ?, ?)
        "#,
    )
    .bind(&node_id)
    .bind(&req.name)
    .bind(&req.host)
    .bind(&req.public_ip)
    .bind(agent_port)
    .bind(&region)
    .bind(&agent_secret)
    .bind(now)
    .bind(now)
    .execute(&state.db)
    .await?;

    // Build mTLS client and add to pool for future connect calls
    if let Ok(client) =
        build_node_client(&state.config.ca_cert_path, &state.config.client_cert_path, &state.config.client_key_path)
    {
        state.node_clients.insert(node_id.clone(), Arc::new(client));
    }

    // Fetch the created node
    let node = sqlx::query_as::<_, Node>("SELECT * FROM nodes WHERE id = ?")
        .bind(&node_id)
        .fetch_one(&state.db)
        .await
        .map_err(|e| ApiError::internal(format!("failed to fetch created node: {e}")))?;

    // Return the secret in the response (shown only once at creation)
    let mut response = serde_json::to_value(&node).unwrap_or_default();
    response["agent_secret"] = serde_json::Value::String(agent_secret);

    Ok((StatusCode::CREATED, Json(response)))
}

#[utoipa::path(
    patch,
    path = "/nodes/{id}",
    request_body = UpdateNodeRequest,
    description = "Update a node's display name, host/IP, agent port, region, or public IP.",
    params(
        ("id" = String, Path, description = "Node ID"),
    ),
    responses(
        (status = 200, description = "Node updated", body = Node),
        (status = 400, description = "Bad request"),
        (status = 404, description = "Node not found"),
        (status = 500, description = "Internal server error"),
    ),
    tag = "nodes",
    security(("session_auth" = [])),
)]
pub async fn update_node(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<UpdateNodeRequest>,
) -> Result<Json<Node>, ApiError> {
    let existing = sqlx::query_as::<_, Node>("SELECT * FROM nodes WHERE id = ?")
        .bind(&id)
        .fetch_optional(&state.db)
        .await?
        .ok_or_else(|| ApiError::not_found(format!("node '{id}' not found")))?;

    if id == "local" && (req.host.is_some() || req.agent_port.is_some()) {
        return Err(ApiError::bad_request("cannot change host or agent port on the local node"));
    }

    let name = match req.name {
        Some(n) => {
            let trimmed = n.trim().to_string();
            if trimmed.is_empty() {
                return Err(ApiError::bad_request("name cannot be empty"));
            }
            trimmed
        }
        None => existing.name.clone(),
    };

    let host = match req.host {
        Some(h) => {
            let trimmed = h.trim().to_string();
            if trimmed.is_empty() {
                return Err(ApiError::bad_request("host cannot be empty"));
            }
            trimmed
        }
        None => existing.host.clone(),
    };

    let agent_port = match req.agent_port {
        Some(p) if !(1..=65535).contains(&p) => {
            return Err(ApiError::bad_request("agent_port must be between 1 and 65535"));
        }
        Some(p) => p,
        None => existing.agent_port,
    };

    let region = match req.region {
        Some(r) => {
            let trimmed = r.trim().to_string();
            if trimmed.is_empty() { None } else { Some(trimmed) }
        }
        None => existing.region.clone(),
    };

    let public_ip = match req.public_ip {
        Some(ip) => {
            let trimmed = ip.trim().to_string();
            if trimmed.is_empty() { None } else { Some(trimmed) }
        }
        None => existing.public_ip.clone(),
    };

    let address_changed = host != existing.host || agent_port != existing.agent_port;
    let fail_count = if address_changed { 0 } else { existing.fail_count };
    let now = chrono::Utc::now().timestamp();

    sqlx::query(
        "UPDATE nodes SET name = ?, host = ?, agent_port = ?, region = ?, public_ip = ?, fail_count = ?, updated_at = ? WHERE id = ?",
    )
    .bind(&name)
    .bind(&host)
    .bind(agent_port)
    .bind(&region)
    .bind(&public_ip)
    .bind(fail_count)
    .bind(now)
    .bind(&id)
    .execute(&state.db)
    .await?;

    let node = sqlx::query_as::<_, Node>("SELECT * FROM nodes WHERE id = ?").bind(&id).fetch_one(&state.db).await?;
    Ok(Json(node))
}

#[utoipa::path(
    delete,
    path = "/nodes/{id}",
    description = "Decommission a node; rejected while projects still run on it.",
    params(
        ("id" = String, Path, description = "Node ID"),
    ),
    responses(
        (status = 204, description = "Node deleted"),
        (status = 400, description = "Bad request"),
        (status = 409, description = "Conflict"),
        (status = 404, description = "Node not found"),
        (status = 500, description = "Internal server error"),
    ),
    tag = "nodes",
    security(("session_auth" = [])),
)]
pub async fn delete_node(State(state): State<AppState>, Path(id): Path<String>) -> Result<Response, ApiError> {
    // Reject decommissioning the local node
    if id == "local" {
        return Err(ApiError::bad_request("cannot decommission the local node"));
    }

    // Reject if any project still references this node (projects.node_id has no
    // ON DELETE CASCADE, so deleting would trip the FK). Caller must clear them first.
    let projects = sqlx::query_as::<_, (String,)>("SELECT id FROM projects WHERE node_id = ?")
        .bind(&id)
        .fetch_all(&state.db)
        .await?;

    if !projects.is_empty() {
        let project_ids: Vec<String> = projects.into_iter().map(|(pid,)| pid).collect();
        return Ok((
            StatusCode::CONFLICT,
            Json(ConflictResponse {
                error: "delete all projects on this node before removing the node".to_string(),
                project_ids,
            }),
        )
            .into_response());
    }

    // Delete node from DB
    sqlx::query("DELETE FROM nodes WHERE id = ?").bind(&id).execute(&state.db).await?;

    // Remove from client pool
    state.node_clients.remove(&id);

    Ok(StatusCode::NO_CONTENT.into_response())
}
