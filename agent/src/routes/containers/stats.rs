use axum::{
    Json,
    extract::{Path, Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use litebin_common::agent_api::{BatchStatsRequest, ContainerStatsResponse};
use litebin_common::docker::{DiskUsage, DockerErrorKind};
use litebin_common::error::ApiError;
use litebin_common::types::ContainerStatus;

use crate::AgentState;

use super::types::LogsQuery;

// ── Container Inspection / Stats Handlers ────────────────────────────────────

/// GET /containers/:id/status
pub async fn container_status(
    State(state): State<AgentState>,
    Path(id): Path<String>,
) -> Result<Json<ContainerStatus>, ApiError> {
    let inspect = state.docker.inspect_container(&id).await.map_err(|e| match DockerErrorKind::from_anyhow(&e) {
        DockerErrorKind::NotFound => ApiError::not_found("container not found"),
        _ => ApiError::internal(format!("failed to inspect container: {e}")),
    })?;

    let container_state = inspect
        .state
        .as_ref()
        .and_then(|s| s.status.as_ref())
        .map(|s| s.to_string())
        .unwrap_or_else(|| "unknown".to_string());

    // Extract mapped port from inspect
    let mapped_port = inspect.network_settings.as_ref().and_then(|ns| ns.ports.as_ref()).and_then(|ports| {
        ports.values().find_map(|bindings| {
            bindings.as_ref()?.first().and_then(|b| b.host_port.as_ref().and_then(|p| p.parse::<u16>().ok()))
        })
    });

    // Get CPU/memory stats
    let stats = state.docker.container_stats(&id).await.unwrap_or(litebin_common::docker::ContainerStats {
        cpu_percent: 0.0,
        memory_usage: 0,
        memory_limit: 0,
    });

    let status = ContainerStatus {
        state: container_state,
        mapped_port,
        cpu_percent: stats.cpu_percent,
        memory_usage: stats.memory_usage,
        memory_limit: stats.memory_limit,
    };

    Ok(Json(status))
}

/// GET /containers/:id/logs?tail=100
pub async fn container_logs(
    State(state): State<AgentState>,
    Path(id): Path<String>,
    Query(query): Query<LogsQuery>,
) -> Result<Response, ApiError> {
    let tail = query.tail.unwrap_or(100);
    let lines = state.docker.container_logs(&id, tail).await?;
    let body = lines.join("");
    Ok((StatusCode::OK, [(axum::http::header::CONTENT_TYPE, "text/plain")], body).into_response())
}

/// GET /containers/:id/disk-usage
pub async fn container_disk_usage(
    State(state): State<AgentState>,
    Path(id): Path<String>,
) -> Result<Json<DiskUsage>, ApiError> {
    let usage = state.docker.disk_usage(&id).await?;
    Ok(Json(usage))
}

/// POST /containers/stats
/// Returns stats + disk for multiple containers in one call.
pub async fn batch_container_stats(
    State(state): State<AgentState>,
    Json(req): Json<BatchStatsRequest>,
) -> impl IntoResponse {
    const DISK_TTL_SECS: u64 = 600;
    let handles: Vec<_> = req
        .container_ids
        .into_iter()
        .map(|id| {
            let docker = state.docker.clone();
            let disk_cache = state.container_disk_cache.clone();
            tokio::spawn(async move {
                let disk_fut = async {
                    if let Some(entry) = disk_cache.get(&id)
                        && entry.1.elapsed().as_secs() < DISK_TTL_SECS
                    {
                        return entry.0.clone();
                    }
                    let disk = docker.disk_usage(&id).await.unwrap_or(DiskUsage {
                        size_rw: 0,
                        size_root_fs: 0,
                        cpu_limit: None,
                    });
                    disk_cache.insert(id.clone(), (disk.clone(), std::time::Instant::now()));
                    disk
                };

                // Check running state
                let is_running = docker.is_container_running(&id).await.unwrap_or(false);
                if !is_running {
                    let disk = disk_fut.await;
                    return ContainerStatsResponse {
                        container_id: id,
                        state: "stopped".to_string(),
                        cpu_percent: 0.0,
                        memory_usage: 0,
                        memory_limit: 0,
                        disk_gb: disk.size_root_fs as f64 / (1024.0 * 1024.0 * 1024.0),
                        cpu_limit: disk.cpu_limit,
                        rw_bytes: Some(disk.size_rw),
                    };
                }

                // Fetch stats + disk in parallel
                let stats_fut = docker.container_stats(&id);
                let (stats_res, disk) = tokio::join!(stats_fut, disk_fut);

                let stats = stats_res.unwrap_or(litebin_common::docker::ContainerStats {
                    cpu_percent: 0.0,
                    memory_usage: 0,
                    memory_limit: 0,
                });

                ContainerStatsResponse {
                    container_id: id,
                    state: "running".to_string(),
                    cpu_percent: stats.cpu_percent,
                    memory_usage: stats.memory_usage,
                    memory_limit: stats.memory_limit,
                    disk_gb: disk.size_root_fs as f64 / (1024.0 * 1024.0 * 1024.0),
                    cpu_limit: disk.cpu_limit,
                    rw_bytes: Some(disk.size_rw),
                }
            })
        })
        .collect();

    let mut results = Vec::with_capacity(handles.len());
    for handle in handles {
        results.push(handle.await.unwrap_or_else(|_| ContainerStatsResponse {
            container_id: "unknown".to_string(),
            state: "error".to_string(),
            cpu_percent: 0.0,
            memory_usage: 0,
            memory_limit: 0,
            disk_gb: 0.0,
            cpu_limit: None,
            rw_bytes: None,
        }));
    }

    (StatusCode::OK, Json(results)).into_response()
}
