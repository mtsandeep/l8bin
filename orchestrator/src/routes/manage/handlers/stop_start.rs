use std::sync::Arc;

use axum::response::{IntoResponse, Response};
use axum::{Json, extract::Path, extract::State};
use futures_util::FutureExt;
use tokio::sync::Semaphore;

use crate::AppState;
use crate::nodes;
use crate::status::{self, ProjectUpdateFields};
use litebin_common::error::{ApiError, error_message};
use litebin_common::types::ProjectStatus;

use crate::routes::manage::helpers::{MessageResponse, ensure_node_reachable, project_is_staged, sync_caddy};
use crate::routes::manage::multi_service::{
    StartServicesOpts, apply_remote_batch_failure_metadata, start_services, stop_services,
};

use super::shared::{can_attempt_full_stop, uses_compose_lifecycle};

/// `POST /projects/{id}/stop`
pub async fn stop_project_route(State(state): State<AppState>, Path(project_id): Path<String>) -> Response {
    stop_project(State(state), Path(project_id)).await.into_response()
}

/// `POST /projects/{id}/start`
pub async fn start_project_route(State(state): State<AppState>, Path(project_id): Path<String>) -> Response {
    // DNS or the domain may have changed since the deploy was staged.
    crate::https::prepare(&state, &project_id, None).await;
    start_project(State(state), Path(project_id)).await.into_response()
}

#[utoipa::path(
    post,
    path = "/projects/{id}/stop",
    description = "Stop a project asynchronously (local Docker or via the node agent); Caddy routes are removed immediately.",
    params(
        ("id" = String, Path, description = "Project ID"),
    ),
    responses(
        (status = 200, body = MessageResponse),
        (status = 400, description = "Bad request"),
        (status = 404, description = "Project not found"),
        (status = 500, description = "Internal server error"),
    ),
    tag = "manage",
    security(("session_auth" = []))
)]
pub async fn stop_project(
    State(state): State<AppState>,
    Path(project_id): Path<String>,
) -> Result<Json<MessageResponse>, ApiError> {
    let project = sqlx::query_as::<_, crate::db::models::Project>("SELECT * FROM projects WHERE id = ?")
        .bind(&project_id)
        .fetch_optional(&state.db)
        .await?
        .ok_or(ApiError::not_found(format!("project '{}' not found", project_id)))?;
    crate::routes::project_backup::ensure_project_not_staged(&state, &project.id).await?;

    if let Some(node_id) = project.node_id.as_deref().filter(|n| *n != "local") {
        ensure_node_reachable(&state, node_id).await?;
    }

    if !can_attempt_full_stop(&project.status) {
        return Err(ApiError::bad_request(format!("project is not running (status: {})", project.status)));
    }

    // Branch: remote vs local
    let is_remote = project.node_id.as_deref().map(|n| n != "local").unwrap_or(false);

    // Set status to 'stopping' immediately and return — actual stop happens in background
    status::set_project_stopping_only(&state.db, &project_id).await?;

    // Resync Caddy to remove the route immediately
    sync_caddy(&state).await;

    tracing::info!(project = %project_id, "project stopping (async)");

    // Spawn background task to do the actual Docker stop
    let semaphore =
        state.project_locks.entry(project_id.clone()).or_insert_with(|| Arc::new(Semaphore::new(1))).clone();
    let project_id_bg = project_id.clone();
    let node_id_bg = project.node_id.clone();
    tokio::spawn(async move {
        let project_id = project_id_bg;
        // Only this task clears the 'stopping' status — never strand it on panic or lock close.
        let _permit = match semaphore.acquire().await {
            Ok(permit) => permit,
            Err(_) => {
                tracing::error!(project = %project_id, "stop task: project lock closed");
                let _ = status::set_project_error_only(&state.db, &project_id).await;
                return;
            }
        };

        let stop_result: Result<(), String> = std::panic::AssertUnwindSafe(async {
            if is_remote {
                // Remote: let the agent select workloads by project identity so a
                // replacement with an unpersisted container ID is still stopped.
                let node_id = node_id_bg.unwrap_or_default();
                let agent = match nodes::client::AgentClient::resolve(&state, &node_id).await {
                    Ok(a) => a,
                    Err(e) => {
                        return Err(format!("node client unavailable: {e}"));
                    }
                };
                if let Err(e) = agent
                    .stop_project(&litebin_common::agent_api::StopProjectRequest { project_id: project_id.clone() })
                    .await
                {
                    return Err(match e {
                        nodes::client::AgentClientError::Status { body, .. } => {
                            format!("agent project stop failed: {}", error_message(&body))
                        }
                        e => format!("agent project stop response unavailable: {e}"),
                    });
                }
                status::set_non_oneshot_services_stopped(&state.db, &project_id)
                    .await
                    .map_err(|e| format!("failed to persist stopped services: {e}"))?;
                status::derive_and_set_project_status(&state.db, &project_id).await;
            } else {
                // Local: stop all service containers (works for single and multi-service)
                stop_services(&state, &project_id, None).await.map_err(|e| e.message().to_string())?;
            }
            Ok(())
        })
        .catch_unwind()
        .await
        .unwrap_or_else(|panic| {
            let detail = panic
                .downcast_ref::<&str>()
                .copied()
                .or_else(|| panic.downcast_ref::<String>().map(String::as_str))
                .unwrap_or("non-string panic payload");
            Err(format!("stop task panicked: {detail}"))
        });

        let status_result = if stop_result.is_ok() {
            let derived = status::derive_and_set_project_status(&state.db, &project_id).await;
            if derived == ProjectStatus::Stopped {
                status::set_project_stopped_only(&state.db, &project_id).await
            } else {
                let _ = status::set_project_error_only(&state.db, &project_id).await;
                Err(anyhow::anyhow!("project remained {derived} after all stop operations completed"))
            }
        } else {
            status::set_project_error_only(&state.db, &project_id).await
        };
        if let Err(e) = status_result {
            tracing::warn!(project_id = %project_id, error = %e, "stop: failed to persist final project status");
        }
        if let Err(error) = stop_result {
            tracing::error!(project_id = %project_id, %error, "project stop failed");
        }

        sync_caddy(&state).await;
        tracing::info!(project = %project_id, "project stopped via API");
    });

    Ok(Json(MessageResponse { message: format!("project '{}' stopping", project_id), ..Default::default() }))
}

/// Do all tracked service containers still exist in Docker? No tracked
/// containers counts as existing (let the start path decide).
async fn containers_exist(state: &AppState, project_id: &str) -> bool {
    let ids: Vec<String> = match sqlx::query_scalar(
        "SELECT container_id FROM project_services WHERE project_id = ? AND container_id IS NOT NULL AND container_id != ''",
    )
    .bind(project_id)
    .fetch_all(&state.db)
    .await
    {
        Ok(ids) => ids,
        Err(e) => {
            tracing::warn!(project_id, error = %e, "start: container existence check failed — assuming present");
            return true;
        }
    };
    for id in &ids {
        if state.docker.inspect_container(id).await.is_err() {
            return false;
        }
    }
    true
}

#[utoipa::path(
    post,
    path = "/projects/{id}/start",
    description = "Start all services for a project: fast-path docker start of existing containers, falling back to recreate. Handles local and remote nodes.",
    params(
        ("id" = String, Path, description = "Project ID"),
    ),
    responses(
        (status = 200, body = MessageResponse),
        (status = 400, description = "Bad request"),
        (status = 404, description = "Project not found"),
        (status = 503, description = "Service unavailable"),
    ),
    tag = "manage",
    security(("session_auth" = []))
)]
pub async fn start_project(
    State(state): State<AppState>,
    Path(project_id): Path<String>,
) -> Result<Json<MessageResponse>, ApiError> {
    // Serialize starts per project: concurrent callers wait here, re-read
    // the row, and hit the "already running" fast-path.
    let semaphore =
        state.project_locks.entry(project_id.clone()).or_insert_with(|| Arc::new(Semaphore::new(1))).clone();
    let _permit = match semaphore.acquire().await {
        Ok(permit) => permit,
        Err(_) => return Err(ApiError::internal(format!("project lock closed for '{project_id}'"))),
    };

    let project = sqlx::query_as::<_, crate::db::models::Project>("SELECT * FROM projects WHERE id = ?")
        .bind(&project_id)
        .fetch_optional(&state.db)
        .await?
        .ok_or(ApiError::not_found(format!("project '{}' not found", project_id)))?;

    if let Some(node_id) = project.node_id.as_deref().filter(|n| *n != "local") {
        ensure_node_reachable(&state, node_id).await?;
    }

    if project.status == ProjectStatus::Running {
        // A 'running' row can lie (container removed out-of-band); without
        // this check recovery waits for the 60s periodic sync.
        let node_local = project.node_id.as_deref().map(|n| n == "local").unwrap_or(true);
        if !node_local || containers_exist(&state, &project_id).await {
            return Ok(Json(MessageResponse {
                message: format!("project '{}' is already running", project_id),
                ..Default::default()
            }));
        }
        tracing::info!(project = %project_id, "start: 'running' row has no live container — starting");
    }

    if project.status == ProjectStatus::Pending {
        return Err(ApiError::bad_request(format!("project '{}' has not been staged yet", project_id)));
    }
    if project.status == ProjectStatus::Importing {
        return Err(ApiError::conflict(format!("project '{}' is being restored", project_id)));
    }

    // Capability start gate: a missing grant (deferred or revoked) must block
    // the start, not silently degrade it.
    if uses_compose_lifecycle(project.deploy_type.as_ref()) {
        let missing = crate::capabilities::missing_for_start(&state.db, &project_id)
            .await
            .map_err(|e| ApiError::internal(format!("capability store error: {e}")))?;
        if !missing.is_empty() {
            let detail: Vec<String> = missing
                .iter()
                .map(|m| match &m.requested_reason {
                    Some(reason) => format!("{} — {}", m.info.id, reason),
                    None => m.info.id.clone(),
                })
                .collect();
            return Err(ApiError::forbidden(format!(
                "cannot start '{}': compose requires {}. Grant it in Settings → Capabilities, then start again",
                project_id,
                detail.join("; ")
            )));
        }
    }

    if project.status == ProjectStatus::Unconfigured {
        if !project_is_staged(&project) {
            return Err(ApiError::bad_request(format!("project '{}' has no staged deployment data yet", project_id)));
        }
        status::transition(&state.db, &project_id, ProjectStatus::Deploying, &ProjectUpdateFields::default(), None)
            .await?;
    } else {
        // Surface the in-flight start; reaped by reconcile if it dies.
        status::transition(&state.db, &project_id, ProjectStatus::Starting, &ProjectUpdateFields::default(), None)
            .await?;
    }

    let is_local = project.node_id.as_deref().map(|n| n == "local").unwrap_or(true);
    let is_compose = uses_compose_lifecycle(project.deploy_type.as_ref());
    let first_start = project.status == ProjectStatus::Unconfigured;

    if is_local {
        // Fast-path (docker start existing) with fallback (recreate) built in.
        if let Err(e) = start_services(
            &state,
            &project,
            StartServicesOpts {
                force_recreate: first_start,
                pull_images: true,
                force_pull: false,
                services: None,
                connect_orchestrator: true,
                rollback_on_failure: false,
                skip_dns_wait: false,
            },
        )
        .await
        {
            // Never strand 'starting' — reconcile from what Docker actually has.
            let _ = status::derive_and_set_project_status(&state.db, &project_id).await;
            return Err(e);
        }

        // Single-image projects staged before the service row was seeded at
        // stage time have no project_services row, so the UPDATE inside
        // start_services is a no-op and status derivation sees nothing. Ensure
        // the row exists (mirrors the remote single-service path).
        if !is_compose {
            let (container_id, mapped_port): (Option<String>, Option<i64>) =
                sqlx::query_as("SELECT container_id, mapped_port FROM projects WHERE id = ?")
                    .bind(&project_id)
                    .fetch_optional(&state.db)
                    .await?
                    .unwrap_or((None, None));
            if let Some(container_id) = container_id {
                if let Err(e) = sqlx::query(
                    "INSERT OR IGNORE INTO project_services (project_id, service_name, image, port, mapped_port, is_public, status, container_id, cmd, memory_limit_mb, cpu_limit)
                     VALUES (?, 'web', ?, ?, ?, ?, ?, ?, ?, ?, ?)",
                )
                .bind(&project_id)
                .bind(&project.image)
                .bind(project.internal_port)
                .bind(mapped_port)
                .bind(!project.is_background)
                .bind(ProjectStatus::Running)
                .bind(&container_id)
                .bind(&project.cmd)
                .bind(project.memory_limit_mb)
                .bind(project.cpu_limit)
                .execute(&state.db)
                .await
                {
                    tracing::warn!(project_id = %project_id, error = %e, "start: failed to ensure project_services row");
                }
                status::derive_and_set_project_status(&state.db, &project_id).await;
                let _ = state.route_sync_tx.send(());
            }
        }
    } else if is_compose {
        // Remote multi-service: use agent batch-run (same as deploy/recreate)
        let Some(node_id) = project.node_id.as_deref() else {
            return Err(ApiError::bad_request("project has no node"));
        };
        let agent = nodes::client::AgentClient::resolve(&state, node_id)
            .await
            .map_err(|e| ApiError::service_unavailable(format!("node client unavailable: {e}")))?;

        let compose_yaml = crate::routes::manage::helpers::remote_compose_yaml(&state, node_id, &project_id).await?;

        let svc_names: Vec<String> =
            sqlx::query_scalar("SELECT service_name FROM project_services WHERE project_id = ? ORDER BY service_name")
                .bind(&project_id)
                .fetch_all(&state.db)
                .await?;

        let docker_observe = crate::capabilities::has_capability(
            &state.db,
            &project_id,
            litebin_common::capabilities::ProjectCapability::DockerObserve,
        )
        .await
        .map_err(|e| ApiError::internal(format!("capability lookup failed: {e}")))?;
        let host_network = crate::capabilities::has_capability(
            &state.db,
            &project_id,
            litebin_common::capabilities::ProjectCapability::HostNetwork,
        )
        .await
        .map_err(|e| ApiError::internal(format!("capability lookup failed: {e}")))?;

        let payload = crate::routes::manage::multi_service::build_batch_run_payload(
            &state.db,
            crate::routes::manage::multi_service::BatchRunInputs {
                project_id: project_id.clone(),
                compose_yaml,
                service_order: svc_names,
                target_services: None,
                allow_raw_ports: Some(project.allow_raw_ports),
                docker_observe: Some(docker_observe),
                host_network: Some(host_network),
                is_background: project.is_background,
                force_pull: false,
                stage_only: false,
                node_id: Some(node_id.to_string()),
            },
        )
        .await
        .map_err(|e| ApiError::service_unavailable(format!("registry credentials unavailable: {e}")))?;
        let batch_result = match agent.batch_run(&payload).await {
            Ok(result) => result,
            Err(nodes::client::AgentClientError::Status { body, .. }) => {
                apply_remote_batch_failure_metadata(&state, &project_id, &body).await;
                let _ = status::transition(
                    &state.db,
                    &project_id,
                    ProjectStatus::Error,
                    &ProjectUpdateFields::default(),
                    None,
                )
                .await;
                return Err(ApiError::internal(format!("remote start failed: {}", error_message(&body))));
            }
            Err(e) => {
                let _ = status::transition(
                    &state.db,
                    &project_id,
                    ProjectStatus::Error,
                    &ProjectUpdateFields::default(),
                    None,
                )
                .await;
                return Err(e.into());
            }
        };
        let service_errors: Vec<String> = batch_result
            .services
            .iter()
            .filter_map(|svc| svc.error.as_deref().map(|error| format!("{}: {error}", svc.service_name)))
            .collect();

        for svc in &batch_result.services {
            let mapped_port = svc.mapped_port.map(i64::from);
            if let Some(cid) = svc.container_id.as_deref() {
                if let Err(e) =
                    status::set_service_running(&state.db, &project_id, &svc.service_name, cid, mapped_port).await
                {
                    tracing::warn!(project_id = %project_id, service = %svc.service_name, error = %e, "start: failed to set service running");
                }
            } else {
                if let Err(e) = status::set_service_stopped(&state.db, &project_id, &svc.service_name).await {
                    tracing::warn!(project_id = %project_id, service = %svc.service_name, error = %e, "start: failed to set service stopped");
                }
            }
        }
        if !service_errors.is_empty() {
            let _ =
                status::transition(&state.db, &project_id, ProjectStatus::Error, &ProjectUpdateFields::default(), None)
                    .await;
            return Err(ApiError::service_unavailable(format!(
                "one or more services failed to start: {}",
                service_errors.join("; ")
            )));
        }

        status::derive_and_set_project_status(&state.db, &project_id).await;
        let _ = state.route_sync_tx.send(());
    } else {
        // Remote single-service: agent start/recreate/run
        let Some(node_id) = project.node_id.as_deref() else {
            return Err(ApiError::bad_request("project has no node"));
        };
        let agent = nodes::client::AgentClient::resolve(&state, node_id)
            .await
            .map_err(|e| ApiError::service_unavailable(format!("node client unavailable: {e}")))?;
        let now = chrono::Utc::now().timestamp();

        let image = project.image.as_deref().ok_or(ApiError::bad_request("project has no image".to_string()))?;
        let internal_port = project.internal_port;
        let docker_observe = crate::capabilities::has_capability(
            &state.db,
            &project_id,
            litebin_common::capabilities::ProjectCapability::DockerObserve,
        )
        .await
        .map_err(|e| ApiError::internal(format!("capability lookup failed: {e}")))?;
        let volumes = project
            .volumes
            .as_deref()
            .and_then(|volumes| serde_json::from_str::<Vec<litebin_common::types::VolumeMount>>(volumes).ok());
        let registry_config = nodes::registry_auth::registry_config_for_node(&state.db, node_id)
            .await
            .map_err(|e| ApiError::service_unavailable(format!("registry config unavailable: {e}")))?;

        let run_request = litebin_common::agent_api::RunRequest {
            image: image.to_string(),
            internal_port,
            project_id: project_id.clone(),
            cmd: project.cmd.clone(),
            memory_limit_mb: project.memory_limit_mb,
            cpu_limit: project.cpu_limit,
            volumes: volumes.clone(),
            docker_observe,
            stage_only: false,
            force_pull: false,
            registry_config,
        };

        // Observation-enabled services are recreated so their private proxy and
        // network are restored together with the workload.
        if project.container_id.is_none() || docker_observe {
            let result = match agent.run(&run_request).await {
                Ok(result) => result,
                Err(nodes::client::AgentClientError::Status { body, .. }) => {
                    let _ = status::transition(
                        &state.db,
                        &project_id,
                        ProjectStatus::Error,
                        &ProjectUpdateFields::default(),
                        None,
                    )
                    .await;
                    return Err(ApiError::internal(format!("remote run failed: {}", error_message(&body))));
                }
                Err(e) => {
                    let _ = status::transition(
                        &state.db,
                        &project_id,
                        ProjectStatus::Error,
                        &ProjectUpdateFields::default(),
                        None,
                    )
                    .await;
                    return Err(e.into());
                }
            };
            let new_cid = result.container_id;
            let port = result.mapped_port.map(i64::from);

            status::transition(
                &state.db,
                &project_id,
                ProjectStatus::Running,
                &ProjectUpdateFields {
                    container_id: Some(Some(new_cid.clone())),
                    mapped_port: Some(port),
                    last_active_at: Some(now),
                    ..Default::default()
                },
                None,
            )
            .await?;

            // Upsert (not REPLACE) so adoption markers on imported projects
            // survive the restart.
            if let Err(e) = crate::db::service_rows::record_single_service_running(
                &state.db,
                &project_id,
                image,
                internal_port,
                port,
                !project.is_background,
                &new_cid,
                project.cmd.as_deref(),
                project.memory_limit_mb,
                project.cpu_limit,
            )
            .await
            {
                tracing::warn!(project_id = %project_id, error = %e, "start: failed to upsert project_services row");
            }

            let _ = state.route_sync_tx.send(());
        } else {
            let Some(container_id) = project.container_id.as_deref() else {
                return Err(ApiError::bad_request("project has no container"));
            };

            // Fast path: try starting existing container
            let start_request = litebin_common::agent_api::StartRequest {
                container_id: container_id.to_string(),
                project_id: None,
                image: None,
                internal_port: None,
                cmd: None,
                memory_limit_mb: None,
                cpu_limit: None,
                host_network: false,
                is_background: false,
            };
            match agent.start(&start_request).await {
                Ok(started) => {
                    let port = Some(i64::from(started.mapped_port));
                    status::transition(
                        &state.db,
                        &project_id,
                        ProjectStatus::Running,
                        &ProjectUpdateFields {
                            mapped_port: Some(if project.is_background { None } else { port }),
                            last_active_at: Some(now),
                            ..Default::default()
                        },
                        None,
                    )
                    .await?;
                }
                Err(nodes::client::AgentClientError::Status { code, .. }) => {
                    tracing::warn!(project = %project_id, status = %code, "agent start returned non-success, falling back to recreate");
                    // Fallback: recreate on agent
                    if let Err(e) = agent
                        .remove(&litebin_common::agent_api::RemoveRequest { container_id: container_id.to_string() })
                        .await
                    {
                        tracing::warn!(project_id = %project_id, container_id = %container_id, error = %e, "start: failed to remove old container on agent");
                    }

                    let result = match agent.recreate(&run_request).await {
                        Ok(result) => result,
                        Err(nodes::client::AgentClientError::Status { body, .. }) => {
                            return Err(ApiError::internal(format!("recreate failed: {}", error_message(&body))));
                        }
                        Err(e) => return Err(e.into()),
                    };

                    status::transition(
                        &state.db,
                        &project_id,
                        ProjectStatus::Running,
                        &ProjectUpdateFields {
                            container_id: Some(Some(result.container_id)),
                            mapped_port: Some(result.mapped_port.map(i64::from)),
                            last_active_at: Some(now),
                            ..Default::default()
                        },
                        None,
                    )
                    .await?;
                }
                Err(e) => {
                    return Err(e.into());
                }
            }
        }
    }

    Ok(Json(MessageResponse { message: format!("project '{}' started", project_id), ..Default::default() }))
}
