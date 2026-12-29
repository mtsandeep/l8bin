use std::collections::HashSet;
use std::sync::{Arc, Mutex};

use tokio::task::JoinSet;

use crate::AppState;
use crate::status::{self, ProjectUpdateFields};
use litebin_common::error::ApiError;
use litebin_common::types::ProjectStatus;

use crate::routes::manage::helpers::{
    local_env_recreate_needed, read_local_project_env, sync_caddy, write_local_env_snapshot,
};

use super::helpers::{cancellation_cleanup_services, mark_replacement_failure, should_abort_siblings};
use super::opts::StartServicesOpts;

// ── Result of starting a single service ──────────────────────────────────────

struct StartedService {
    service_name: String,
    container_id: String,
    mapped_port: u16,
    is_public: bool,
}

/// What a start did so far, shared with its tasks so a failure can undo it. The
/// locks ignore poisoning: the rollback must still see what a panicked task did.
#[derive(Default)]
struct StartTracker {
    /// `(service, container id)` of every container this start started.
    started: Mutex<Vec<(String, String)>>,
    /// Services that entered a create call — a cancelled one may still have
    /// reached Docker, so cleanup goes by name. Merely inspected containers
    /// are never listed and never touched.
    create_attempted: Mutex<HashSet<String>>,
    /// Services whose old container was removed; their row must not keep stale
    /// runtime metadata if the replacement fails.
    removed: Mutex<HashSet<String>>,
}

impl StartTracker {
    fn record_started(&self, service: &str, container_id: &str) {
        litebin_common::sync::lock(&self.started).push((service.to_string(), container_id.to_string()));
    }

    fn mark_create_attempted(&self, service: &str) {
        litebin_common::sync::lock(&self.create_attempted).insert(service.to_string());
    }

    fn mark_removed(&self, service: &str) {
        litebin_common::sync::lock(&self.removed).insert(service.to_string());
    }
}

/// Read + parse compose.yaml (or build the single-service plan from the projects
/// row), apply background/public rules, host-network gating, dashboard-set
/// resource overrides, and the allow_raw_ports flag.
async fn build_run_plan(
    state: &AppState,
    project: &crate::db::models::Project,
) -> Result<(litebin_common::compose_run::ComposeRunPlan, bool), ApiError> {
    let project_id = &project.id;

    // Read + parse compose.yaml, or build single-service plan from projects row
    let extra_env = read_local_project_env(project_id);
    let compose_yaml = litebin_common::docker::DockerManager::read_compose(project_id);
    let is_single_image = compose_yaml.is_none();
    // The single-service fallback would launch the public service's image alone and crash-loop it.
    if is_single_image && crate::routes::manage::handlers::uses_compose_lifecycle(project.deploy_type.as_ref()) {
        return Err(ApiError::internal(format!(
            "compose.yaml not found for project '{project_id}' — re-deploy to restore it"
        )));
    }

    let mut plan = if let Some(yaml) = compose_yaml {
        let compose = compose_bollard::ComposeParser::parse_with_interpolation(&yaml, &extra_env, true)
            .map_err(|e| ApiError::internal(format!("invalid compose.yaml: {e}")))?;
        litebin_common::compose_run::ComposeRunPlan::from_compose(&compose, project_id, &extra_env, None, true)
            .map_err(|e| ApiError::internal(format!("compose error: {e}")))?
    } else {
        // Single-service fallback: build from projects row (no compose.yaml)
        let config = litebin_common::types::RunServiceConfig::from_project(project, extra_env);
        litebin_common::compose_run::ComposeRunPlan::single_service(config)
    };

    if let Some(parent) = &project.demo_parent_id {
        for config in &mut plan.configs {
            config.label_group = Some(parent.clone());
        }
    }

    if project.is_background {
        plan.pub_service_name = None;
        for config in &mut plan.configs {
            config.is_public = false;
        }
    }

    let requests_host_network = plan.configs.iter().any(|config| config.host_network);
    if requests_host_network {
        if !project.is_background {
            return Err(ApiError::bad_request("host networking is restricted to background projects"));
        }
        let authorized = crate::capabilities::has_capability(
            &state.db,
            project_id,
            litebin_common::capabilities::ProjectCapability::HostNetwork,
        )
        .await
        .map_err(|e| ApiError::internal(format!("capability lookup failed: {e}")))?;
        if !authorized {
            return Err(ApiError::forbidden("host-network capability was not authorized"));
        }
        let host = state.docker.host_info().await.ok();
        litebin_common::docker::require_host_network_eligible(host.as_ref().and_then(|info| info.rootless), Some(3))
            .map_err(|e| ApiError::unprocessable_entity(e.to_string()))?;
    }

    // 1b. Apply per-service overrides from project_services (dashboard-set memory/cpu)
    let db_overrides: Vec<(String, Option<i64>, Option<f64>)> =
        sqlx::query_as("SELECT service_name, memory_limit_mb, cpu_limit FROM project_services WHERE project_id = ?")
            .bind(project_id)
            .fetch_all(&state.db)
            .await?;

    for config in &mut plan.configs {
        if let Some((_, mem, cpu)) = db_overrides.iter().find(|(name, _, _)| name == &config.service_name) {
            if mem.is_some() {
                config.memory_limit_mb = *mem;
            }
            if cpu.is_some() {
                config.cpu_limit = *cpu;
            }
        }
    }

    // 1c. Apply allow_raw_ports flag from project settings
    let allow_raw = project.allow_raw_ports;
    for config in &mut plan.configs {
        config.allow_raw_ports = allow_raw;
    }

    Ok((plan, is_single_image))
}

/// Inject/reuse/replace the read-only Docker observation proxy for an explicit
/// normalized grant. Returns (proxy_injected, proxy_created, force_recreate_services).
async fn apply_docker_observe(
    state: &AppState,
    project_id: &str,
    plan: &mut litebin_common::compose_run::ComposeRunPlan,
    opts: &mut StartServicesOpts,
) -> Result<(bool, bool, HashSet<String>), ApiError> {
    // 1d. Inject read-only Docker observation only for an explicit normalized grant.
    let docker_observe = crate::capabilities::has_capability(
        &state.db,
        project_id,
        litebin_common::capabilities::ProjectCapability::DockerObserve,
    )
    .await
    .map_err(|e| ApiError::internal(format!("capability lookup failed: {e}")))?;
    let proxy_injected = if docker_observe {
        plan.inject_docker_observe_proxy(project_id)
            .map_err(|e| ApiError::internal(format!("failed to configure Docker observation proxy: {e}")))?
    } else {
        false
    };
    let host_observers = plan.host_docker_observer_names();
    let current_proxy = if proxy_injected {
        state
            .docker
            .current_docker_observe_proxy(project_id)
            .await
            .map_err(|e| ApiError::internal(format!("failed to inspect Docker observation proxy: {e}")))?
    } else {
        None
    };
    let reusable_proxy = current_proxy.as_ref().is_some_and(|(_, port)| host_observers.is_empty() || port.is_some());
    let mut force_recreate_services = HashSet::new();
    if reusable_proxy {
        if let Some((_, Some(port))) = current_proxy {
            plan.inject_host_docker_proxy_endpoint(port);
        }
        plan.reuse_existing_docker_observe_proxy();
        if let Some(ref mut filter) = opts.services {
            filter.remove(litebin_common::types::DOCKER_PROXY_SERVICE);
        }
    } else if proxy_injected {
        force_recreate_services.extend(host_observers.iter().cloned());
        if let Some(ref mut filter) = opts.services {
            plan.expand_for_docker_proxy_replacement(filter);
        }
    } else if opts.services.is_none() {
        state
            .docker
            .remove_by_service_name(project_id, litebin_common::types::DOCKER_PROXY_SERVICE, None)
            .await
            .map_err(|e| ApiError::internal(format!("failed to clean up previous Docker observation proxy: {e}")))?;
    }
    let proxy_created = proxy_injected && !reusable_proxy;
    if proxy_injected {
        // Pre-pull the proxy image (skip if already local; it's not in project_services so the normal pull logic skips it)
        if proxy_created {
            state
                .docker
                .pull_image_with_opts(litebin_common::types::DOCKER_OBSERVE_PROXY_IMAGE, false)
                .await
                .map_err(|e| ApiError::internal(format!("failed to prepare Docker observation proxy: {e}")))?;
        }
    }
    Ok((proxy_injected, proxy_created, force_recreate_services))
}

/// Ensure per-project network (+ observation network) and connect Caddy and
/// (optionally) the orchestrator to it.
async fn ensure_networks(
    state: &AppState,
    project_id: &str,
    proxy_injected: bool,
    full_start: bool,
    connect_orchestrator: bool,
) -> Result<(), ApiError> {
    // Ensure per-project network + connect Caddy + optionally orchestrator
    state
        .docker
        .ensure_project_network(project_id, None)
        .await
        .map_err(|e| ApiError::internal(format!("network error: {e}")))?;
    if proxy_injected {
        let network = litebin_common::types::docker_observe_network_name(project_id, None);
        state
            .docker
            .ensure_named_network(&network)
            .await
            .map_err(|e| ApiError::internal(format!("Docker observation network error: {e}")))?;
    } else if full_start {
        let network = litebin_common::types::docker_observe_network_name(project_id, None);
        state
            .docker
            .remove_named_network(&network)
            .await
            .map_err(|e| ApiError::internal(format!("failed to remove Docker observation network: {e}")))?;
    }

    let caddy_container = std::env::var("CADDY_CONTAINER_NAME").unwrap_or_else(|_| "litebin-caddy".into());
    let project_network = litebin_common::types::project_network_name(project_id, None);
    if let Err(e) = state.docker.connect_container_to_network(&caddy_container, &project_network).await {
        tracing::warn!(error = %e, container = %caddy_container, network = %project_network, "failed to connect caddy to project network");
    }

    if connect_orchestrator {
        let orchestrator_container =
            std::env::var("ORCHESTRATOR_CONTAINER_NAME").unwrap_or_else(|_| "litebin-orchestrator".into());
        if let Err(e) = state.docker.connect_container_to_network(&orchestrator_container, &project_network).await {
            tracing::warn!(error = %e, container = %orchestrator_container, network = %project_network, "failed to connect orchestrator to project network");
        }
    }
    Ok(())
}

/// Load existing container IDs per service from the DB (for the fast path).
async fn load_existing_containers(
    db: &sqlx::SqlitePool,
    project_id: &str,
) -> std::collections::HashMap<String, (String, u16)> {
    let rows: Vec<(String, Option<String>, Option<i64>)> = match sqlx::query_as(
        "SELECT service_name, container_id, mapped_port FROM project_services WHERE project_id = ? AND container_id IS NOT NULL",
    )
    .bind(project_id)
    .fetch_all(db)
    .await
    {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!(project_id = %project_id, error = %e, "start: failed to fetch existing containers");
            Vec::new()
        }
    };
    let mut map = std::collections::HashMap::new();
    for (name, cid, port) in rows {
        if let Some(cid) = cid {
            map.insert(name, (cid, u16::try_from(port.unwrap_or(0)).unwrap_or(0)));
        }
    }
    map
}

/// Make every image the targeted services need available, before any container is
/// removed. `targets` = None covers the whole project.
pub(super) async fn pull_project_images(
    state: &AppState,
    project: &crate::db::models::Project,
    targets: Option<&HashSet<String>>,
    force: bool,
) -> Result<(), ApiError> {
    let (plan, _) = build_run_plan(state, project).await?;
    for config in &plan.configs {
        if targets.is_some_and(|targets| !targets.contains(&config.service_name)) {
            continue;
        }
        state.docker.ensure_image(&config.image, force).await.map_err(|e| {
            ApiError::bad_gateway(format!(
                "failed to pull '{}': {e} — the current containers were left running",
                config.image
            ))
        })?;
    }
    Ok(())
}

/// Pull images only for services without existing containers (if requested).
async fn pull_missing_images(
    state: &AppState,
    plan: &litebin_common::compose_run::ComposeRunPlan,
    opts: &StartServicesOpts,
    force_recreate_services: &HashSet<String>,
    existing_containers: &std::collections::HashMap<String, (String, u16)>,
) {
    if opts.pull_images {
        for config in &plan.configs {
            if !config.image.starts_with("sha256:")
                && (opts.force_recreate
                    || force_recreate_services.contains(&config.service_name)
                    || !existing_containers.contains_key(&config.service_name))
                && let Err(e) = state.docker.pull_image_with_opts(&config.image, opts.force_pull).await
            {
                tracing::warn!(service = %config.service_name, image = %config.image, error = %e, "pull failed, continuing");
            }
        }
    }
}

/// Undo a failed start once its level's tasks are cancelled: stop and remove what
/// it started, remove by name what a cancelled create may have left behind, and
/// mark every affected service row as failed.
async fn rollback_start(
    state: &AppState,
    tasks: &mut JoinSet<Result<StartedService, String>>,
    tracker: &StartTracker,
    project_id: &str,
    stop_started: bool,
) {
    tasks.abort_all();
    while tasks.join_next().await.is_some() {}

    // Copies first: a lock guard is not Send, so none is held across the awaits below.
    let started = litebin_common::sync::lock(&tracker.started).clone();
    for (_, container_id) in started.iter().rev() {
        if stop_started {
            let _ = state.docker.stop_container(container_id).await;
            tracing::warn!(container_id = %container_id, "rollback: stopped after failure");
        }
        let _ = state.docker.remove_container(container_id).await;
    }
    let attempted = litebin_common::sync::lock(&tracker.create_attempted).clone();
    let mut affected = cancellation_cleanup_services(&attempted, &started);
    for service in &affected {
        let _ = state.docker.remove_by_service_name(project_id, service, None).await;
    }
    affected.extend(litebin_common::sync::lock(&tracker.removed).iter().cloned());
    mark_replacement_failure(state, project_id, &affected).await;
}

// ── Core: start_services ─────────────────────────────────────────────────────

/// Start services for a multi-service project from compose.yaml.
///
/// This is the single source of truth for all multi-service container startup.
/// Callers (waker, dashboard, deploy) pass different opts to get the behavior they need.
pub async fn start_services(
    state: &AppState,
    project: &crate::db::models::Project,
    mut opts: StartServicesOpts,
) -> Result<(), ApiError> {
    let project_id = &project.id;

    let (mut plan, is_single_image) = build_run_plan(state, project).await?;
    let (proxy_injected, proxy_created, force_recreate_services) =
        apply_docker_observe(state, project_id, &mut plan, &mut opts).await?;
    ensure_networks(state, project_id, proxy_injected, opts.services.is_none(), opts.connect_orchestrator).await?;

    // Build lookup maps from plan
    let mut configs_map: std::collections::HashMap<String, litebin_common::types::RunServiceConfig> =
        plan.configs.iter().map(|c| (c.service_name.clone(), c.clone())).collect();
    let healthy_wait_set: HashSet<String> =
        plan.service_order.iter().filter(|s| plan.needs_healthy_wait(s)).cloned().collect();
    let completed_wait_set: HashSet<String> =
        plan.service_order.iter().filter(|s| plan.needs_completed_wait(s)).cloned().collect();
    let has_healthcheck: HashSet<String> = plan
        .service_order
        .iter()
        .filter(|s| {
            plan.configs
                .iter()
                .find(|c| c.service_name == **s)
                .and_then(|c| c.bollard_create_body.as_ref())
                .map(|body| body.healthcheck.is_some())
                .unwrap_or(false)
        })
        .cloned()
        .collect();

    // Pre-load existing containers from DB (for fast-path)
    let existing_containers = load_existing_containers(&state.db, project_id).await;

    // Pull images only for services without existing containers (if requested)
    pull_missing_images(state, &plan, &opts, &force_recreate_services, &existing_containers).await;

    // Start services level by level — parallel within each level
    let mut public_container_id = String::new();
    let mut public_mapped_port: u16 = 0;
    let any_started = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let tracker = Arc::new(StartTracker::default());

    for level in &plan.service_levels {
        let mut tasks: JoinSet<Result<StartedService, String>> = JoinSet::new();

        for svc_name in level {
            // Apply service filter
            if let Some(ref filter) = opts.services
                && !filter.contains(svc_name)
            {
                continue;
            }

            let Some(run_config) = configs_map.get(svc_name).cloned() else {
                tracing::warn!(
                    project_id = %project_id,
                    service = %svc_name,
                    "service missing from run plan configs; skipping"
                );
                continue;
            };
            let db = state.db.clone();
            let docker = state.docker.clone();
            let svc = svc_name.clone();
            let needs_healthy = healthy_wait_set.contains(svc_name) && has_healthcheck.contains(svc_name);
            let needs_completed = completed_wait_set.contains(svc_name) || run_config.is_oneshot;
            let is_public = run_config.is_public;
            let is_oneshot = run_config.is_oneshot;
            let existing = existing_containers.get(svc_name).cloned();
            let force_recreate = opts.force_recreate || force_recreate_services.contains(svc_name);
            let any_started = any_started.clone();
            let tracker = tracker.clone();

            tasks.spawn(async move {
                // One-shot already exited 0: treat as done (Compose behavior)
                if is_oneshot && !force_recreate
                    && let Some((ref existing_cid, _)) = existing
                        && !docker.is_container_running(existing_cid).await.unwrap_or(false)
                            && matches!(docker.container_exit_code(existing_cid).await.ok().flatten(), Some(0)) {
                                if let Err(e) = status::set_service_completed(
                                    &db,
                                    &run_config.project_id,
                                    &svc,
                                    existing_cid,
                                )
                                .await
                                {
                                    tracing::warn!(project_id = %run_config.project_id, service = %svc, error = %e, "start: failed to set service completed");
                                }
                                return Ok(StartedService {
                                    service_name: svc.clone(),
                                    container_id: existing_cid.clone(),
                                    mapped_port: 0,
                                    is_public,
                                });
                            }

                let (container_id, mapped_port) = if force_recreate {
                    // Force recreate: always remove + create new
                    if let Some((ref existing_cid, _)) = existing {
                        let _ = docker.stop_container(existing_cid).await;
                        if docker.remove_container(existing_cid).await.is_ok() {
                            tracker.mark_removed(&svc);
                        }
                    }
                    tracker.mark_create_attempted(&svc);
                    let (id, port) = docker.run_service_container(&run_config).await
                        .map_err(|e| format!("failed to create service '{}': {}", svc, e))?;
                    any_started.store(true, std::sync::atomic::Ordering::Relaxed);
                    (id, port)
                } else {
                    // Smart path: try to reuse existing containers
                    if let Some((ref existing_cid, existing_port)) = existing {
                        // Skip reuse if env changed — need recreate to pick up new vars
                        let env_changed = local_env_recreate_needed(&run_config.project_id);
                        if env_changed {
                            tracing::info!(service = %svc, "env changed, recreating container");
                            if docker.remove_container(existing_cid).await.is_ok() {
                                tracker.mark_removed(&svc);
                            }
                            // fall through to run_service_container below
                        } else if docker.is_container_running(existing_cid).await.unwrap_or(false) {
                            // Already running — fix stale DB status (e.g. stats polling
                            // may have marked it 'stopped' after a transient check failure)
                            if let Err(e) = status::set_service_running(&db, &run_config.project_id, &svc, existing_cid, Some(existing_port as i64)).await {
                                tracing::warn!(project_id = %run_config.project_id, service = %svc, error = %e, "start: failed to set service running (existing container)");
                            }
                            return Ok(StartedService {
                                service_name: svc.clone(),
                                container_id: existing_cid.clone(),
                                mapped_port: existing_port,
                                is_public,
                            });
                        } else if is_oneshot {
                            // Exited one-shot that did not succeed — recreate below
                            if docker.remove_container(existing_cid).await.is_ok() {
                                tracker.mark_removed(&svc);
                            }
                        } else {
                            // Stopped — try docker start (fast path)
                            match docker
                                .start_existing_container(existing_cid, &svc, is_oneshot)
                                .await
                            {
                                Ok(()) => {
                                    any_started.store(true, std::sync::atomic::Ordering::Relaxed);
                                    tracker.record_started(&svc, existing_cid);
                                    // Re-resolve mapped port from Docker (may have been cleared on previous stop)
                                    let actual_port = if existing_port == 0 && run_config.is_public {
                                        docker.inspect_mapped_port(existing_cid).await.ok().flatten().unwrap_or(0)
                                    } else {
                                        existing_port
                                    };
                                    // Update service status and mapped port
                                    if let Err(e) = status::set_service_running(&db, &run_config.project_id, &svc, existing_cid, Some(actual_port as i64)).await {
                                        tracing::warn!(project_id = %run_config.project_id, service = %svc, error = %e, "start: failed to set service running (docker start)");
                                    }
                                    tracing::info!(service = %svc, container_id = %existing_cid, "started existing stopped container");

                                    // Same readiness gates as the create path: `docker start` returns before the
                                    // container is network-attached or healthy, so dependents must wait.
                                    if !run_config.host_network
                                        && docker.is_container_running(existing_cid).await.unwrap_or(false)
                                        && let Err(e) = docker.wait_for_network_ready(existing_cid).await {
                                            tracing::warn!(service = %svc, error = %e, "network readiness timeout, continuing");
                                        }
                                    if needs_healthy
                                        && let Err(e) = docker.wait_for_healthy(existing_cid, true).await {
                                            tracing::warn!(service = %svc, error = %e, "healthcheck failed, continuing");
                                        }

                                    return Ok(StartedService {
                                        service_name: svc.clone(),
                                        container_id: existing_cid.clone(),
                                        mapped_port: actual_port,
                                        is_public,
                                    });
                                }
                                Err(e) => {
                                    tracing::warn!(service = %svc, error = %e, "docker start failed (stale?), recreating");
                                    // Container is gone or broken — remove stale reference and fall through
                                    if docker.remove_container(existing_cid).await.is_ok() {
                                        tracker.mark_removed(&svc);
                                    }
                                }
                            }
                        }
                    }
                    // No existing container or start failed — create new
                    tracker.mark_create_attempted(&svc);
                    let (id, port) = docker.run_service_container(&run_config).await
                        .map_err(|e| format!("failed to create service '{}': {}", svc, e))?;
                    any_started.store(true, std::sync::atomic::Ordering::Relaxed);
                    (id, port)
                };

                tracing::info!(service = %svc, container_id = %container_id, port = %mapped_port, "service started");
                tracker.record_started(&svc, &container_id);

                if svc == litebin_common::types::DOCKER_PROXY_SERVICE
                    && let Err(e) = docker.wait_for_healthy(&container_id, true).await {
                        let _ = docker.stop_container(&container_id).await;
                        let _ = docker.remove_container(&container_id).await;
                        return Err(format!("Docker observation proxy failed health check: {}", e));
                    }

                // Wait for Docker network to assign a valid IP (skip if container exited)
                if !run_config.host_network && docker.is_container_running(&container_id).await.unwrap_or(false)
                    && let Err(e) = docker.wait_for_network_ready(&container_id).await {
                        tracing::warn!(service = %svc, error = %e, "network readiness timeout, continuing");
                    }

                // Wait for healthcheck if a downstream service depends on it
                if needs_healthy
                    && let Err(e) = docker.wait_for_healthy(&container_id, true).await {
                        tracing::warn!(service = %svc, error = %e, "healthcheck failed, continuing");
                    }

                if needs_completed {
                    docker
                        .wait_for_completed_successfully(&container_id)
                        .await
                        .map_err(|e| format!("one-shot service '{}' failed: {}", svc, e))?;
                    if let Err(e) = status::set_service_completed(&db, &run_config.project_id, &svc, &container_id).await {
                        tracing::warn!(project_id = %run_config.project_id, service = %svc, error = %e, "start: failed to set service completed");
                    }
                } else if let Err(e) = status::set_service_running(&db, &run_config.project_id, &svc, &container_id, Some(mapped_port as i64)).await {
                    tracing::warn!(project_id = %run_config.project_id, service = %svc, error = %e, "start: failed to set service running (new container)");
                }

                Ok(StartedService {
                    service_name: svc,
                    container_id,
                    mapped_port,
                    is_public,
                })
            });
        }

        // Collect results from this level
        while let Some(result) = tasks.join_next().await {
            match result {
                Ok(Ok(started)) => {
                    if started.service_name == litebin_common::types::DOCKER_PROXY_SERVICE
                        && configs_map.values().any(|config| config.host_network && config.docker_observe)
                    {
                        let port = match state.docker.inspect_mapped_port_for(&started.container_id, "2375/tcp").await {
                            Ok(Some(port)) => port,
                            Ok(None) => {
                                rollback_start(state, &mut tasks, &tracker, project_id, false).await;
                                return Err(ApiError::internal(
                                    "Docker observation proxy did not receive its required loopback mapping",
                                ));
                            }
                            Err(error) => {
                                rollback_start(state, &mut tasks, &tracker, project_id, false).await;
                                return Err(ApiError::internal(format!(
                                    "failed to inspect Docker observation proxy mapping: {error}"
                                )));
                            }
                        };
                        for config in configs_map.values_mut() {
                            if config.host_network && config.docker_observe {
                                config.env.retain(|value| !value.starts_with("DOCKER_HOST="));
                                config.env.push(format!("DOCKER_HOST=tcp://127.0.0.1:{port}"));
                            }
                        }
                    }
                    if started.is_public {
                        public_container_id = started.container_id;
                        public_mapped_port = started.mapped_port;
                    }
                }
                Ok(Err(e)) => {
                    tracing::error!(error = %e, "service failed to start");
                    if should_abort_siblings(opts.rollback_on_failure, proxy_created) {
                        rollback_start(state, &mut tasks, &tracker, project_id, true).await;
                        let project_error = if opts.services.is_some() {
                            status::set_project_error_only(&state.db, project_id).await
                        } else {
                            status::transition(
                                &state.db,
                                project_id,
                                ProjectStatus::Error,
                                &ProjectUpdateFields::default(),
                                None,
                            )
                            .await
                        };
                        if let Err(e) = project_error {
                            tracing::warn!(project_id = %project_id, error = %e, "start services: failed to transition to Error on rollback");
                        }
                    } else {
                        let removed = litebin_common::sync::lock(&tracker.removed).clone();
                        mark_replacement_failure(state, project_id, &removed).await;
                    }
                    return Err(ApiError::internal(e));
                }
                Err(e) => {
                    tracing::error!(error = %e, "service task panicked");
                    if should_abort_siblings(opts.rollback_on_failure, proxy_created) {
                        rollback_start(state, &mut tasks, &tracker, project_id, true).await;
                    } else {
                        let removed = litebin_common::sync::lock(&tracker.removed).clone();
                        mark_replacement_failure(state, project_id, &removed).await;
                    }
                    return Err(ApiError::internal("service task panicked"));
                }
            }
        }

        // If the Docker observation proxy was started in this level, wait for it
        // to be network-ready before starting the next level. Services that
        // mount docker.sock need the proxy to be accepting connections.
        let proxy_cid = litebin_common::sync::lock(&tracker.started)
            .iter()
            .find(|(name, _)| name == litebin_common::types::DOCKER_PROXY_SERVICE)
            .map(|(_, cid)| cid.clone());
        if let Some(proxy_cid) = proxy_cid {
            if let Err(e) = state.docker.wait_for_network_ready(&proxy_cid).await {
                tracing::warn!(error = %e, "Docker observation proxy network readiness timeout, continuing");
            } else {
                tracing::info!(container_id = %proxy_cid, "Docker observation proxy is network-ready");
            }
        }
    }

    // Finalize
    write_local_env_snapshot(project_id);
    let now = chrono::Utc::now().timestamp();

    if opts.services.is_none() {
        // Full start: retain denormalized public fields for web projects, then
        // derive the project status from the actual per-service outcomes.
        let single_container_id = if is_single_image {
            litebin_common::sync::lock(&tracker.started)
                .iter()
                .find(|(name, _)| name == "web")
                .map(|(_, container_id)| container_id.clone())
        } else {
            None
        };
        let persisted_container_id =
            if public_container_id.is_empty() { single_container_id } else { Some(public_container_id) };
        if let Err(e) = sqlx::query(
            "UPDATE projects SET container_id = ?, mapped_port = ?, last_active_at = ?, updated_at = ? WHERE id = ?",
        )
        .bind(persisted_container_id)
        .bind(if public_mapped_port == 0 { None } else { Some(public_mapped_port as i64) })
        .bind(now)
        .bind(now)
        .bind(project_id)
        .execute(&state.db)
        .await
        {
            tracing::warn!(project_id = %project_id, error = %e, "start services: failed to update project container fields");
        }
        status::derive_and_set_project_status(&state.db, project_id).await;
    } else {
        // Partial start: derive project status from aggregate service states
        if !public_container_id.is_empty() {
            // Update public container info on projects row
            if let Err(e) = sqlx::query("UPDATE projects SET container_id = ?, mapped_port = ?, last_active_at = ?, updated_at = ? WHERE id = ?")
                .bind(&public_container_id)
                .bind(public_mapped_port as i64)
                .bind(now)
                .bind(now)
                .bind(project_id)
                .execute(&state.db)
                .await
            {
                tracing::warn!(project_id = %project_id, error = %e, "start services: failed to update public container info");
            }
        }
        status::derive_and_set_project_status(&state.db, project_id).await;
    }

    sync_caddy(state).await;

    // DNS wait if any container was created or re-started (Docker DNS needs time either way).
    // Skipped by the waker: its readiness probe polls by name (DNS + accept).
    if any_started.load(std::sync::atomic::Ordering::Relaxed) && !opts.skip_dns_wait {
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
    }

    tracing::info!(project = %project_id, "all services started");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A service task that panics while recording must not hide what it recorded:
    /// the rollback reads the tracker afterwards.
    #[test]
    fn tracker_keeps_working_after_a_panicked_task() {
        let tracker = Arc::new(StartTracker::default());
        let panicked = Arc::clone(&tracker);
        let _ = std::thread::spawn(move || {
            let _guard = panicked.started.lock().unwrap();
            panic!("a service task panicked while recording");
        })
        .join();
        assert!(tracker.started.lock().is_err(), "the lock should be poisoned");

        tracker.record_started("web", "abc");
        tracker.mark_create_attempted("db");
        tracker.mark_removed("worker");
        assert_eq!(*litebin_common::sync::lock(&tracker.started), vec![("web".to_string(), "abc".to_string())]);
        assert!(litebin_common::sync::lock(&tracker.create_attempted).contains("db"));
        assert!(litebin_common::sync::lock(&tracker.removed).contains("worker"));
    }
}
