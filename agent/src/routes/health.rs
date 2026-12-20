use axum::{Json, extract::State};
use litebin_common::types::HealthReport;
use sysinfo::System;

use crate::AgentState;

/// GET /health
/// Returns system resource info and running container count.
pub async fn health(State(state): State<AgentState>) -> Json<HealthReport> {
    let mut sys = System::new();
    sys.refresh_memory();
    sys.refresh_cpu_usage();

    let memory_total = sys.total_memory();
    let memory_available = sys.available_memory();
    let cpu_cores = u32::try_from(sys.cpus().len()).unwrap_or(u32::MAX);

    let (disk_free, disk_total) = litebin_common::sys::disk_space();

    // Container count from Docker
    let container_count = state.docker.running_container_count().await.unwrap_or(0);

    let image_stats = state.docker.image_stats().await;
    let docker_host = state.docker.host_info().await.ok();

    Json(HealthReport {
        version: env!("CARGO_PKG_VERSION").to_string(),
        protocol_version: 3,
        backup_capable: true,
        registered: Some(state.registration.read().ok().is_some_and(|r| r.is_some())),
        architecture: std::env::consts::ARCH.to_string(),
        docker_rootless: docker_host.as_ref().and_then(|info| info.rootless),
        memory_available,
        memory_total,
        cpu_cores,
        disk_free,
        disk_total,
        container_count,
        image_stats,
        public_ip: if state.config.public_ip.is_empty() { None } else { Some(state.config.public_ip.clone()) },
    })
}
