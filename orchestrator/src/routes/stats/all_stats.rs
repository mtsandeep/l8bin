use std::time::{Duration, Instant};

use axum::{Json, extract::State};
use futures_util::future::join_all;

use super::super::manage::{get_node_from_db, node_is_online, sync_caddy};
use super::helpers::{
    batch_load_services, compose_service_ports, enrich_services, inactive_project_status, make_stats_response,
    select_disk_usage_container_ids, spawn_local_du_refresh, store_container_disk,
};
use super::types::{BatchStatsResponse, LiveStats, ServiceInfo, StatsResponse};
use crate::AppState;
use crate::nodes;
use crate::status;
use litebin_common::error::ApiError;
use litebin_common::sync;
use litebin_common::types::ProjectStatus;

/// A cached response younger than this is served without recomputing.
const STATS_CACHE_FRESH: Duration = Duration::from_secs(3);
/// Per-call bound for the stats poll path (interactive endpoints use longer defaults).
const STATS_POLL_TIMEOUT: Duration = Duration::from_secs(10);

/// Per-service row with its container_id, as loaded by batch_load_services.
type ServicesRaw = Vec<(ServiceInfo, Option<String>)>;

#[utoipa::path(
    get,
    path = "/projects/stats",
    description = "Stats, disk usage, and services for all projects in one call (dashboard polling endpoint).",
    responses(
        (status = 200, body = BatchStatsResponse),
        (status = 500, description = "Internal server error"),
    ),
    tag = "stats",
    security(("session_auth" = []))
)]
pub async fn all_project_stats(State(state): State<AppState>) -> Result<Json<BatchStatsResponse>, ApiError> {
    // Serve cached response immediately; if stale, refresh in the background (stale-while-revalidate).
    if let Some((at, resp)) = cached_stats(&state) {
        if at.elapsed() >= STATS_CACHE_FRESH
            && let Ok(guard) = state.stats_lock.clone().try_lock_owned()
        {
            let bg_state = state.clone();
            tokio::spawn(async move {
                let _guard = guard;
                match compute_all_project_stats(&bg_state).await {
                    Ok(fresh) => {
                        *sync::write(&bg_state.stats_cache) = Some((Instant::now(), fresh));
                    }
                    Err(e) => {
                        tracing::warn!(status = %e.status(), error = %e, "stats: background refresh failed");
                    }
                }
            });
        }
        return Ok(Json(resp));
    }
    // Cold start: coalesce concurrent callers until the first response is ready.
    let _guard = state.stats_lock.lock().await;
    if let Some((_, resp)) = cached_stats(&state) {
        return Ok(Json(resp));
    }
    let resp = compute_all_project_stats(&state).await?;
    *sync::write(&state.stats_cache) = Some((Instant::now(), resp.clone()));
    Ok(Json(resp))
}

/// Warm `stats_cache` (and trigger the initial background local `du` pass)
/// after startup so the first browser hit skips the cold compute.
pub fn spawn_stats_warmup(state: AppState) {
    tokio::spawn(async move {
        let Ok(guard) = state.stats_lock.clone().try_lock_owned() else {
            return;
        };
        let _guard = guard;
        if cached_stats(&state).is_some() {
            return;
        }
        match compute_all_project_stats(&state).await {
            Ok(fresh) => {
                *sync::write(&state.stats_cache) = Some((Instant::now(), fresh));
            }
            Err(e) => {
                tracing::warn!(status = %e.status(), error = %e, "stats: startup warmup failed");
            }
        }
    });
}

fn cached_stats(state: &AppState) -> Option<(Instant, BatchStatsResponse)> {
    sync::read(&state.stats_cache).clone()
}

async fn compute_all_project_stats(state: &AppState) -> Result<BatchStatsResponse, ApiError> {
    let t_total = Instant::now();

    // Periodic background sync (60s) handles Docker reconciliation.
    // Stats endpoint just reads DB — no need to sync on every poll.
    let mut caddy_dirty = false;

    // Demo instances stay off the main grid (stats included) — nested under their parent.
    let projects =
        sqlx::query_as::<_, crate::db::models::Project>("SELECT * FROM projects WHERE demo_parent_id IS NULL")
            .fetch_all(&state.db)
            .await?;

    // Batch-load services for ALL projects upfront
    let all_ids: Vec<String> = projects.iter().map(|p| p.id.clone()).collect();
    let mut services_map = batch_load_services(&state.db, &all_ids).await;

    // Attach every container port per service (compose projects) for route suggestions.
    let compose_ports = compose_service_ports(&projects);
    for (pid, services) in services_map.iter_mut() {
        if let Some(svc_ports) = compose_ports.get(pid) {
            for (svc, _) in services.iter_mut() {
                if let Some(ports) = svc_ports.get(&svc.service_name) {
                    svc.ports = ports.clone();
                }
            }
        }
    }

    // Map project_id -> last_active_at for stats response
    let last_active_map: std::collections::HashMap<String, Option<i64>> =
        projects.iter().map(|p| (p.id.clone(), p.last_active_at)).collect();

    let mut results: Vec<StatsResponse> = Vec::with_capacity(projects.len());

    // For local projects: (project_id, Vec<container_id>)
    let mut local_projects: Vec<(String, Vec<String>)> = Vec::new();
    // For remote projects: node_id -> Vec<(project_id, Vec<container_id>)>
    let mut remote_by_node: std::collections::HashMap<String, Vec<(String, Vec<String>)>> =
        std::collections::HashMap::new();
    // Stopped local projects that need per-service disk lookups: (project_id, services_raw)
    let mut disk_lookups: Vec<(String, ServicesRaw)> = Vec::new();
    // Stopped remote projects grouped by node so they share the single batch-volume-usage call.
    let mut stopped_remote_by_node: std::collections::HashMap<String, Vec<(String, ServicesRaw)>> =
        std::collections::HashMap::new();
    // Collect missing/stale local volume names and refresh them in one background worker.
    let mut pending_local_du: Vec<String> = Vec::new();

    for project in &projects {
        // Error projects join the live poll — the sync below heals their stale row.
        if !matches!(project.status, ProjectStatus::Running | ProjectStatus::Degraded | ProjectStatus::Error) {
            let services_raw = services_map.get(&project.id).cloned().unwrap_or_default();

            // Check if any service has a container_id for disk lookup
            let has_any_cid = services_raw.iter().any(|(_, cid)| cid.is_some());
            if !has_any_cid {
                results.push(make_stats_response(
                    project.id.clone(),
                    project.status.clone(),
                    project.last_active_at,
                    services_raw.into_iter().map(|(s, _)| s).collect(),
                ));
                continue;
            }

            let node_id = project.node_id.as_deref().unwrap_or("local");
            if node_id == "local" {
                disk_lookups.push((project.id.clone(), services_raw));
            } else {
                stopped_remote_by_node.entry(node_id.to_string()).or_default().push((project.id.clone(), services_raw));
            }
            continue;
        }

        // Running project — reuse already batch-loaded service container IDs (no extra DB query).
        let services_raw = services_map.get(&project.id).cloned().unwrap_or_default();
        let service_cids: Vec<Option<String>> = services_raw.iter().map(|(_, cid)| cid.clone()).collect();
        let container_ids = select_disk_usage_container_ids(
            project.deploy_type.as_ref(),
            project.container_id.as_deref(),
            &service_cids,
        );

        if container_ids.is_empty() {
            results.push(make_stats_response(
                project.id.clone(),
                project.status.clone(),
                project.last_active_at,
                services_raw.into_iter().map(|(s, _)| s).collect(),
            ));
            continue;
        }

        let node_id = project.node_id.as_deref().unwrap_or("local");
        if node_id == "local" {
            local_projects.push((project.id.clone(), container_ids));
        } else {
            remote_by_node.entry(node_id.to_string()).or_default().push((project.id.clone(), container_ids));
        }
    }

    let stopped_count = disk_lookups.len();
    let local_count = local_projects.len();
    let remote_node_ids: std::collections::HashSet<String> =
        remote_by_node.keys().chain(stopped_remote_by_node.keys()).cloned().collect();
    let remote_count = remote_node_ids.len();

    // Run local Docker stats + disk lookups in parallel with remote node batch calls.
    let t_io = Instant::now();
    let local_fut = async {
        let mut local_results = Vec::new();
        let mut local_pending: Vec<String> = Vec::new();

        // Flatten all local container IDs (running + stopped) for concurrent Docker stats/disk calls.
        let mut running_cids: Vec<String> = Vec::new();
        for (_, container_ids) in &local_projects {
            for cid in container_ids {
                running_cids.push(cid.clone());
            }
        }
        running_cids.sort();
        running_cids.dedup();

        // Fetch live CPU/mem stats and (only on usage_cache miss/expiry) disk_usage concurrently.
        let container_samples = join_all(running_cids.iter().map(|cid| {
            let state = state.clone();
            let cid = cid.clone();
            async move {
                let stats_fut = state.docker.container_stats(&cid);
                let disk_fut = async {
                    let rw_key = format!("local|rw|{cid}");
                    let fs_key = format!("local|fs|{cid}");
                    let cached = state.usage_cache.get(&rw_key).is_some_and(|e| e.at.elapsed().as_secs() < 600)
                        && state.usage_cache.get(&fs_key).is_some_and(|e| e.at.elapsed().as_secs() < 600);
                    if cached { None } else { state.docker.disk_usage(&cid).await.ok() }
                };
                let (stats_res, disk_res) = tokio::join!(stats_fut, disk_fut);
                if let Some(ref d) = disk_res {
                    store_container_disk(&state, "local", &cid, d.size_rw as i64, d.size_root_fs as i64);
                }
                (cid, stats_res.ok().map(|s| (s.cpu_percent, s.memory_usage, s.memory_limit)), disk_res)
            }
        }))
        .await;

        type ContainerSample = (Option<(f64, u64, u64)>, Option<litebin_common::docker::DiskUsage>);
        let mut sample_map: std::collections::HashMap<String, ContainerSample> =
            std::collections::HashMap::with_capacity(container_samples.len());
        for (cid, stats_opt, disk_opt) in container_samples {
            sample_map.insert(cid, (stats_opt, disk_opt));
        }

        // Stopped local containers: warm disk cache concurrently before apply_data_usage reads it.
        let stopped_cids_to_inspect: Vec<String> = disk_lookups
            .iter()
            .flat_map(|(_, svcs)| svcs.iter().filter_map(|(_, cid)| cid.clone()))
            .filter(|cid| {
                let rw_key = format!("local|rw|{cid}");
                let fs_key = format!("local|fs|{cid}");
                !(state.usage_cache.get(&rw_key).is_some_and(|e| e.at.elapsed().as_secs() < 600)
                    && state.usage_cache.get(&fs_key).is_some_and(|e| e.at.elapsed().as_secs() < 600))
            })
            .collect();
        if !stopped_cids_to_inspect.is_empty() {
            join_all(stopped_cids_to_inspect.into_iter().map(|cid| {
                let state = state.clone();
                async move {
                    if let Ok(d) = state.docker.disk_usage(&cid).await {
                        store_container_disk(&state, "local", &cid, d.size_rw as i64, d.size_root_fs as i64);
                    }
                }
            }))
            .await;
        }

        for (project_id, mut services_raw) in disk_lookups {
            super::helpers::apply_data_usage(
                state,
                &project_id,
                None,
                &mut services_raw,
                None,
                Some(&mut local_pending),
            )
            .await;
            let services: Vec<ServiceInfo> = services_raw.into_iter().map(|(svc, _)| svc).collect();
            let project_status = projects
                .iter()
                .find(|p| p.id == project_id)
                .map(|p| p.status.clone())
                .unwrap_or(ProjectStatus::Stopped);
            let status = inactive_project_status(project_status, &services);
            local_results.push(make_stats_response(
                project_id.clone(),
                status,
                last_active_map.get(&project_id).copied().flatten(),
                services,
            ));
        }

        for (project_id, container_ids) in &local_projects {
            let mut services_raw = services_map.get(project_id).cloned().unwrap_or_default();
            super::helpers::apply_data_usage(
                state,
                project_id,
                None,
                &mut services_raw,
                None,
                Some(&mut local_pending),
            )
            .await;
            let mut per_container: std::collections::HashMap<String, LiveStats> = std::collections::HashMap::new();
            let mut stopped_cids: std::collections::HashSet<String> = std::collections::HashSet::new();
            let mut any_running = false;

            for cid in container_ids {
                if let Some((Some((cpu, mem_usage, mem_limit)), disk_opt)) = sample_map.get(cid) {
                    any_running = true;
                    let fs_bytes = state.usage_cache.get(&format!("local|fs|{cid}")).map(|e| e.bytes).unwrap_or(0);
                    let disk = fs_bytes as f64 / (1024.0 * 1024.0 * 1024.0);
                    let cpu_limit = disk_opt.as_ref().and_then(|d| d.cpu_limit);
                    per_container.insert(cid.clone(), (*cpu, *mem_usage, *mem_limit, disk, cpu_limit));
                } else {
                    stopped_cids.insert(cid.clone());
                }
            }

            if !any_running {
                let services: Vec<ServiceInfo> = services_raw.into_iter().map(|(svc, _)| svc).collect();
                local_results.push(make_stats_response(
                    project_id.clone(),
                    ProjectStatus::Stopped,
                    last_active_map.get(project_id).copied().flatten(),
                    services,
                ));
                continue;
            }

            let services = enrich_services(&services_raw, &per_container, &stopped_cids);
            local_results.push(make_stats_response(
                project_id.clone(),
                ProjectStatus::Running,
                last_active_map.get(project_id).copied().flatten(),
                services,
            ));
        }

        (local_results, local_pending)
    };

    let remote_fut = join_all(remote_node_ids.iter().map(|node_id| {
        let running = remote_by_node.get(node_id).map(|v| v.as_slice()).unwrap_or(&[]);
        let stopped = stopped_remote_by_node.get(node_id).map(|v| v.as_slice()).unwrap_or(&[]);
        fetch_node_stats(state, node_id, running, stopped, &projects, &services_map, &last_active_map)
    }));

    let ((local_results, local_pending), node_results) = tokio::join!(local_fut, remote_fut);
    results.extend(local_results);
    pending_local_du.extend(local_pending);
    for (node_stats, node_caddy_dirty) in node_results {
        results.extend(node_stats);
        caddy_dirty |= node_caddy_dirty;
    }

    tracing::info!(elapsed_ms = t_io.elapsed().as_millis(), "stats: local + remote stats");

    // Trigger at most one background local `du` worker for any missing/stale volumes.
    spawn_local_du_refresh(state, pending_local_du);

    if caddy_dirty {
        sync_caddy(state).await;
    }

    tracing::info!(
        elapsed_ms = t_total.elapsed().as_millis(),
        projects = results.len(),
        local = local_count,
        remote = remote_count,
        stopped = stopped_count,
        "stats: total"
    );

    Ok(BatchStatsResponse { stats: results })
}

/// Batched stats for one remote node; offline nodes fall back to DB-only rows.
/// Returns (responses, caddy_dirty).
#[allow(clippy::too_many_arguments)]
async fn fetch_node_stats(
    state: &AppState,
    node_id: &str,
    projects_containers: &[(String, Vec<String>)],
    stopped_projects: &[(String, ServicesRaw)],
    all_projects: &[crate::db::models::Project],
    services_map: &std::collections::HashMap<String, ServicesRaw>,
    last_active_map: &std::collections::HashMap<String, Option<i64>>,
) -> (Vec<StatsResponse>, bool) {
    let mut results: Vec<StatsResponse> = Vec::new();
    let mut caddy_dirty = false;

    let db_only = |project_id: &str| {
        let services_raw = services_map.get(project_id).cloned().unwrap_or_default();
        make_stats_response(
            project_id.to_string(),
            ProjectStatus::Running,
            last_active_map.get(project_id).copied().flatten(),
            services_raw.into_iter().map(|(s, _)| s).collect(),
        )
    };
    let stopped_db_only = |project_id: &str, services_raw: &ServicesRaw| {
        let project_status = all_projects
            .iter()
            .find(|p| p.id == *project_id)
            .map(|p| p.status.clone())
            .unwrap_or(ProjectStatus::Stopped);
        make_stats_response(
            project_id.to_string(),
            project_status,
            last_active_map.get(project_id).copied().flatten(),
            services_raw.iter().map(|(s, _)| s.clone()).collect(),
        )
    };

    if !node_is_online(&state.db, node_id).await {
        for (project_id, _) in projects_containers {
            results.push(db_only(project_id));
        }
        for (project_id, services_raw) in stopped_projects {
            results.push(stopped_db_only(project_id, services_raw));
        }
        return (results, false);
    }

    // Flatten all container IDs for the batch request
    let all_container_ids: Vec<String> =
        projects_containers.iter().flat_map(|(_, cids)| cids.iter().cloned()).collect();

    // Map container_id -> project_id
    let cid_to_pid: std::collections::HashMap<String, String> = projects_containers
        .iter()
        .flat_map(|(pid, cids)| cids.iter().map(move |cid| (cid.clone(), pid.clone())))
        .collect();

    let client = match nodes::client::get_node_client(&state.node_clients, node_id) {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!(node_id = %node_id, error = %e, "batch stats: node client unavailable");
            for (project_id, _) in projects_containers {
                results.push(db_only(project_id));
            }
            for (project_id, services_raw) in stopped_projects {
                results.push(stopped_db_only(project_id, services_raw));
            }
            return (results, false);
        }
    };

    let node = match get_node_from_db(&state.db, node_id).await {
        Ok(n) => n,
        Err(e) => {
            tracing::warn!(node_id = %node_id, error = ?e, "batch stats: node not found");
            for (project_id, _) in projects_containers {
                results.push(db_only(project_id));
            }
            for (project_id, services_raw) in stopped_projects {
                results.push(stopped_db_only(project_id, services_raw));
            }
            return (results, false);
        }
    };

    let agent = nodes::client::AgentClient::new(client, &node, &state.config);

    // Collect all scoped volume names on this node (running + stopped) so we can fetch
    // their cached `du` sizes in a single parallel batch call (zero per-volume HTTP round-trips).
    let mut node_volumes: Vec<String> = Vec::new();
    for (project_id, _) in projects_containers {
        let services_raw = services_map.get(project_id).map(|v| v.as_slice()).unwrap_or(&[]);
        let fallback = services_raw.first().map(|(s, _)| s.service_name.as_str());
        for (scoped, _) in super::helpers::scoped_volume_list(&state.db, project_id, fallback).await {
            if litebin_common::types::classify_volume(&scoped) != litebin_common::types::VolumeKind::AbsoluteBindMount {
                node_volumes.push(scoped);
            }
        }
    }
    for (project_id, services_raw) in stopped_projects {
        let fallback = services_raw.first().map(|(s, _)| s.service_name.as_str());
        for (scoped, _) in super::helpers::scoped_volume_list(&state.db, project_id, fallback).await {
            if litebin_common::types::classify_volume(&scoped) != litebin_common::types::VolumeKind::AbsoluteBindMount {
                node_volumes.push(scoped);
            }
        }
    }
    node_volumes.sort();
    node_volumes.dedup();

    let batch_req = litebin_common::agent_api::BatchStatsRequest { container_ids: all_container_ids.clone() };
    let (stats_res, vol_res) = tokio::join!(
        async {
            if all_container_ids.is_empty() {
                Ok(Vec::new())
            } else {
                agent.stats_within(&batch_req, STATS_POLL_TIMEOUT).await
            }
        },
        async {
            if node_volumes.is_empty() {
                Ok(std::collections::HashMap::new())
            } else {
                agent.batch_volume_usage_within(&node_volumes, STATS_POLL_TIMEOUT).await
            }
        }
    );

    if let Ok(sizes) = vol_res {
        let now = Instant::now();
        for (vol, bytes) in sizes {
            state.usage_cache.insert(
                format!("{node_id}|{vol}"),
                crate::routes::stats::UsageEntry { bytes: bytes as i64, at: now, names: None },
            );
        }
    }

    let items = match stats_res {
        Ok(items) => items,
        Err(nodes::client::AgentClientError::Parse(e)) => {
            // No live samples — projects on this node fall back to Stopped below.
            tracing::warn!(node_id = %node_id, error = %e, "batch stats: failed to parse response");
            Vec::new()
        }
        Err(e) => {
            tracing::warn!(node_id = %node_id, error = %e, "batch stats: agent unreachable");
            for (project_id, _) in projects_containers {
                results.push(db_only(project_id));
            }
            for (project_id, services_raw) in stopped_projects {
                results.push(stopped_db_only(project_id, services_raw));
            }
            return (results, false);
        }
    };

    // Collect per-container stats and group by project
    let mut per_container: std::collections::HashMap<String, LiveStats> = std::collections::HashMap::new();
    let mut project_stats: std::collections::HashMap<String, (f64, u64, u64, f64)> = std::collections::HashMap::new();
    let mut stopped_cids: std::collections::HashSet<String> = std::collections::HashSet::new();

    {
        // Collect container states per project for DB sync
        let mut container_states_by_project: std::collections::HashMap<String, Vec<(String, bool)>> =
            std::collections::HashMap::new();

        for item in &items {
            let cid = item.container_id.as_str();
            let project_id = cid_to_pid.get(cid).cloned().unwrap_or_default();
            let is_running = item.state != "stopped";
            let disk_gb = item.disk_gb;

            container_states_by_project.entry(project_id.clone()).or_default().push((cid.to_string(), is_running));

            if disk_gb > 0.0 || item.rw_bytes.is_some() {
                // `as` saturates; disk sizes are far below i64::MAX bytes.
                #[allow(clippy::cast_possible_truncation)]
                let fs_bytes = (disk_gb * 1024.0 * 1024.0 * 1024.0) as i64;
                let rw_bytes = item.rw_bytes.unwrap_or(0) as i64;
                store_container_disk(state, node_id, cid, rw_bytes, fs_bytes);
            }

            if !is_running {
                stopped_cids.insert(cid.to_string());
                caddy_dirty = true;
                continue;
            }

            let cpu = item.cpu_percent;
            let mem_usage = item.memory_usage;
            let mem_limit = item.memory_limit;
            let cpu_limit = item.cpu_limit;

            per_container.insert(cid.to_string(), (cpu, mem_usage, mem_limit, disk_gb, cpu_limit));

            let entry = project_stats.entry(project_id.clone()).or_insert((0.0, 0, 0, 0.0));
            entry.0 += cpu;
            entry.1 += mem_usage;
            entry.2 += mem_limit;
            entry.3 += disk_gb;
        }

        // Sync remote project statuses from agent-reported container states
        for (pid, states) in &container_states_by_project {
            let result = status::update_status_from_container_states(&state.db, pid, states).await;
            if result.caddy_dirty {
                caddy_dirty = true;
            }
        }
    }

    let mut unused_local_pending = Vec::new();
    // Build results for stopped remote projects using cached batch volumes.
    for (project_id, services_raw) in stopped_projects {
        let mut services_raw = services_raw.clone();
        super::helpers::apply_data_usage(
            state,
            project_id,
            Some(node_id),
            &mut services_raw,
            Some(STATS_POLL_TIMEOUT),
            Some(&mut unused_local_pending),
        )
        .await;
        let services: Vec<ServiceInfo> = services_raw.into_iter().map(|(svc, _)| svc).collect();
        let project_status = all_projects
            .iter()
            .find(|p| p.id == *project_id)
            .map(|p| p.status.clone())
            .unwrap_or(ProjectStatus::Stopped);
        let status = inactive_project_status(project_status, &services);
        results.push(make_stats_response(
            project_id.clone(),
            status,
            last_active_map.get(project_id).copied().flatten(),
            services,
        ));
    }

    // Build results for each running project on this node
    for (project_id, _) in projects_containers {
        let mut services_raw = services_map.get(project_id).cloned().unwrap_or_default();
        super::helpers::apply_data_usage(
            state,
            project_id,
            Some(node_id),
            &mut services_raw,
            Some(STATS_POLL_TIMEOUT),
            Some(&mut unused_local_pending),
        )
        .await;
        if project_stats.contains_key(project_id) {
            let services = enrich_services(&services_raw, &per_container, &stopped_cids);
            results.push(make_stats_response(
                project_id.clone(),
                ProjectStatus::Running,
                last_active_map.get(project_id).copied().flatten(),
                services,
            ));
        } else {
            let services: Vec<ServiceInfo> = services_raw.into_iter().map(|(svc, _)| svc).collect();
            results.push(make_stats_response(
                project_id.clone(),
                ProjectStatus::Stopped,
                last_active_map.get(project_id).copied().flatten(),
                services,
            ));
        }
    }

    (results, caddy_dirty)
}
