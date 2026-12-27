mod compose_transform;
mod import;
mod undo;

use std::collections::HashMap;

use axum::{
    Json,
    extract::{Query, State},
    http::StatusCode,
};
use axum_login::AuthSession;
use litebin_common::{
    error::ApiError,
    scan::{ScanGroup, ScanResult},
    types::Node,
};
use serde::{Deserialize, Serialize};

use crate::{AppState, auth::backend::PasswordBackend, nodes, routes::manage::get_node_from_db};
use import::import_single_group;
pub use undo::{UndoImportSummary, undo_import};
// Re-exported for utoipa's `paths!` registration, which references the
// `__path_*` struct generated next to the handler.
pub use undo::__path_undo_import;

// ── Scan ──────────────────────────────────────────────────────────────────────

#[derive(Deserialize, utoipa::IntoParams)]
pub struct ScanQuery {
    pub node_id: Option<String>,
}

#[utoipa::path(
    get,
    path = "/scan",
    description = "Find foreign (non-LiteBin) container groups on a node: local, all, or a specific node ID.",
    params(ScanQuery),
    responses(
        (status = 200, body = litebin_common::scan::ScanResult),
        (status = 404, description = "Node not found"),
    ),
    tag = "scan",
    security(("session_auth" = []))
)]
pub async fn scan_containers(
    State(state): State<AppState>,
    Query(q): Query<ScanQuery>,
) -> Result<Json<ScanResult>, ApiError> {
    let node_id = q.node_id.as_deref().unwrap_or("all");

    // ── Local scan ──────────────────────────────────────────────────────────
    let local_groups = if node_id == "local" || node_id == "all" {
        match state.docker.scan_foreign_containers().await {
            Ok(groups) => groups,
            Err(e) => {
                tracing::error!(error = %e, "scan: local scan failed");
                Vec::new()
            }
        }
    } else {
        Vec::new()
    };

    // ── Remote agent scans ──────────────────────────────────────────────────
    let agent_nodes: Vec<Node> = if node_id == "all" {
        sqlx::query_as::<_, Node>("SELECT * FROM nodes WHERE id != 'local' AND status = 'online' ORDER BY name")
            .fetch_all(&state.db)
            .await
            .unwrap_or_default()
    } else if node_id != "local" {
        // Specific agent node
        vec![get_node_from_db(&state.db, node_id).await?]
    } else {
        Vec::new()
    };

    // Fan-out to all agent nodes in parallel
    let mut agent_futures = Vec::new();
    for node in &agent_nodes {
        let node_id_owned = node.id.clone();
        let client = match nodes::client::get_node_client(&state.node_clients, &node.id) {
            Ok(c) => c,
            Err(e) => {
                tracing::warn!(node_id = %node.id, error = %e, "scan: no client for node");
                continue;
            }
        };
        let agent = nodes::client::AgentClient::new(client, node, &state.config);
        let fut = async move {
            match agent.scan().await {
                Ok(groups) => (node_id_owned, groups),
                Err(e) => {
                    tracing::warn!(error = %e, "scan: agent request failed");
                    (node_id_owned, Vec::new())
                }
            }
        };
        agent_futures.push(fut);
    }

    let agent_results: Vec<(String, Vec<ScanGroup>)> = futures_util::future::join_all(agent_futures).await;

    let mut nodes_map: HashMap<String, Vec<ScanGroup>> = HashMap::new();
    for (nid, groups) in agent_results {
        nodes_map.insert(nid, groups);
    }

    Ok(Json(ScanResult { local: local_groups, nodes: nodes_map }))
}

// ── Import ────────────────────────────────────────────────────────────────────

#[derive(Deserialize, utoipa::ToSchema)]
pub struct ImportGroupRequest {
    pub node_id: String,
    pub project_id: String,
    #[allow(dead_code)]
    pub group_key: String,
    pub public_service: Option<String>,
    pub setup_routing: bool,
    /// Full container data echoed back from the scan response.
    pub containers: Vec<litebin_common::scan::ScanContainer>,
    pub deploy_type: litebin_common::types::DeployType,
    pub compose_working_dir: Option<String>,
    pub compose_file_found: bool,
    #[allow(dead_code)]
    pub env_file_found: bool,
    pub name: Option<String>,
    pub description: Option<String>,
    /// Whether idle auto-stop applies to the imported project (default: true,
    /// the platform default). Imported services often ran 24/7 under plain
    /// Compose, so the import review lets users opt out up front.
    pub auto_stop: Option<bool>,
}

#[derive(Deserialize, utoipa::ToSchema)]
pub struct ImportRequest {
    pub groups: Vec<ImportGroupRequest>,
}

#[derive(Serialize, utoipa::ToSchema)]
pub struct ImportedGroup {
    pub project_id: String,
    pub node_id: String,
    pub containers_imported: Vec<String>,
    pub warnings: Vec<String>,
}

#[derive(Serialize, utoipa::ToSchema)]
pub struct ImportResponse {
    pub imported: Vec<ImportedGroup>,
    pub errors: Vec<String>,
}

#[utoipa::path(
    post,
    path = "/scan/import",
    request_body = ImportRequest,
    description = "Adopt scanned foreign container groups as LiteBin projects: write DB rows, resolve/rebuild compose, rewrite bind mounts, import into Docker, and optionally set up routing.",
    responses(
        (status = 200, body = ImportResponse),
        (status = 400, description = "Bad request"),
        (status = 401, description = "Unauthorized"),
    ),
    tag = "scan",
    security(("session_auth" = []))
)]
pub async fn import_containers(
    State(state): State<AppState>,
    auth_session: AuthSession<PasswordBackend>,
    Json(req): Json<ImportRequest>,
) -> Result<(StatusCode, Json<ImportResponse>), ApiError> {
    let user_id = match auth_session.user().await {
        Some(u) => u.id.clone(),
        None => return Err(ApiError::unauthorized("not authenticated")),
    };
    let mut imported = Vec::new();
    let mut global_errors = Vec::new();

    // Pre-validate: no duplicate project_ids in the batch
    let mut seen_ids = std::collections::HashSet::new();
    for group in &req.groups {
        if !seen_ids.insert(group.project_id.clone()) {
            global_errors.push(format!("duplicate project_id '{}' in import request", group.project_id));
        }
    }
    // If there were duplicates, return early — don't import any
    if !global_errors.is_empty() {
        return Ok((StatusCode::BAD_REQUEST, Json(ImportResponse { imported, errors: global_errors })));
    }

    for group in req.groups {
        match import_single_group(&state, &user_id, group).await {
            Ok((result, setup_routing)) => {
                if setup_routing {
                    let _ = state.route_sync_tx.send(());
                }
                imported.push(result);
            }
            Err(e) => {
                tracing::error!(error = %e, "import: group failed");
                global_errors.push(e);
            }
        }
    }

    Ok((StatusCode::OK, Json(ImportResponse { imported, errors: global_errors })))
}

// ── Import history ────────────────────────────────────────────────────────────

#[derive(Serialize, utoipa::ToSchema)]
pub struct ImportHistoryEntry {
    pub project_id: String,
    pub node_id: String,
    /// Display name of the project while it exists.
    pub name: Option<String>,
    pub imported_at: i64,
    /// Set when the import was undone.
    pub undone_at: Option<i64>,
    /// The project still exists (not undone, not deleted).
    pub live: bool,
    /// Undo is currently possible — the adopted containers are still the
    /// live ones (before the first redeploy).
    pub undoable: bool,
}

/// Past container imports, newest first — what was adopted, when, on which
/// node, and whether an undo is still available.
#[utoipa::path(
    get,
    path = "/scan/imports",
    description = "Import history: every project adopted from existing containers, with undo availability.",
    responses(
        (status = 200, body = Vec<ImportHistoryEntry>),
        (status = 401, description = "Unauthorized"),
    ),
    tag = "scan",
    security(("session_auth" = []))
)]
pub async fn import_history(
    State(state): State<AppState>,
    auth_session: AuthSession<PasswordBackend>,
) -> Result<Json<Vec<ImportHistoryEntry>>, ApiError> {
    if auth_session.user().await.is_none() {
        return Err(ApiError::unauthorized("not authenticated"));
    }

    // `undoable` recomputes the same condition the undo endpoint guards on:
    // service rows still carry the adopted container as their live container.
    /// (project_id, node_id, imported_at, undone_at, name, live, undoable)
    type HistoryRow = (String, String, i64, Option<i64>, Option<String>, bool, bool);
    let rows: Vec<HistoryRow> = sqlx::query_as(
        "SELECT h.project_id, h.node_id, h.imported_at, h.undone_at, p.name, \
                (p.id IS NOT NULL AND h.undone_at IS NULL) AS live, \
                EXISTS(SELECT 1 FROM project_services s \
                       WHERE s.project_id = h.project_id \
                         AND s.imported_original_name IS NOT NULL \
                         AND s.container_id = s.imported_container_id) AS undoable \
         FROM import_history h LEFT JOIN projects p ON p.id = h.project_id \
         ORDER BY h.imported_at DESC LIMIT 200",
    )
    .fetch_all(&state.db)
    .await?;

    Ok(Json(
        rows.into_iter()
            .map(|(project_id, node_id, imported_at, undone_at, name, live, undoable)| ImportHistoryEntry {
                project_id,
                node_id,
                name,
                imported_at,
                undone_at,
                live,
                undoable,
            })
            .collect(),
    ))
}
