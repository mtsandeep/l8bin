use axum::{
    Json,
    extract::{Path, State},
};
use axum_login::AuthSession;
use litebin_common::types::project_network_name;
use litebin_common::{agent_api::ContainerUndoSpec, error::ApiError};
use serde::Serialize;
use std::sync::Arc;
use tokio::sync::Semaphore;

use crate::{AppState, auth::backend::PasswordBackend, nodes, routes::manage::get_node_from_db};

#[derive(Serialize, utoipa::ToSchema)]
pub struct UndoImportSummary {
    pub project_id: String,
    /// Pre-import container names restored.
    pub renamed: Vec<String>,
    /// Non-fatal issues (e.g. a container already gone).
    pub warnings: Vec<String>,
}

/// Revert a container import: rename the adopted containers back to their
/// pre-import names, drop the managed network and the copied project
/// directory, and delete the project rows. Containers keep running the whole
/// time — import never stopped them and neither does undo.
///
/// Only valid while the live `container_id` of every service still matches the
/// container that was adopted (`imported_container_id`); a redeploy recreates
/// containers and forfeits undo — delete the project instead.
#[utoipa::path(
    post,
    path = "/projects/{id}/undo-import",
    params(("id" = String, Path, description = "Project id")),
    description = "Revert a container import: containers are renamed back to their original names (never stopped), the managed network and copied project dir are removed, and the project rows are deleted.",
    responses(
        (status = 200, body = UndoImportSummary),
        (status = 400, description = "Not an imported project, or already undone"),
        (status = 409, description = "Containers were recreated since import (redeploy), or a lifecycle operation owns the project"),
        (status = 401, description = "Unauthorized"),
    ),
    tag = "scan",
    security(("session_auth" = []))
)]
pub async fn undo_import(
    State(state): State<AppState>,
    auth_session: AuthSession<PasswordBackend>,
    Path(project_id): Path<String>,
) -> Result<Json<UndoImportSummary>, ApiError> {
    if auth_session.user().await.is_none() {
        return Err(ApiError::unauthorized("not authenticated"));
    }

    // Same per-project lock as start/stop/recreate — a start creating
    // containers while undo deletes the rows would orphan them. Non-blocking:
    // a busy project answers 409 immediately.
    let semaphore =
        state.project_locks.entry(project_id.clone()).or_insert_with(|| Arc::new(Semaphore::new(1))).clone();
    let _permit = semaphore.try_acquire_owned().map_err(|_| {
        ApiError::conflict(format!(
            "project '{project_id}' has an operation in progress — wait for it to finish before undoing the import"
        ))
    })?;

    let project = sqlx::query_as::<_, crate::db::models::Project>("SELECT * FROM projects WHERE id = ?")
        .bind(&project_id)
        .fetch_optional(&state.db)
        .await?
        .ok_or_else(|| ApiError::not_found(format!("project '{}' not found", project_id)))?;
    crate::routes::project_backup::ensure_project_not_staged(&state, &project.id).await?;

    use litebin_common::types::ProjectStatus;
    if matches!(
        project.status,
        ProjectStatus::Pending
            | ProjectStatus::Starting
            | ProjectStatus::Deploying
            | ProjectStatus::Migrating
            | ProjectStatus::Exporting
            | ProjectStatus::Stopping
            | ProjectStatus::Importing
    ) {
        return Err(ApiError::conflict(format!(
            "project '{}' is {} — wait for it to finish before undoing the import",
            project_id, project.status
        )));
    }

    // Recreated groups have no undo markers (their originals are gone) — read
    // the history first so that 409 isn't shadowed by the 400 below.
    let recreated: i64 = sqlx::query_scalar("SELECT recreated_services FROM import_history WHERE project_id = ?")
        .bind(&project_id)
        .fetch_optional(&state.db)
        .await?
        .unwrap_or(0);
    if recreated > 0 {
        return Err(ApiError::conflict(
            "this import recreated services (their original containers no longer exist) — undo is unavailable; delete the project instead",
        ));
    }

    // (service_name, container_id, imported_original_name, imported_container_id)
    let rows: Vec<(String, Option<String>, String, Option<String>)> = sqlx::query_as(
        "SELECT service_name, container_id, imported_original_name, imported_container_id \
         FROM project_services WHERE project_id = ? AND imported_original_name IS NOT NULL",
    )
    .bind(&project_id)
    .fetch_all(&state.db)
    .await?;
    if rows.is_empty() {
        return Err(ApiError::bad_request(format!(
            "project '{}' was not created by a container import, or the import was already undone",
            project_id
        )));
    }

    // Every service row must be an adopted one: a row without markers was
    // recreated or added later — undo would leave it behind.
    let total_services: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM project_services WHERE project_id = ?")
        .bind(&project_id)
        .fetch_one(&state.db)
        .await?;
    if rows.len() as i64 != total_services {
        return Err(ApiError::conflict(format!(
            "some services in '{}' were not adopted by the import — undo is unavailable; delete the project instead",
            project_id
        )));
    }

    // Guard: undo is only safe on the exact containers that were adopted. A
    // redeploy writes a new container_id into the same row — renaming that
    // container back would hijack it.
    for (service, current, _original, imported) in &rows {
        if current.as_deref() != imported.as_deref() || current.as_deref().is_none_or(str::is_empty) {
            return Err(ApiError::conflict(format!(
                "service '{service}' no longer runs the container that was imported (redeployed?) — undo is only available before the first redeploy; delete the project instead"
            )));
        }
    }

    let specs: Vec<ContainerUndoSpec> = rows
        .iter()
        .filter_map(|(service, current, original, _)| {
            current.clone().map(|container_id| ContainerUndoSpec {
                container_id,
                original_name: original.clone(),
                managed_name: litebin_common::types::container_name(&project_id, service, None),
            })
        })
        .collect();

    let (renamed, warnings) =
        perform_import_undo(&state, &project_id, project.node_id.as_deref(), specs, Vec::new()).await?;

    // Rows go last — the FK cascade removes services, volumes, routes, and
    // capabilities. One transaction with the history mark so neither lands alone.
    let mut tx = state.db.begin().await.map_err(|e| ApiError::internal(format!("db begin: {e}")))?;
    sqlx::query("DELETE FROM projects WHERE id = ?")
        .bind(&project_id)
        .execute(&mut *tx)
        .await
        .map_err(|e| ApiError::internal(format!("delete project rows: {e}")))?;
    sqlx::query("UPDATE import_history SET undone_at = ? WHERE project_id = ? AND undone_at IS NULL")
        .bind(chrono::Utc::now().timestamp())
        .bind(&project_id)
        .execute(&mut *tx)
        .await
        .map_err(|e| ApiError::internal(format!("mark import undone: {e}")))?;
    tx.commit().await.map_err(|e| ApiError::internal(format!("db commit undo: {e}")))?;
    let _ = state.route_sync_tx.send(());

    tracing::info!(project_id = %project_id, renamed = renamed.len(), "import undone");
    Ok(Json(UndoImportSummary { project_id, renamed, warnings }))
}

/// The Docker/filesystem side of an import undo: rename containers back (only
/// those still carrying the managed name), drop the managed network, and
/// remove the copied project directory. Shared by the undo endpoint and the
/// import failure rollback (`remove_names` carries the sanitized replacements
/// a failed recreate step created — stopped and removed, never renamed).
/// Never stops adopted containers.
pub(super) async fn perform_import_undo(
    state: &AppState,
    project_id: &str,
    node_id: Option<&str>,
    specs: Vec<ContainerUndoSpec>,
    remove_names: Vec<String>,
) -> Result<(Vec<String>, Vec<String>), ApiError> {
    let network_name = project_network_name(project_id, None);
    let mut renamed = Vec::new();
    let mut warnings = Vec::new();

    let is_remote = node_id.map(|n| n != "local").unwrap_or(false);
    if is_remote {
        let node_id = node_id.unwrap_or("local");
        let node = get_node_from_db(&state.db, node_id).await?;
        let client = nodes::client::get_node_client(&state.node_clients, &node.id)
            .map_err(|e| ApiError::bad_request(format!("no client for node {node_id}: {e}")))?;
        let agent = nodes::client::AgentClient::new(client, &node, &state.config);
        let resp = agent
            .undo_import(&litebin_common::agent_api::UndoImportRequest {
                project_id: project_id.to_string(),
                network_name,
                containers: specs,
                remove_names,
            })
            .await
            .map_err(|e| ApiError::bad_request(format!("agent undo-import failed: {e}")))?;
        (renamed, warnings) = (resp.renamed, resp.warnings);
        // The master copy mirrors the agent-side project dir — drop it with them.
        let _ = std::fs::remove_dir_all(litebin_common::types::projects_dir().join(project_id));
    } else {
        for spec in &specs {
            // Only rename back containers that still carry the managed name —
            // idempotent undo that never touches a foreign name.
            let name = state
                .docker
                .inspect_container(&spec.container_id)
                .await
                .ok()
                .and_then(|info| info.name)
                .map(|n| n.trim_start_matches('/').to_string());
            match name.as_deref() {
                Some(n) if n == spec.managed_name => {
                    match state.docker.rename_container(&spec.container_id, &spec.original_name).await {
                        Ok(()) => renamed.push(spec.original_name.clone()),
                        Err(e) => {
                            warnings.push(format!("rename {} back to {}: {}", spec.container_id, spec.original_name, e))
                        }
                    }
                }
                Some(n) if n == spec.original_name => {}
                Some(n) => warnings.push(format!(
                    "container {} is named '{n}', not the imported '{}'; left as-is",
                    spec.container_id, spec.managed_name
                )),
                None => warnings.push(format!("container {} no longer exists; nothing to rename", spec.container_id)),
            }
        }
        // Failed-import rollback: the sanitized replacements the recreate step
        // created are ours — stop and remove them (absent names are a no-op).
        for name in &remove_names {
            match state.docker.find_container_by_name(name).await {
                Ok(Some(cid)) => {
                    let _ = state.docker.stop_container(&cid).await;
                    if let Err(e) = state.docker.remove_container(&cid).await {
                        warnings.push(format!("remove replacement {name}: {e}"));
                    }
                }
                Ok(None) => {}
                Err(e) => warnings.push(format!("lookup replacement {name}: {e}")),
            }
        }

        // The docker-observe sidecar network exists only after a sanitized
        // recreate (rollback path) — plain undos never created it.
        if !remove_names.is_empty()
            && let Err(e) = state
                .docker
                .remove_named_network(&litebin_common::types::docker_observe_network_name(project_id, None))
                .await
        {
            warnings.push(format!("remove docker-observe network: {e}"));
        }

        // Disconnects every remaining endpoint (incl. the orchestrator), then removes.
        if let Err(e) = state.docker.remove_named_network(&network_name).await {
            warnings.push(format!("remove network {network_name}: {e}"));
        }
        // Import only ever wrote copies here.
        let project_dir = litebin_common::types::projects_dir().join(project_id);
        if project_dir.exists()
            && let Err(e) = std::fs::remove_dir_all(&project_dir)
        {
            warnings.push(format!("remove project dir {}: {e}", project_dir.display()));
        }
    }

    Ok((renamed, warnings))
}
