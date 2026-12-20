use axum::{
    Json,
    extract::{Path, State},
};
use std::sync::Arc;

use crate::AppState;
use crate::nodes::client::build_node_client;
use litebin_common::error::ApiError;
use litebin_common::types::{HealthReport, Node, NodeStatus};

#[utoipa::path(
    post,
    path = "/nodes/{id}/connect",
    description = "Health-check an agent over mTLS, push its config, and transition it to online.",
    params(
        ("id" = String, Path, description = "Node ID"),
    ),
    responses(
        (status = 200, description = "Node connected", body = Node),
        (status = 404, description = "Node not found"),
        (status = 409, description = "Node status conflict"),
        (status = 422, description = "Unprocessable entity"),
        (status = 503, description = "Service unavailable"),
    ),
    tag = "nodes",
    security(("session_auth" = [])),
)]
pub async fn connect_node(State(state): State<AppState>, Path(id): Path<String>) -> Result<Json<Node>, ApiError> {
    // Look up node from DB
    let node = sqlx::query_as::<_, Node>("SELECT * FROM nodes WHERE id = ?")
        .bind(&id)
        .fetch_optional(&state.db)
        .await?
        .ok_or_else(|| ApiError::not_found("node not found"))?;

    // Already online — return 200 OK idempotently
    if node.status == NodeStatus::Online {
        return Ok(Json(node));
    }

    // Only connect pending_setup or offline nodes
    if node.status != NodeStatus::PendingSetup && node.status != NodeStatus::Offline {
        return Err(ApiError::conflict(format!(
            "node status is '{}', expected 'pending_setup' or 'offline'",
            node.status
        )));
    }

    // Get or build mTLS client
    let client = match crate::nodes::client::get_node_client(&state.node_clients, &id) {
        Ok(c) => c,
        Err(_) => {
            let c = build_node_client(
                &state.config.ca_cert_path,
                &state.config.client_cert_path,
                &state.config.client_key_path,
            )
            .map_err(|e| ApiError::service_unavailable(format!("cannot build mTLS client: {e}")))?;
            let arc = Arc::new(c);
            state.node_clients.insert(id.clone(), arc.clone());
            arc
        }
    };

    // Health check via mTLS
    let agent = crate::nodes::client::AgentClient::new(client, &node, &state.config);
    let health: HealthReport =
        agent.health().await.map_err(|e| ApiError::unprocessable_entity(format!("failed to connect to agent: {e}")))?;

    // Push config to agent via POST /internal/register
    let secret = node.agent_secret.clone().unwrap_or_default();
    let register_request = litebin_common::agent_api::RegisterRequest {
        node_id: node.id.clone(),
        secret,
        domain: state.platform.domain(),
        wake_report_url: format_wake_report_url(&state),
        heartbeat_url: format_heartbeat_url(&state),
    };

    agent
        .register(&register_request)
        .await
        .map_err(|e| ApiError::unprocessable_entity(format!("agent rejected registration: {e}")))?;

    // Update node status to online
    let now = chrono::Utc::now().timestamp();
    if let Err(e) = sqlx::query(
        "UPDATE nodes SET status = 'online', fail_count = 0, total_memory = ?, total_cpu = ?, public_ip = ?, architecture = ?, version = ?, protocol_version = ?, backup_capable = ?, last_seen_at = ?, updated_at = ? WHERE id = ?",
    )
    .bind(health.memory_total as i64)
    .bind(health.cpu_cores as f64)
    .bind(&health.public_ip)
    .bind(&health.architecture)
    .bind(&health.version)
    .bind(health.protocol_version as i64)
    .bind(health.backup_capable as i64)
    .bind(now)
    .bind(now)
    .bind(&id)
    .execute(&state.db)
    .await
    {
        tracing::warn!(node_id = %id, error = %e, "nodes: failed to update node status on manual connect");
    }

    let updated_node = sqlx::query_as::<_, Node>("SELECT * FROM nodes WHERE id = ?")
        .bind(&id)
        .fetch_one(&state.db)
        .await
        .map_err(|e| ApiError::internal(format!("failed to fetch updated node: {e}")))?;

    Ok(Json(updated_node))
}

/// Build the wake_report_url for agents to POST to.
pub fn format_wake_report_url(state: &AppState) -> String {
    wake_report_url_from(&state.config, &state.platform.poke_subdomain(), &state.platform.domain())
}

/// Build the heartbeat_url for agents to POST activity data to.
pub fn format_heartbeat_url(state: &AppState) -> String {
    heartbeat_url_from(&state.config, &state.platform.poke_subdomain(), &state.platform.domain())
}

/// Stateless URL builders, usable outside an AppState (recovery subcommands).
pub fn wake_report_url_from(config: &crate::config::Config, poke_subdomain: &str, domain: &str) -> String {
    if config.ca_cert_path.is_empty() {
        // Dev mode: direct to orchestrator over HTTP
        format!("http://localhost:{}{}", config.port, litebin_common::types::WAKE_REPORT_PATH)
    } else {
        // Production: route through Caddy (port 443) for proper TLS
        format!("https://{}.{}{}", poke_subdomain, domain, litebin_common::types::WAKE_REPORT_PATH)
    }
}

pub fn heartbeat_url_from(config: &crate::config::Config, poke_subdomain: &str, domain: &str) -> String {
    if config.ca_cert_path.is_empty() {
        format!("http://localhost:{}{}", config.port, litebin_common::types::HEARTBEAT_PATH)
    } else {
        // Production: route through Caddy (port 443) for proper TLS
        format!("https://{}.{}{}", poke_subdomain, domain, litebin_common::types::HEARTBEAT_PATH)
    }
}

/// Push /internal/register to all online remote agents with current platform domain + URLs.
/// Returns (success_count, error messages).
pub async fn reregister_online_agents(state: &AppState) -> (usize, Vec<String>) {
    let domain = state.platform.domain();
    reregister_nodes(
        &state.db,
        &state.config,
        &state.node_clients,
        &domain,
        format_wake_report_url(state),
        format_heartbeat_url(state),
    )
    .await
}

/// Core of [`reregister_online_agents`] without an AppState — used by the
/// `set-domain` recovery subcommand.
pub async fn reregister_nodes(
    db: &sqlx::SqlitePool,
    config: &crate::config::Config,
    node_clients: &Arc<dashmap::DashMap<String, Arc<reqwest::Client>>>,
    domain: &str,
    wake_report_url: String,
    heartbeat_url: String,
) -> (usize, Vec<String>) {
    let nodes = match sqlx::query_as::<_, Node>("SELECT * FROM nodes WHERE status = 'online' AND id != 'local'")
        .fetch_all(db)
        .await
    {
        Ok(n) => n,
        Err(e) => return (0, vec![format!("failed to list nodes: {e}")]),
    };

    let mut ok = 0usize;
    let mut errs = Vec::new();

    for node in nodes {
        let client = match crate::nodes::client::get_node_client(node_clients, &node.id) {
            Ok(c) => c,
            Err(_) => {
                match build_node_client(&config.ca_cert_path, &config.client_cert_path, &config.client_key_path) {
                    Ok(c) => {
                        let arc = Arc::new(c);
                        node_clients.insert(node.id.clone(), arc.clone());
                        arc
                    }
                    Err(e) => {
                        errs.push(format!("node {}: cannot build client: {e}", node.id));
                        continue;
                    }
                }
            }
        };

        let agent = crate::nodes::client::AgentClient::new(client, &node, config);
        let secret = node.agent_secret.clone().unwrap_or_default();
        let register_request = litebin_common::agent_api::RegisterRequest {
            node_id: node.id.clone(),
            secret,
            domain: domain.to_string(),
            wake_report_url: wake_report_url.clone(),
            heartbeat_url: heartbeat_url.clone(),
        };

        match agent.register(&register_request).await {
            Ok(()) => {
                ok += 1;
                tracing::info!(node_id = %node.id, "re-registered agent with new platform domain");
            }
            Err(e) => {
                errs.push(format!("node {}: failed to register: {e}", node.id));
            }
        }
    }

    (ok, errs)
}
