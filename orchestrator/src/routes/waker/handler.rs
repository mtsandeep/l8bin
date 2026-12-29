use axum::extract::State;
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use std::sync::Arc;

use litebin_common::proxy::{WakeClient, classify_wake_client};
use litebin_common::types::ProjectStatus;
use litebin_common::wake_wait::{
    MULTI_SVC_HEALTH_COOLDOWN, PROXY_BUDGET_JUST_WOKEN, PROXY_BUDGET_RUNNING, WAKE_FAILURE_WINDOW, WAKE_WAIT_PATH,
    WakeGuard,
};
use litebin_common::waker::{
    HeldRequest, buffer_body, error_page, loading_page, not_found_page, not_ready_json_response, not_ready_page,
    offline_json_response, offline_page, page_or_starting, proxy_request, proxy_with_retry, retire_guard, waiting_page,
    wake_wait_response,
};

use crate::AppState;

use super::helpers::{handle_down_services, resolve_alias_project};

/// Docker-network upstream: `litebin-{id}:{internal_port}` for single-service, the running public service for multi.
pub(crate) async fn resolve_request_upstream(
    state: &AppState,
    project: &crate::db::models::Project,
    path: &str,
) -> Option<String> {
    let routes: Vec<(String, String)> = sqlx::query_as(
        "SELECT path, upstream FROM project_routes WHERE project_id = ? AND route_type = 'path' AND path IS NOT NULL",
    )
    .bind(&project.id)
    .fetch_all(&state.db)
    .await
    .unwrap_or_default();
    // Route paths may be exact ("/api") or glob ("/api/*") — Caddy matcher
    // syntax; the longest match wins.
    if let Some(upstream) = litebin_common::routing::match_path_route(&routes, path) {
        return Some(upstream);
    }
    resolve_local_upstream(state, project).await
}

/// A DB port for an upstream address; a stored value outside the port range falls back to HTTP's default.
fn port_u16(port: i64) -> u16 {
    u16::try_from(port).unwrap_or(80)
}

/// True when a non-background project has at least one HTTP port to route to.
/// Staged/incomplete projects pass — their own not-ready pages handle them.
async fn project_has_routable_port(db: &sqlx::SqlitePool, project: &crate::db::models::Project) -> bool {
    if matches!(project.status, ProjectStatus::Pending | ProjectStatus::Unconfigured) {
        return true;
    }
    if project.deploy_type == Some(litebin_common::types::DeployType::Compose) {
        sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT 1 FROM project_services WHERE project_id = ? AND port IS NOT NULL)",
        )
        .bind(&project.id)
        .fetch_one(db)
        .await
        .unwrap_or(true)
    } else {
        project.internal_port.is_some()
    }
}

async fn all_service_upstreams(state: &AppState, project: &crate::db::models::Project) -> Vec<String> {
    if project.deploy_type != Some(litebin_common::types::DeployType::Compose) {
        if let Some(port) = project.internal_port {
            return vec![format!(
                "{}:{}",
                litebin_common::types::container_name(&project.id, "web", None),
                port_u16(port)
            )];
        }
        return Vec::new();
    }
    let rows: Vec<(String, Option<i64>)> = sqlx::query_as(
        "SELECT service_name, port FROM project_services WHERE project_id = ? AND status = 'running' AND is_oneshot = 0 AND service_name != ? AND port IS NOT NULL",
    )
    .bind(&project.id)
    .bind(litebin_common::types::DOCKER_PROXY_SERVICE)
    .fetch_all(&state.db)
    .await
    .unwrap_or_default();
    rows.iter()
        .map(|(svc_name, port)| {
            format!(
                "{}:{}",
                litebin_common::types::container_name(&project.id, svc_name, None),
                port_u16(port.unwrap_or(80))
            )
        })
        .collect()
}

async fn resolve_local_upstream(state: &AppState, project: &crate::db::models::Project) -> Option<String> {
    if project.deploy_type != Some(litebin_common::types::DeployType::Compose) {
        let port = project.internal_port?;
        return Some(format!("{}:{}", litebin_common::types::container_name(&project.id, "web", None), port_u16(port)));
    }
    let svc = sqlx::query_as::<_, (String, Option<i64>)>(
        "SELECT service_name, port FROM project_services WHERE project_id = ? AND is_public = 1 AND status = 'running' LIMIT 1",
    )
    .bind(&project.id)
    .fetch_optional(&state.db)
    .await
    .ok()
    .flatten()?;
    let (svc_name, port) = svc;
    Some(format!(
        "{}:{}",
        litebin_common::types::container_name(&project.id, &svc_name, None),
        port_u16(port.unwrap_or(80))
    ))
}

/// Serves the buffered request once its wake finished — remote projects through the agent's Caddy, local ones on
/// the Docker network. None when nothing answered.
async fn proxy_awake(state: &AppState, project: &crate::db::models::Project, req: HeldRequest<'_>) -> Option<Response> {
    let is_remote = project.node_id.as_deref().map(|n| n != "local").unwrap_or(false);
    if is_remote {
        // Master can't reach agent Docker networks — proxy through the agent's Caddy; unreachable → waiting page.
        return super::helpers::remote_proxy_response(
            state,
            project,
            req.method,
            req.uri,
            req.headers,
            req.body,
            PROXY_BUDGET_JUST_WOKEN,
        )
        .await;
    }
    let upstream = resolve_request_upstream(state, project, req.uri.path()).await?;
    Some(
        proxy_with_retry(
            &state.proxy_client,
            req.method,
            req.uri,
            req.headers,
            req.body,
            &upstream,
            PROXY_BUDGET_JUST_WOKEN,
        )
        .await,
    )
}

/// Held-request outcome by client class; success proxies the original request (local: container network, remote: agent Caddy).
async fn held_wake_response(
    state: &AppState,
    project: &crate::db::models::Project,
    client: WakeClient,
    guard: Arc<WakeGuard>,
    req: HeldRequest<'_>,
) -> Response {
    litebin_common::waker::held_wake_response(&project.id, client, guard, || proxy_awake(state, project, req)).await
}

/// Core waker logic — shared by the fallback handler and the subdomain intercept middleware.
pub async fn wake_for_host(
    state: AppState,
    host: &str,
    client: WakeClient,
    method: Method,
    uri: &Uri,
    headers: &HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    // Host may carry a port (`app.localhost:8081`); matching below is host-only.
    let host = host.split(':').next().unwrap_or(host);
    let domain_suffix = format!(".{}", state.platform.domain());

    let project = if host.ends_with(&domain_suffix) {
        // Subdomain URL (e.g., myapp.l8b.in) — extract project ID
        let subdomain = host.split('.').next().unwrap_or("");
        if subdomain.is_empty() {
            return (StatusCode::NOT_FOUND, not_found_page()).into_response();
        }
        match sqlx::query_as::<_, crate::db::models::Project>("SELECT * FROM projects WHERE id = ?")
            .bind(subdomain)
            .fetch_optional(&state.db)
            .await
        {
            Ok(Some(p)) => Some(p),
            Ok(None) => {
                // No project with that ID — check if it's an alias route
                // e.g., "api2.localhost" or "api2.test.localhost"
                let rest = host.strip_suffix(&domain_suffix).unwrap_or("");
                match resolve_alias_project(&state.db, rest).await {
                    Ok(Some(p)) => Some(p),
                    Ok(None) => None,
                    Err(e) => {
                        tracing::error!(error = %e, "waker: db error (alias lookup)");
                        return (StatusCode::INTERNAL_SERVER_ERROR, not_found_page()).into_response();
                    }
                }
            }
            Err(e) => {
                tracing::error!(error = %e, "waker: db error");
                return (StatusCode::INTERNAL_SERVER_ERROR, not_found_page()).into_response();
            }
        }
    } else {
        // Custom domain URL (e.g., app.example.com) — look up by custom_domain
        let host_clean = host.split(':').next().unwrap_or(host);
        match sqlx::query_as::<_, crate::db::models::Project>(
            "SELECT * FROM projects WHERE is_background = 0 AND custom_domain = ?",
        )
        .bind(host_clean)
        .fetch_optional(&state.db)
        .await
        {
            Ok(Some(p)) => Some(p),
            Ok(None) => None,
            Err(e) => {
                tracing::error!(error = %e, "waker: db error (custom_domain lookup)");
                return (StatusCode::INTERNAL_SERVER_ERROR, not_found_page()).into_response();
            }
        }
    };

    let project = match project {
        Some(p) => p,
        None => {
            return (StatusCode::NOT_FOUND, not_found_page()).into_response();
        }
    };

    if project.is_background {
        return (StatusCode::NOT_FOUND, not_found_page()).into_response();
    }

    // A web project with nothing to route to (e.g. imported without an HTTP
    // port) 404s like a background project instead of looping the waiting page.
    if !project_has_routable_port(&state.db, &project).await {
        tracing::warn!(project = %project.id, "waker: project has no HTTP port — returning 404");
        return (StatusCode::NOT_FOUND, not_found_page()).into_response();
    }

    // Demo gatekeeper: session-mode demo hosts, instance-host redirects, and
    // /__demo__/* endpoints. Returns None for all non-demo traffic.
    if let Some(resp) = crate::demo::gatekeeper::handle_wake(&state, &project, &method, uri, headers, &body).await {
        return resp;
    }

    // Use project.id as the canonical key for everything (wake locks, display, etc.)
    let project_id = project.id.clone();
    let is_remote = project.node_id.as_deref().map(|n| n != "local").unwrap_or(false);

    // Waiting-page long-poll: answer with the wake outcome (or "ready" with no guard).
    if uri.path() == WAKE_WAIT_PATH {
        return wake_wait_response(&state.wake_guards, &project_id).await;
    }

    // A project record exists, but no deploy artifacts have been staged yet.
    if project.status == ProjectStatus::Pending {
        tracing::info!(project = %project_id, "waker: project pending, refusing auto-start");
        if client != WakeClient::Document {
            return not_ready_json_response("pending");
        }
        return (StatusCode::SERVICE_UNAVAILABLE, not_ready_page()).into_response();
    }

    // Staged first deploys stay unconfigured until the user confirms start in the CLI.
    // Opening the URL must not bypass that gate.
    if project.status == ProjectStatus::Unconfigured {
        tracing::info!(project = %project_id, "waker: project unconfigured, refusing auto-start");
        if client != WakeClient::Document {
            return not_ready_json_response("unconfigured");
        }
        return (StatusCode::SERVICE_UNAVAILABLE, not_ready_page()).into_response();
    }

    // Deploy/start/stop in progress — show loading, do not spawn another wake.
    if matches!(project.status, ProjectStatus::Deploying | ProjectStatus::Starting | ProjectStatus::Stopping) {
        let action = match project.status {
            ProjectStatus::Stopping => "Stopping",
            ProjectStatus::Starting => "Starting",
            _ => "Deploying",
        };
        return page_or_starting(client, || loading_page(&project_id, action));
    }

    // Unified running/degraded path for ALL projects
    let is_multi = project.deploy_type == Some(litebin_common::types::DeployType::Compose);
    if project.status == ProjectStatus::Running || project.status == ProjectStatus::Degraded {
        // Running but unrouted on master Caddy — proxy straight through the agent, no waiting-page bounce.
        if is_remote {
            if let Some(resp) = super::helpers::remote_proxy_response(
                &state,
                &project,
                method,
                uri,
                headers,
                body,
                PROXY_BUDGET_RUNNING,
            )
            .await
            {
                return resp;
            }
            return page_or_starting(client, || waiting_page(&project_id));
        }

        // If a wake is in progress, wait on its guard; any other operation
        // (deploy, recreate) holding the lock keeps the loading page.
        let lock_held = state.project_locks.get(&project_id).map(|s| s.available_permits() == 0).unwrap_or(false);
        if lock_held {
            if let Some(guard) = state.wake_guards.get(&project_id).map(|g| g.clone()) {
                return held_wake_response(&state, &project, client, guard, HeldRequest { method, uri, headers, body })
                    .await;
            }
            return page_or_starting(client, || loading_page(&project_id, "Updating"));
        }

        let mut public_service_up = true;

        // Fast DB-only check: are any services already marked "stopped"?
        let db_stopped: Vec<String> = match sqlx::query_scalar(
            "SELECT service_name FROM project_services WHERE project_id = ? AND status = 'stopped' AND is_oneshot = 0",
        )
        .bind(&project_id)
        .fetch_all(&state.db)
        .await
        {
            Ok(s) => s,
            Err(e) => {
                tracing::warn!(project_id = %project_id, error = %e, "waker: failed to fetch DB-stopped services");
                Vec::new()
            }
        };

        if !db_stopped.is_empty() {
            tracing::info!(project = %project_id, stopped = ?db_stopped, "waker: has DB-stopped services");
            handle_down_services(&state, &project, &project_id, &mut public_service_up).await;
        }

        // Throttled Docker health check: detect crashed containers
        if public_service_up {
            let should_check = state
                .multi_svc_health_check
                .get(&project_id)
                .map(|t| t.elapsed() >= MULTI_SVC_HEALTH_COOLDOWN)
                .unwrap_or(true);

            if should_check {
                state.multi_svc_health_check.insert(project_id.clone(), std::time::Instant::now());

                let services: Vec<(String, Option<String>)> = match sqlx::query_as(
                    "SELECT service_name, container_id FROM project_services WHERE project_id = ? AND status = 'running' AND container_id IS NOT NULL",
                )
                .bind(&project_id)
                .fetch_all(&state.db)
                .await
                {
                    Ok(s) => s,
                    Err(e) => {
                        tracing::warn!(project_id = %project_id, error = %e, "waker: failed to fetch running services for crash check");
                        Vec::new()
                    }
                };

                let mut crashed_services = Vec::new();
                for (service_name, container_id) in &services {
                    if let Some(cid) = container_id
                        && !state.docker.is_container_running(cid).await.unwrap_or(false)
                    {
                        crashed_services.push(service_name.clone());
                    }
                }

                if !crashed_services.is_empty() {
                    tracing::info!(project = %project_id, crashed = ?crashed_services, "waker: has crashed containers");

                    for service_name in &crashed_services {
                        if let Err(e) = crate::status::set_service_stopped(&state.db, &project_id, service_name).await {
                            tracing::warn!(project_id = %project_id, service = %service_name, error = %e, "waker: failed to set crashed service stopped");
                        }
                    }

                    handle_down_services(&state, &project, &project_id, &mut public_service_up).await;
                }
            }
        }

        if public_service_up {
            // Single-service: fix port drift, then proxy straight to the container (waker reached = stale Caddy route).
            if !is_multi
                && let Some(ref container_id) = project.container_id
                && state.docker.is_container_running(container_id).await.unwrap_or(true)
            {
                if let Ok(Some(actual_port)) = state.docker.inspect_mapped_port(container_id).await {
                    let db_port = u16::try_from(project.mapped_port.unwrap_or(0)).unwrap_or(0);
                    if actual_port != db_port {
                        let now = chrono::Utc::now().timestamp();
                        if let Err(e) = sqlx::query("UPDATE projects SET mapped_port = ?, updated_at = ? WHERE id = ?")
                            .bind(actual_port as i64)
                            .bind(now)
                            .bind(&project_id)
                            .execute(&state.db)
                            .await
                        {
                            tracing::warn!(project_id = %project_id, error = %e, "waker: failed to update mapped_port");
                        }
                        crate::status::sync_single_service_row(
                            &state.db,
                            &project_id,
                            container_id,
                            actual_port as i64,
                        )
                        .await;
                        tracing::info!(project = %project_id, old = %db_port, new = %actual_port, "waker: port drifted, updated DB");
                    }
                }
                let _ = state.route_sync_tx.send(());
                if let Some(port) = project.internal_port.map(port_u16) {
                    let upstream =
                        format!("{}:{}", litebin_common::types::container_name(&project_id, "web", None), port);
                    let resp = proxy_with_retry(
                        &state.proxy_client,
                        method,
                        uri,
                        headers,
                        body,
                        &upstream,
                        PROXY_BUDGET_RUNNING,
                    )
                    .await;
                    if resp.status() != StatusCode::BAD_GATEWAY {
                        state.port_mismatches.remove(&project_id);
                        return resp;
                    }
                    // 502 with a running container: flag wrong-port suspicion once
                    // (cleared on first success); ExposedPorts is a hint, not truth.
                    if !state.port_mismatches.contains_key(&project_id)
                        && let Some(exposed) = state.docker.exposed_container_ports(container_id).await
                        && !exposed.is_empty()
                        && !exposed.contains(&port)
                    {
                        tracing::error!(
                            project = %project_id,
                            routed_port = port,
                            exposed = ?exposed,
                            "waker: upstream refused — container does not declare the routed port (wrong app port?)"
                        );
                        state.port_mismatches.insert(project_id.clone(), (port, exposed));
                    }
                }
                return page_or_starting(client, || waiting_page(&project_id));
            }

            // Multi-service: proxy to the request's upstream (custom path routes win, else public)
            let public_svc = resolve_request_upstream(&state, &project, uri.path()).await;

            if let Some(upstream) = public_svc {
                let upstream = upstream.clone();
                let mut last_resp = proxy_request(
                    &state.proxy_client,
                    method.clone(),
                    &upstream,
                    uri.path_and_query().map(|pq| pq.as_str()),
                    headers,
                    body.clone(),
                )
                .await;
                for _ in 0..2 {
                    if last_resp.status() != StatusCode::BAD_GATEWAY {
                        break;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                    last_resp = proxy_request(
                        &state.proxy_client,
                        method.clone(),
                        &upstream,
                        uri.path_and_query().map(|pq| pq.as_str()),
                        headers,
                        body.clone(),
                    )
                    .await;
                }
                if last_resp.status() == StatusCode::BAD_GATEWAY {
                    return page_or_starting(client, || waiting_page(&project_id));
                }
                return last_resp;
            }

            // No public service found with status='running' in DB — check Docker (stale DB)
            let public_svc_any: Option<(String, Option<i64>, Option<String>)> = sqlx::query_as::<_, (String, Option<i64>, Option<String>)>(
                "SELECT service_name, port, container_id FROM project_services WHERE project_id = ? AND is_public = 1 LIMIT 1",
            )
            .bind(&project_id)
            .fetch_optional(&state.db)
            .await
            .unwrap_or(None);

            if let Some((svc_name, port, container_id)) = public_svc_any
                && let Some(ref cid) = container_id
                && state.docker.is_container_running(cid).await.unwrap_or(false)
            {
                tracing::info!(project = %project_id, service = %svc_name, "waker: public service running but DB stale, syncing status");
                if let Err(e) = crate::status::transition(
                    &state.db,
                    &project_id,
                    ProjectStatus::Running,
                    &crate::status::ProjectUpdateFields::default(),
                    Some(std::slice::from_ref(&svc_name)),
                )
                .await
                {
                    tracing::warn!(project_id = %project_id, error = %e, "waker: failed to sync stale Running status");
                }
                let container_name = litebin_common::types::container_name(&project_id, &svc_name, None);
                let upstream = format!("{}:{}", container_name, port_u16(port.unwrap_or(80)));
                let resp = proxy_request(
                    &state.proxy_client,
                    method.clone(),
                    &upstream,
                    uri.path_and_query().map(|pq| pq.as_str()),
                    headers,
                    body.clone(),
                )
                .await;
                return resp;
            }

            // Public service truly not running — fall through to wake lock
            tracing::warn!(project = %project_id, "waker: public service not running, falling through");
        }
        // If public down, fall through to wake lock below
    }

    if !project.auto_start_enabled {
        return match client {
            // No Retry-After: down until a human re-enables it.
            WakeClient::Document => offline_page(),
            _ => offline_json_response(),
        };
    }

    // Check for recent wake failure — show error page instead of retrying
    if let Some(failed_at) = state.wake_failures.get(&project_id) {
        if failed_at.elapsed() < WAKE_FAILURE_WINDOW {
            return error_page();
        }
        state.wake_failures.remove(&project_id);
    }

    // Single-flight: first caller spawns the wake + guard; others hold on the guard.
    let guard = Arc::new(WakeGuard::new());
    let permit = match state.try_lock_project(&project_id) {
        Some(p) => p,
        None => {
            tracing::info!(project = %project_id, "waker: another operation in progress");
            if let Some(existing) = state.wake_guards.get(&project_id).map(|g| g.clone()) {
                return held_wake_response(
                    &state,
                    &project,
                    client,
                    existing,
                    HeldRequest { method, uri, headers, body },
                )
                .await;
            }
            return page_or_starting(client, || loading_page(&project_id, "Updating"));
        }
    };

    // Publish the guard before yielding so concurrent requests find it.
    state.wake_guards.insert(project_id.clone(), guard.clone());

    let is_stopped = project.status == ProjectStatus::Stopped || project.status == ProjectStatus::Degraded;
    // A compose project on a node wakes as its stack, through the same start a
    // dashboard click uses. That start takes the project lock itself, so the
    // waker's permit is released first.
    let start_as_stack = is_remote && project.deploy_type == Some(litebin_common::types::DeployType::Compose);
    let state_clone = state.clone();
    let project_clone = project.clone();
    let project_probe = project.clone(); // wake_fut's local branch moves project_clone
    let project_id_bg = project_id.clone();
    let guard_task = guard.clone();
    let mut permit = Some(permit);

    tracing::info!(project = %project_id, host = %host, "waker: spawning background wake");

    tokio::spawn(async move {
        use futures_util::FutureExt;

        let stack_start = if start_as_stack {
            drop(permit.take());
            let state_for_start = state_clone.clone();
            let id = project_clone.id.clone();
            // Detached on purpose: the start must run to completion even once
            // the wait below gives up — cancelling it would strand the project
            // half-started.
            Some(tokio::spawn(async move {
                crate::routes::manage::handlers::start_project(
                    axum::extract::State(state_for_start),
                    axum::extract::Path(id.clone()),
                )
                .await
                .map(|_| ())
                .map_err(|error| {
                    tracing::warn!(project = %id, status = %error.status(), error = %error, "waker: stack start failed");
                    (error.status(), error.message().to_string()).into_response()
                })
            }))
        } else {
            None
        };

        let wake_fut = if let Some(start) = stack_start {
            async move {
                match start.await {
                    Ok(result) => result,
                    Err(_) => Err((StatusCode::INTERNAL_SERVER_ERROR, "start task was cancelled").into_response()),
                }
            }
            .boxed()
        } else if is_remote {
            if is_stopped {
                super::helpers::start_stopped_container(&state_clone, &project_clone).boxed()
            } else {
                super::helpers::restart_crashed_container(&state_clone, &project_clone).boxed()
            }
        } else {
            let state_for_start = state_clone.clone();
            async move {
                crate::routes::manage::start_services(
                    &state_for_start,
                    &project_clone,
                    crate::routes::manage::StartServicesOpts {
                        force_recreate: false,
                        pull_images: true,
                        force_pull: false,
                        services: None,
                        connect_orchestrator: true,
                        rollback_on_failure: false,
                        skip_dns_wait: true,
                    },
                )
                .await
                .map_err(|error| (error.status(), error.message().to_string()).into_response())
            }
            .boxed()
        };

        // A stack start pulls images and waits on healthchecks; it takes longer than one container.
        let budget =
            if start_as_stack { std::time::Duration::from_secs(300) } else { std::time::Duration::from_secs(60) };
        let result = tokio::time::timeout(budget, wake_fut).await;

        let mut success = matches!(result, Ok(Ok(())));

        // Readiness: not-ready fails the wake; the container stays up and serves later. Remote gets this via the agent ready flag.
        if success && !is_remote {
            let upstreams = all_service_upstreams(&state_clone, &project_probe).await;
            if !upstreams.is_empty() {
                let docker = state_clone.docker.clone();
                let probe_set = upstreams.clone();
                let ready = litebin_common::wake_wait::readiness_probe_all(
                    &state_clone.proxy_client,
                    &probe_set,
                    litebin_common::wake_wait::WAKE_READINESS_MAX,
                    || {
                        let docker = docker.clone();
                        let probe_set = probe_set.clone();
                        async move { litebin_common::wake_wait::all_upstreams_alive(&docker, &probe_set).await }
                    },
                )
                .await;
                tracing::info!(project = %project_id_bg, count = upstreams.len(), ready = ready, "waker: wake readiness probe done");
                if !ready {
                    success = false;
                }
            }
        }

        if success {
            let _ = state_clone.route_sync_tx.send(());
        } else {
            if result.is_err() {
                tracing::error!(project = %project_id_bg, "waker: background wake timed out");
            } else {
                tracing::error!(project = %project_id_bg, "waker: background wake failed");
            }
            // Track failure so subsequent requests see error page instead of infinite loading
            state_clone.wake_failures.insert(project_id_bg.clone(), std::time::Instant::now());
            let failures = state_clone.wake_failures.clone();
            let pid = project_id_bg.clone();
            tokio::spawn(async move {
                tokio::time::sleep(WAKE_FAILURE_WINDOW).await;
                failures.remove(&pid);
            });
        }

        guard_task.finish(success);

        // Retire the guard after the retention window; identity-checked so a newer guard survives.
        retire_guard(state_clone.wake_guards.clone(), &project_id_bg, guard_task);

        // permit dropped here, releasing the project lock
        drop(permit);
    });

    held_wake_response(&state, &project, client, guard, HeldRequest { method, uri, headers, body }).await
}

/// True when a non-background project has claimed `host` as its custom domain.
async fn apex_claimed_by_project(db: &sqlx::SqlitePool, host: &str) -> bool {
    match sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM projects WHERE is_background = 0 AND custom_domain = ?")
        .bind(host)
        .fetch_one(db)
        .await
    {
        Ok(n) => n > 0,
        Err(e) => {
            tracing::warn!(error = %e, host = %host, "wake: apex custom_domain claim check failed");
            false
        }
    }
}

/// Catch-all for requests that match no API route. Dashboard-host and bare-domain
/// traffic is proxied to the dashboard SPA — the orchestrator is the sole router
/// for the dashboard host. Anything else falls through to the waker.
pub async fn wake(State(state): State<AppState>, req: axum::http::Request<axum::body::Body>) -> Response {
    let (parts, body) = req.into_parts();
    let host = parts.headers.get(axum::http::header::HOST).and_then(|v| v.to_str().ok()).unwrap_or("");
    let client = classify_wake_client(&parts.headers);
    let method = parts.method.clone();
    let uri = parts.uri.clone();
    let headers = parts.headers.clone();
    let body = match buffer_body(body).await {
        Ok(body) => body,
        Err(refused) => return refused,
    };

    // Machine-shaped misses answer in JSON, never the SPA.
    if uri.path() == "/api" || uri.path().starts_with("/api/") {
        return unknown_api_route(&method, uri.path());
    }

    let snap = state.platform.snapshot();
    let host_without_port = host.split(':').next().unwrap_or("");
    let dashboard_hosts = state.platform.platform_hosts();
    // The apex serves the landing page unless a project claims it as a custom
    // domain — a claimed apex is app traffic and must also skip the SPA branch
    // below (the platform domain is itself a dashboard host).
    let apex_host = host_without_port == snap.domain || host_without_port == snap.previous_domain;
    let apex_claimed = apex_host && apex_claimed_by_project(&state.db, host_without_port).await;
    if apex_host && !apex_claimed {
        return ([(axum::http::header::CONTENT_TYPE, "text/html; charset=utf-8")], include_str!("../apex_page.html"))
            .into_response();
    }
    if !apex_claimed && dashboard_hosts.iter().any(|h| h == host_without_port) {
        // The SPA serves GET/HEAD only — anything else here is a missed API call.
        if method != axum::http::Method::GET && method != axum::http::Method::HEAD {
            return unknown_api_route(&method, uri.path());
        }
        return proxy_request(
            &state.proxy_client,
            method,
            &state.config.dashboard_upstream,
            uri.path_and_query().map(|pq| pq.as_str()),
            &headers,
            body,
        )
        .await;
    }

    if !crate::rate_limit::is_trusted_proxy(&headers) {
        return (StatusCode::FORBIDDEN, "direct waker access requires Caddy proxy").into_response();
    }

    wake_for_host(state, host, client, method, &uri, &headers, body).await
}

/// JSON 404 for requests that look like API traffic but matched no route.
fn unknown_api_route(method: &axum::http::Method, path: &str) -> Response {
    (
        axum::http::StatusCode::NOT_FOUND,
        axum::Json(serde_json::json!({
            "ok": false,
            "error": {
                "message": format!("unknown API route: {method} {path}"),
                "hint": "endpoints are root-relative (a /api/ prefix is stripped) — see /openapi.json and /llms.txt"
            }
        })),
    )
        .into_response()
}

/// Middleware that intercepts requests for app subdomains BEFORE axum's route matcher.
/// Without this, a GET to `/auth/login` on an app subdomain would match the orchestrator's
/// POST-only `/auth/login` route and return 405 — the fallback never runs when a path
/// matches but the method doesn't.
pub async fn waker_intercept(
    State(state): State<AppState>,
    req: axum::http::Request<axum::body::Body>,
    next: axum::middleware::Next,
) -> Response {
    let host = req.headers().get(axum::http::header::HOST).and_then(|v| v.to_str().ok()).unwrap_or("").to_string();

    let host_without_port = host.split(':').next().unwrap_or(&host);
    let orchestrator_name =
        std::env::var("ORCHESTRATOR_CONTAINER_NAME").unwrap_or_else(|_| "litebin-orchestrator".into());

    // Platform hosts (current/previous/staged) and internal requests pass through.
    if host_without_port == orchestrator_name || state.platform.platform_hosts().iter().any(|h| h == host_without_port)
    {
        return next.run(req).await;
    }

    // Non-platform requests go through the waker and must come from Caddy.
    if !crate::rate_limit::is_trusted_proxy(req.headers()) {
        return (StatusCode::FORBIDDEN, "direct waker access requires Caddy proxy").into_response();
    }
    let client = classify_wake_client(req.headers());
    let (parts, body) = req.into_parts();
    let method = parts.method.clone();
    let uri = parts.uri.clone();
    let headers = parts.headers.clone();
    let body = match buffer_body(body).await {
        Ok(body) => body,
        Err(refused) => return refused,
    };
    wake_for_host(state, &host, client, method, &uri, &headers, body).await
}
