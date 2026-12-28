use std::time::{Duration, Instant};

use axum::Json;
use serde::Serialize;

use crate::AppState;
use litebin_common::sync;

#[derive(Serialize, utoipa::ToSchema)]
pub struct HealthResponse {
    pub status: String,
}

#[utoipa::path(
    get,
    path = "/health",
    description = "Liveness check; reports degraded when Docker is unreachable.",
    responses(
        (status = 200, description = "Health check response", body = HealthResponse),
    ),
    tag = "health",
)]
pub async fn health_check(axum::extract::State(state): axum::extract::State<AppState>) -> Json<HealthResponse> {
    // Quick Docker ping to verify connectivity
    let status = match state.docker.ping().await {
        Ok(_) => "ok".to_string(),
        Err(_) => "degraded (docker unreachable)".to_string(),
    };

    Json(HealthResponse { status })
}

// --- System stats for LiteBin stack services ---

const STACK_CONTAINERS: &[&str] = &["litebin-orchestrator", "litebin-dashboard", "litebin-caddy"];
/// A cached response younger than this is served without recomputing.
const SYSTEM_STATS_CACHE_FRESH: Duration = Duration::from_secs(10);
/// Writable-layer size barely moves; sample it far less often than memory/CPU.
const SYSTEM_DISK_CACHE_FRESH: Duration = Duration::from_secs(600);

#[derive(Clone, Serialize, utoipa::ToSchema)]
pub struct ServiceStats {
    pub name: String,
    pub memory_usage: u64,
    pub cpu_percent: f64,
    pub disk_usage: u64,
}

#[derive(Clone, Serialize, utoipa::ToSchema)]
pub struct SystemStatsResponse {
    pub services: Vec<ServiceStats>,
}

async fn fetch_service_stats(state: &AppState, container_name: &str) -> Option<ServiceStats> {
    let docker = &state.docker;
    let cached_disk = state
        .system_disk_cache
        .get(container_name)
        .filter(|entry| entry.0.elapsed() < SYSTEM_DISK_CACHE_FRESH)
        .map(|entry| entry.1);
    let disk_cache = &state.system_disk_cache;
    let disk_fut = async {
        match cached_disk {
            Some(bytes) => Some(bytes),
            None => match docker.disk_usage(container_name).await {
                Ok(d) => {
                    disk_cache.insert(container_name.to_string(), (Instant::now(), d.size_root_fs));
                    Some(d.size_root_fs)
                }
                Err(_) => None,
            },
        }
    };
    let (stats_res, disk_res) = tokio::join!(docker.container_stats(container_name), disk_fut);

    let stats = stats_res.ok()?;
    let disk_usage = disk_res.unwrap_or(0);

    Some(ServiceStats {
        name: container_name.strip_prefix("litebin-").unwrap_or(container_name).to_string(),
        memory_usage: stats.memory_usage,
        cpu_percent: stats.cpu_percent,
        disk_usage,
    })
}

async fn compute_system_stats(state: &AppState) -> SystemStatsResponse {
    let futures: Vec<_> = STACK_CONTAINERS.iter().map(|name| fetch_service_stats(state, name)).collect();
    let services = futures_util::future::join_all(futures).await.into_iter().flatten().collect();
    SystemStatsResponse { services }
}

fn cached_system_stats(state: &AppState) -> Option<(Instant, SystemStatsResponse)> {
    sync::read(&state.system_stats_cache).clone()
}

#[utoipa::path(
    get,
    path = "/system/stats",
    description = "Memory, CPU, and disk usage of the LiteBin stack containers (orchestrator, dashboard, caddy).",
    responses(
        (status = 200, description = "System stats response", body = SystemStatsResponse),
    ),
    tag = "health",
    security(("session_auth" = [])),
)]
pub async fn system_stats(axum::extract::State(state): axum::extract::State<AppState>) -> Json<SystemStatsResponse> {
    // Serve cached response immediately; if stale, refresh in the background (stale-while-revalidate).
    if let Some((at, resp)) = cached_system_stats(&state) {
        if at.elapsed() >= SYSTEM_STATS_CACHE_FRESH
            && let Ok(guard) = state.system_stats_lock.clone().try_lock_owned()
        {
            let bg_state = state.clone();
            tokio::spawn(async move {
                let _guard = guard;
                let fresh = compute_system_stats(&bg_state).await;
                *sync::write(&bg_state.system_stats_cache) = Some((Instant::now(), fresh));
            });
        }
        return Json(resp);
    }
    // Cold start: coalesce concurrent callers until the first response is ready.
    let _guard = state.system_stats_lock.lock().await;
    if let Some((_, resp)) = cached_system_stats(&state) {
        return Json(resp);
    }
    let resp = compute_system_stats(&state).await;
    *sync::write(&state.system_stats_cache) = Some((Instant::now(), resp.clone()));
    Json(resp)
}
