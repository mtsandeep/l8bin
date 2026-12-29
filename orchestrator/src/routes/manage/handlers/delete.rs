use axum::{Json, extract::Path, extract::State};

use crate::AppState;
use crate::nodes;
use litebin_common::error::{ApiError, error_message};
use litebin_common::types::NodeStatus;

use crate::routes::manage::helpers::{MessageResponse, cleanup_unused_image, get_node_from_db, sync_caddy};
use crate::routes::manage::multi_service::delete_all_services;

use super::shared::uses_compose_lifecycle;

/// Remove a project's containers/volumes/network on its node (DB rows untouched).
/// Remote cleanup is skipped when the node is offline (best-effort).
pub(crate) async fn cleanup_project_containers(
    state: &AppState,
    project: &crate::db::models::Project,
    volumes: &[String],
) -> Result<(), ApiError> {
    let project_id = &project.id;
    let is_local = project.node_id.as_deref().map(|n| n == "local").unwrap_or(true);

    if is_local {
        if uses_compose_lifecycle(project.deploy_type.as_ref()) {
            delete_all_services(state, project_id, volumes).await;
        } else {
            if let Err(e) = state.docker.cleanup_project_resources(project_id, volumes).await {
                tracing::warn!(project = %project_id, error = %e, "delete: cleanup incomplete (janitor reaps orphans)");
            }
        }
        litebin_common::docker::remove_project_image_cache(project_id);
    } else {
        let Some(node_id) = project.node_id.as_deref() else {
            return Err(ApiError::bad_request("project has no node"));
        };

        let reachable = match get_node_from_db(&state.db, node_id).await {
            Ok(node) if node.status == NodeStatus::Online => {
                nodes::client::get_node_client(&state.node_clients, node_id).is_ok()
            }
            _ => false,
        };

        if reachable {
            let agent = nodes::client::AgentClient::resolve(state, node_id)
                .await
                .map_err(|e| ApiError::service_unavailable(format!("node client unavailable: {e}")))?;
            if let Err(e) = agent
                .cleanup(&litebin_common::agent_api::CleanupRequest {
                    project_id: project_id.clone(),
                    volumes: volumes.to_vec(),
                    keep_project_dir: false,
                })
                .await
            {
                return Err(match e {
                    nodes::client::AgentClientError::Status { code, body } => {
                        ApiError::bad_gateway(format!("agent cleanup returned {code}: {}", error_message(&body)))
                    }
                    e => ApiError::service_unavailable(format!("agent cleanup failed: {e}")),
                });
            }
        } else {
            tracing::warn!(project = %project_id, node_id = node_id, "node unavailable; skipping remote container cleanup and deleting project record");
        }
        // The orchestrator keeps its own copy of a remote project's dir.
        let _ = std::fs::remove_dir_all(litebin_common::types::projects_dir().join(project_id));
    }
    Ok(())
}

/// Volumes project deletion may touch, split by origin: project-scoped
/// (`litebin_{id}_*`, `projects/{id}/…` — LiteBin-created) and adopted
/// (original names recorded at import — they predate LiteBin). Absolute bind
/// paths are never returned: they are user-managed host directories.
pub(crate) async fn volume_deletion_lists(
    db: &sqlx::SqlitePool,
    project: &crate::db::models::Project,
) -> (Vec<String>, Vec<String>) {
    let is_scoped = |name: &str| {
        name.starts_with(&format!("litebin_{}_", project.id)) || name.starts_with(&format!("projects/{}/", project.id))
    };
    if uses_compose_lifecycle(project.deploy_type.as_ref()) {
        let rows: Vec<(String,)> =
            sqlx::query_as("SELECT volume_name FROM project_volumes WHERE project_id = ? AND volume_name IS NOT NULL")
                .bind(&project.id)
                .fetch_all(db)
                .await
                .unwrap_or_default();
        let (mut scoped, mut adopted) = (Vec::new(), Vec::new());
        for (name,) in rows {
            if is_scoped(&name) {
                scoped.push(name);
            } else if !name.starts_with('/') {
                adopted.push(name);
            }
        }
        for list in [&mut scoped, &mut adopted] {
            list.sort();
            list.dedup();
        }
        (scoped, adopted)
    } else if let Some(ref vols_json) = project.volumes {
        let scoped = serde_json::from_str::<Vec<litebin_common::types::VolumeMount>>(vols_json)
            .unwrap_or_default()
            .into_iter()
            .filter(|v| !v.name.as_deref().unwrap_or(&project.id).starts_with('/'))
            .map(|v| litebin_common::types::scope_volume_source(v.name.as_deref().unwrap_or(&project.id), &project.id))
            .collect();
        (scoped, Vec::new())
    } else {
        (Vec::new(), Vec::new())
    }
}

/// Optional DELETE body: an explicit volume allow-list. Absent = the default
/// (project-scoped volumes only).
#[derive(Debug, Default, serde::Deserialize, utoipa::ToSchema)]
pub struct DeleteProjectBody {
    /// Volumes to remove — a subset of this project's scoped and adopted
    /// volumes. Bind mounts are never removable through LiteBin.
    #[serde(default)]
    pub volumes: Option<Vec<String>>,
}

#[utoipa::path(
    delete,
    path = "/projects/{id}",
    description = "Delete a project: containers and volumes on its node, project files, DB rows, and routes. An optional body selects which volumes to remove — scoped volumes by default, adopted import volumes included only when listed.",
    params(
        ("id" = String, Path, description = "Project ID"),
    ),
    request_body(content = Option<DeleteProjectBody>, content_type = "application/json"),
    responses(
        (status = 200, body = MessageResponse),
        (status = 400, description = "Invalid body, or a volume not attached to this project"),
        (status = 404, description = "Project not found"),
        (status = 500, description = "Internal server error"),
    ),
    tag = "manage",
    security(("session_auth" = []))
)]
pub async fn delete_project(
    State(state): State<AppState>,
    Path(project_id): Path<String>,
    body: axum::body::Bytes,
) -> Result<Json<MessageResponse>, ApiError> {
    let body: DeleteProjectBody = if body.is_empty() {
        DeleteProjectBody::default()
    } else {
        serde_json::from_slice(&body).map_err(|e| ApiError::bad_request(format!("invalid delete body: {e}")))?
    };
    let project = sqlx::query_as::<_, crate::db::models::Project>("SELECT * FROM projects WHERE id = ?")
        .bind(&project_id)
        .fetch_optional(&state.db)
        .await?
        .ok_or(ApiError::not_found(format!("project '{}' not found", project_id)))?;
    crate::routes::project_backup::ensure_project_not_staged(&state, &project.id).await?;

    // Demo parents: tear down the demo (instances FK-block this DELETE).
    // Demo instances pass through — deleting one directly just removes it.
    if project.demo_parent_id.is_none() {
        crate::demo::teardown_all(&state, &project).await;
    }

    let (scoped, adopted) = volume_deletion_lists(&state.db, &project).await;
    let volumes = match body.volumes {
        None => scoped,
        Some(selected) => {
            let mut allowed: std::collections::HashSet<&str> =
                scoped.iter().chain(adopted.iter()).map(String::as_str).collect();
            for name in &selected {
                if name.starts_with('/') {
                    return Err(ApiError::bad_request(
                        "bind mounts are never removed by LiteBin — remove them manually",
                    ));
                }
                if !allowed.remove(name.as_str()) {
                    return Err(ApiError::bad_request(format!("volume '{name}' is not attached to this project")));
                }
            }
            selected
        }
    };

    cleanup_project_containers(&state, &project, &volumes).await?;

    // Capture image refs (single-service + per-service) before the rows go, delete
    // the rows, then reclaim — the reference check in cleanup_unused_image must see
    // post-deletion state.
    let mut image_refs: Vec<String> = sqlx::query_scalar("SELECT image FROM project_services WHERE project_id = ?")
        .bind(&project_id)
        .fetch_all(&state.db)
        .await
        .unwrap_or_default();
    if let Some(img) = &project.image {
        image_refs.push(img.clone());
    }
    let unique_images: std::collections::HashSet<String> = image_refs.into_iter().collect();

    // Delete from DB (cascades project_services)
    sqlx::query("DELETE FROM projects WHERE id = ?").bind(&project_id).execute(&state.db).await?;

    // Clean up images that no longer have any referencing project
    for image in &unique_images {
        cleanup_unused_image(&state, project.node_id.as_deref(), image).await;
    }

    // Clear in-memory deploy logs
    crate::routes::deploy::logs::clear_deploy_logs(&state, &project_id);

    // Resync Caddy routes
    sync_caddy(&state).await;

    tracing::info!(project = %project_id, "project deleted via API");

    Ok(Json(MessageResponse { message: format!("project '{}' deleted", project_id), ..Default::default() }))
}
