use axum::{
    body::Body,
    extract::State,
    http::{Request, Response, StatusCode},
};
use std::sync::Arc;

use crate::{AgentState, WakeGuard};
use litebin_common::proxy::{WakeClient, classify_wake_client};
use litebin_common::wake_wait::{
    MULTI_SVC_HEALTH_COOLDOWN, PROXY_BUDGET_JUST_WOKEN, PROXY_BUDGET_RUNNING, WAKE_FAILURE_WINDOW, WAKE_WAIT_PATH,
};
use litebin_common::waker::{
    HeldRequest, buffer_body, error_page, not_found_page, offline_json_response, offline_page, page_or_starting,
    proxy_request, proxy_with_retry, retire_guard, waiting_page, wake_wait_response,
};

use super::caddy::{find_public_service_upstream, get_domain, rebuild_local_caddy};
use super::multi_service::{report_wake_to_master, wake_multi_service};
use litebin_common::sync;

/// Upstream for a just-woken single-service project, from Docker discovery.
async fn single_service_upstream(state: &AgentState, project_id: &str) -> Option<String> {
    let containers = state.docker.list_running_litebin_containers().await.ok()?;
    let c = containers.into_iter().find(|c| c.project_id == project_id && c.service_name == "web")?;
    Some(format!("{}:{}", c.container_name, c.internal_port))
}

/// Path-aware proxy upstream: custom path routes (from project meta) win by
/// longest match, else the public/single-service upstream.
async fn resolve_proxy_upstream(
    state: &AgentState,
    subdomain: &str,
    is_multi_service: bool,
    path: &str,
) -> Option<String> {
    let routes = sync::read(&state.project_meta)
        .get(subdomain)
        .and_then(|e| e.path_routes.clone())
        .map(|m| m.into_iter().collect::<Vec<(String, String)>>());
    if let Some(upstream) = routes.as_deref().and_then(|r| litebin_common::routing::match_path_route(r, path)) {
        return Some(upstream);
    }
    if is_multi_service {
        find_public_service_upstream(subdomain)
    } else {
        single_service_upstream(state, subdomain).await
    }
}

/// Serves the buffered request once its wake finished: the request's path route wins, else the public or
/// single-service upstream. None when nothing answered.
async fn proxy_awake(
    state: &AgentState,
    subdomain: &str,
    is_multi_service: bool,
    req: HeldRequest<'_>,
) -> Option<Response<Body>> {
    let upstream = resolve_proxy_upstream(state, subdomain, is_multi_service, req.uri.path()).await?;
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

/// Held-request outcome by client class; success proxies the original request to the container network.
async fn held_wake_response(
    state: &AgentState,
    subdomain: &str,
    is_multi_service: bool,
    client: WakeClient,
    guard: Arc<WakeGuard>,
    req: HeldRequest<'_>,
) -> Response<Body> {
    litebin_common::waker::held_wake_response(subdomain, client, guard, || {
        proxy_awake(state, subdomain, is_multi_service, req)
    })
    .await
}

/// Catch-all wake handler for the agent.
/// Extracts the subdomain from the Host header, finds the matching container
/// by name (`litebin-{subdomain}`), and wakes it if stopped.
/// For multi-service projects, health-checks all services (throttled) and proxies.
pub async fn wake(State(state): State<AgentState>, req: Request<Body>) -> Response<Body> {
    let (parts, body) = req.into_parts();
    let headers = parts.headers.clone();
    let method = parts.method.clone();
    let uri = parts.uri.clone();
    let client = classify_wake_client(&headers);
    let body = match buffer_body(body).await {
        Ok(body) => body,
        Err(refused) => return refused,
    };

    let domain = match get_domain(&state) {
        Some(d) => d,
        None => {
            return not_found_page();
        }
    };

    // Extract subdomain from Host header
    let host = headers.get("host").and_then(|v| v.to_str().ok()).unwrap_or("");

    let subdomain = match extract_subdomain(host, &domain) {
        Some(s) => s.to_string(),
        None => {
            return not_found_page();
        }
    };

    let is_background =
        sync::read(&state.project_meta).get(&subdomain).map(|entry| entry.is_background).unwrap_or(false);
    if is_background {
        return not_found_page();
    }

    // Waiting-page long-poll: answer with the wake outcome (or "ready" with no guard).
    if uri.path() == WAKE_WAIT_PATH {
        return wake_wait_response(&state.wake_locks, &subdomain).await;
    }

    // A Docker observation sidecar does not make a single-image project
    // multi-service. The persisted Compose file is the source of truth.
    let is_multi_service = litebin_common::docker::DockerManager::read_compose(&subdomain).is_some();

    // The project's containers: `litebin-{id}` — a single-service project's
    // only one, or a compose project's `web` service — plus, for a compose
    // project, its other services `litebin-{id}.{service}`. A single-service
    // project is its own container alone: a sidecar sharing the prefix must not
    // be woken in its place.
    let single = state.docker.find_container_by_name(&format!("litebin-{subdomain}")).await.ok().flatten();
    let containers: Vec<String> = if is_multi_service {
        let mut ids = single.iter().cloned().collect::<Vec<_>>();
        ids.extend(state.docker.list_containers_by_prefix(&format!("litebin-{subdomain}.")).await.unwrap_or_default());
        ids
    } else {
        single.into_iter().collect()
    };
    let Some(container_id) = containers.first().cloned() else {
        return not_found_page();
    };

    // A compose project is up while any of its services is.
    let is_running = if is_multi_service {
        let mut any = false;
        for id in &containers {
            if state.docker.is_container_running(id).await.unwrap_or(false) {
                any = true;
                break;
            }
        }
        any
    } else {
        state.docker.is_container_running(&container_id).await.unwrap_or(false)
    };

    if is_running && is_multi_service {
        // Wake still in progress: wait on its guard.
        if let Some(guard) = state.wake_locks.get(&subdomain).map(|g| g.clone()) {
            return held_wake_response(
                &state,
                &subdomain,
                true,
                client,
                guard,
                HeldRequest { method, uri: &uri, headers: &headers, body },
            )
            .await;
        }

        // Multi-service running: health-check all services (throttled) and proxy to container.
        let should_check = state
            .multi_svc_health_check
            .get(&subdomain)
            .map(|t| t.elapsed() >= MULTI_SVC_HEALTH_COOLDOWN)
            .unwrap_or(true);

        let mut public_service_up = true;

        if should_check {
            state.multi_svc_health_check.insert(subdomain.clone(), std::time::Instant::now());

            let stopped_services = crashed_containers(&state, &subdomain, &containers).await;

            if !stopped_services.is_empty() {
                tracing::info!(project = %subdomain, stopped = ?stopped_services, "agent waker: multi-service has crashed services");

                // Check if the public service is among the crashed ones
                let public_upstream = find_public_service_upstream(&subdomain);
                let public_container_name = public_upstream.as_ref().and_then(|u| u.split(':').next()).unwrap_or("");

                let public_down = stopped_services.iter().any(|s| s == public_container_name);

                if public_down {
                    // Public service is down — fall through to wake lock (loading page)
                    public_service_up = false;
                } else {
                    // Non-public services down but public service up — silently recover in background
                    let state_clone = state.clone();
                    let subdomain_clone = subdomain.clone();
                    // Checks pause while this runs, so recoveries never overlap.
                    let now = std::time::Instant::now();
                    state.multi_svc_health_check.insert(subdomain.clone(), now + RECOVERY_MAX);
                    tokio::spawn(async move {
                        tracing::info!(project = %subdomain_clone, "agent waker: background recovery of degraded services");
                        // A service that cannot start is retried after the failure window, not on every request.
                        let mut next_check = std::time::Duration::ZERO;
                        match wake_multi_service(&state_clone, &subdomain_clone).await {
                            Ok(_) => {
                                if let Err(e) = rebuild_local_caddy(&state_clone).await {
                                    tracing::error!(project = %subdomain_clone, error = %e, "agent waker: failed to rebuild Caddy after recovery");
                                }
                                tracing::info!(project = %subdomain_clone, "agent waker: background recovery succeeded");
                            }
                            Err(e) => {
                                tracing::warn!(project = %subdomain_clone, error = %e, "agent waker: background recovery failed");
                                next_check = WAKE_FAILURE_WINDOW;
                            }
                        }
                        let now = std::time::Instant::now();
                        state_clone.multi_svc_health_check.insert(subdomain_clone, now + next_check);
                    });
                }
            }
        }

        if public_service_up {
            // Public service is healthy — proxy to the request's upstream (path routes win)
            if let Some(upstream) = resolve_proxy_upstream(&state, &subdomain, true, uri.path()).await {
                let resp = proxy_request(
                    &state.proxy_client,
                    method,
                    &upstream,
                    uri.path_and_query().map(|pq| pq.as_str()),
                    &headers,
                    body,
                )
                .await;
                if resp.status() == StatusCode::BAD_GATEWAY {
                    return page_or_starting(client, || waiting_page(&subdomain));
                }
                return resp;
            }
            tracing::warn!(project = %subdomain, "agent waker: multi-service has no public service upstream, falling through");
        }
        // Public service is down — fall through to wake lock below
    } else if is_running {
        // Running but unrouted: rebuild local Caddy, then proxy straight to the container for every client class.
        if let Err(e) = rebuild_local_caddy(&state).await {
            tracing::error!(project = %subdomain, error = %e, "agent waker: failed to rebuild Caddy");
        }
        if let Some(upstream) = single_service_upstream(&state, &subdomain).await {
            let resp =
                proxy_with_retry(&state.proxy_client, method, &uri, &headers, body, &upstream, PROXY_BUDGET_RUNNING)
                    .await;
            if resp.status() != StatusCode::BAD_GATEWAY {
                return resp;
            }
        }
        return page_or_starting(client, || waiting_page(&subdomain));
    }

    // Check auto_start_enabled before waking
    let auto_start = sync::read(&state.project_meta).get(&subdomain).map(|e| e.auto_start_enabled).unwrap_or(true); // default true if not pushed yet

    if !auto_start {
        return match client {
            WakeClient::Document => offline_page(),
            _ => offline_json_response(),
        };
    }

    // Container is stopped — single-flight wake.
    //
    // DashMap `entry()` holds the shard write lock until the Entry is dropped, and
    // re-acquiring the same shard from that task (`get`/`remove`) deadlocks. So the
    // occupied path goes through `get()`, and `entry()` is only used for the insert.
    if let Some(existing) = state.wake_locks.get(&subdomain).map(|g| g.clone()) {
        return handle_existing_wake_guard(
            &state,
            &subdomain,
            is_multi_service,
            client,
            existing,
            HeldRequest { method, uri: &uri, headers: &headers, body },
        )
        .await;
    }

    let guard = std::sync::Arc::new(WakeGuard::new());

    match state.wake_locks.entry(subdomain.clone()) {
        dashmap::mapref::entry::Entry::Vacant(entry) => {
            // We're the first — insert guard and spawn background wake.
            entry.insert(guard.clone());
            let state_clone = state.clone();
            let subdomain_clone = subdomain.clone();
            let container_id_clone = container_id.clone();
            let is_multi_clone = is_multi_service;
            let guard_task = guard.clone();

            tokio::spawn(async move {
                if is_multi_clone {
                    tracing::info!(project_id = %subdomain_clone, "agent wake: multi-service wake");
                    let result = wake_multi_service(&state_clone, &subdomain_clone).await;
                    let success = match result {
                        Ok(()) => {
                            // Not-ready fails the wake; the container stays up and serves once it boots.
                            match find_public_service_upstream(&subdomain_clone) {
                                Some(upstream) => {
                                    let docker = state_clone.docker.clone();
                                    let alive_upstream = upstream.clone();
                                    let ready = litebin_common::wake_wait::readiness_probe(
                                        &state_clone.proxy_client,
                                        &upstream,
                                        litebin_common::wake_wait::WAKE_READINESS_MAX,
                                        || {
                                            let docker = docker.clone();
                                            let alive_upstream = alive_upstream.clone();
                                            async move {
                                                litebin_common::wake_wait::upstream_container_alive(
                                                    &docker,
                                                    &alive_upstream,
                                                )
                                                .await
                                            }
                                        },
                                    )
                                    .await;
                                    tracing::info!(project = %subdomain_clone, upstream = %upstream, ready = ready, "agent wake: readiness probe done");
                                    ready
                                }
                                None => true,
                            }
                        }
                        Err(e) => {
                            tracing::warn!(project_id = %subdomain_clone, error = %e, "agent wake: multi-service failed");
                            false
                        }
                    };
                    guard_task.finish(success);
                } else {
                    tracing::info!(
                        project_id = %subdomain_clone,
                        container_id = %container_id_clone,
                        "agent wake: starting container"
                    );

                    let result = async {
                        // Check if .env has changed — if so, recreate to pick up new vars
                        let env_changed = crate::routes::containers::env_has_changed(&subdomain_clone);
                        let docker_observe = sync::read(&state_clone.project_meta)
                            .get(&subdomain_clone)
                            .cloned()
                            .is_some_and(|meta| meta.docker_observe);

                        if env_changed || docker_observe {
                            // Read metadata to recreate without asking orchestrator
                            let meta = crate::routes::containers::read_project_metadata(&subdomain_clone);
                            match meta {
                                Some(meta) => {
                                    tracing::info!(project_id = %subdomain_clone, "agent wake: env changed, recreating container");
                                    let _ = state_clone.docker.remove_by_name(&subdomain_clone).await;

                                    let extra_env = crate::routes::containers::read_project_env(&subdomain_clone);
                                    let project = litebin_common::types::Project {
                                        id: subdomain_clone.clone(),
                                        user_id: String::new(),
                                        name: None,
                                        description: None,
                                        is_background: false,
                                        image: Some(meta.image.clone()),
                                        internal_port: meta.internal_port,
                                        mapped_port: None,
                                        container_id: None,
                                        node_id: None,
                                        status: litebin_common::types::ProjectStatus::Running,
                                        cmd: meta.cmd.clone(),
                                        memory_limit_mb: meta.memory_limit_mb,
                                        cpu_limit: meta.cpu_limit,
                                        custom_domain: None,
                                        volumes: meta.volumes.as_ref().and_then(|v| litebin_common::types::serialize_volumes(v)),
                                        auto_stop_enabled: false,
                                        auto_stop_timeout_mins: 0,
                                        auto_start_enabled: false,
                                        allow_raw_ports: false,
                                        allow_docker_access: false,
                                        last_active_at: None,
                                        service_count: None,
                                        service_summary: None,
                                        deploy_type: None,
                                        demo_parent_id: None,
                                        created_at: 0,
                                        updated_at: 0,
                                    };

                                    let (new_container_id, port) =
                                        crate::routes::containers::run_single_plan(
                                            &state_clone,
                                            &project,
                                            extra_env,
                                            docker_observe,
                                        )
                                        .await?;
                                    crate::routes::containers::write_env_snapshot(&subdomain_clone);

                                    rebuild_local_caddy(&state_clone).await?;
                                    report_wake_to_master(&state_clone, &subdomain_clone, &new_container_id, port).await;
                                    tracing::info!(project_id = %subdomain_clone, port = %port, "agent wake: container recreated with new env");
                                    return anyhow::Ok(());
                                }
                                None => {
                                    tracing::warn!(project_id = %subdomain_clone, "agent wake: env changed but no metadata.json, falling back to docker start");
                                    // Fall through to docker start below
                                }
                            }
                        }

                        // Fast path: env unchanged, just start the existing container
                        state_clone
                            .docker
                            .start_existing_container(&container_id_clone, "web", false)
                            .await?;

                        // Wait briefly for port assignment
                        tokio::time::sleep(std::time::Duration::from_millis(500)).await;

                        // Get the mapped port (non-fatal — 0 if not found)
                        let port = state_clone.docker.inspect_mapped_port(&container_id_clone).await?.unwrap_or(0);
                        tracing::info!(
                            project_id = %subdomain_clone,
                            port = %port,
                            "agent wake: container started"
                        );

                        // Rebuild local Caddy with all running containers
                        rebuild_local_caddy(&state_clone).await?;

                        // Report to master (best-effort, don't block on failure)
                        report_wake_to_master(&state_clone, &subdomain_clone, &container_id_clone, port).await;

                        anyhow::Ok(())
                    }
                    .await;

                    let success = match result {
                        Ok(()) => {
                            tracing::info!(project_id = %subdomain_clone, "agent wake: success");
                            // Readiness: guard success means "app accepting
                            // connections". A not-ready result fails the wake — the
                            // container stays up and serves once it finishes booting.
                            match single_service_upstream(&state_clone, &subdomain_clone).await {
                                Some(upstream) => {
                                    let docker = state_clone.docker.clone();
                                    let alive_upstream = upstream.clone();
                                    let ready = litebin_common::wake_wait::readiness_probe(
                                        &state_clone.proxy_client,
                                        &upstream,
                                        litebin_common::wake_wait::WAKE_READINESS_MAX,
                                        || {
                                            let docker = docker.clone();
                                            let alive_upstream = alive_upstream.clone();
                                            async move {
                                                litebin_common::wake_wait::upstream_container_alive(
                                                    &docker,
                                                    &alive_upstream,
                                                )
                                                .await
                                            }
                                        },
                                    )
                                    .await;
                                    tracing::info!(project = %subdomain_clone, upstream = %upstream, ready = ready, "agent wake: readiness probe done");
                                    ready
                                }
                                None => true,
                            }
                        }
                        Err(e) => {
                            tracing::warn!(project_id = %subdomain_clone, error = %e, "agent wake: failed");
                            false
                        }
                    };
                    guard_task.finish(success);
                }

                // Retire the finished guard after the retention window.
                retire_guard(state_clone.wake_locks.clone(), &subdomain_clone, guard_task);
            });

            held_wake_response(
                &state,
                &subdomain,
                is_multi_service,
                client,
                guard,
                HeldRequest { method, uri: &uri, headers: &headers, body },
            )
            .await
        }
        dashmap::mapref::entry::Entry::Occupied(entry) => {
            // Lost the get()->entry() race — drop the Entry before further map access.
            let existing = entry.get().clone();
            drop(entry);
            handle_existing_wake_guard(
                &state,
                &subdomain,
                is_multi_service,
                client,
                existing,
                HeldRequest { method, uri: &uri, headers: &headers, body },
            )
            .await
        }
    }
}

/// A wake guard already exists for `subdomain` — in-flight, completed-success, or
/// completed-failed. Must be called without a live DashMap Entry: the completed
/// branches call `wake_locks.remove()` on the same shard.
async fn handle_existing_wake_guard(
    state: &AgentState,
    subdomain: &str,
    is_multi_service: bool,
    client: WakeClient,
    existing: Arc<WakeGuard>,
    req: HeldRequest<'_>,
) -> Response<Body> {
    if existing.is_completed() && !existing.is_success() {
        // Remove old lock so the next request can start a fresh wake
        state.wake_locks.remove(subdomain);
        return page_or_starting(client, error_page);
    }
    if existing.is_completed() {
        state.wake_locks.remove(subdomain);
    }
    held_wake_response(state, subdomain, is_multi_service, client, existing, req).await
}

/// Longest a background recovery may hold off the next health check; it normally ends the pause itself.
const RECOVERY_MAX: std::time::Duration = std::time::Duration::from_secs(600);

/// Names of the project's containers that should be up and are not. `container_ids`
/// is every container of the project, `web` included.
async fn crashed_containers(state: &AgentState, project_id: &str, container_ids: &[String]) -> Vec<String> {
    let oneshots = completed_oneshot_container_names(project_id);
    let mut crashed = Vec::new();
    for id in container_ids {
        let inspect = match state.docker.inspect_container(id).await {
            Ok(inspect) => inspect,
            Err(e) => {
                tracing::warn!(project = %project_id, container_id = %id, error = %e, "agent waker: health check skipped a container");
                continue;
            }
        };
        let name = inspect.name.as_deref().unwrap_or_default().trim_start_matches('/');
        let container = inspect.state.as_ref();
        let running = container.and_then(|s| s.running).unwrap_or(false);
        let exit_code = container.and_then(|s| s.exit_code);
        if is_crashed(running, exit_code, oneshots.contains(name)) {
            crashed.push(name.to_string());
        }
    }
    crashed
}

/// A one-shot that exited 0 has done its job; anything else that is not running is down.
fn is_crashed(running: bool, exit_code: Option<i64>, is_oneshot: bool) -> bool {
    !running && !(is_oneshot && exit_code == Some(0))
}

/// Container names for compose one-shot services (`service_completed_successfully`).
fn completed_oneshot_container_names(project_id: &str) -> std::collections::HashSet<String> {
    let Some(yaml) = litebin_common::docker::DockerManager::read_compose(project_id) else {
        return std::collections::HashSet::new();
    };
    let extra_env = crate::routes::containers::read_project_env(project_id);
    let Ok(plan) = litebin_common::compose_run::build_compose_run_plan(&yaml, project_id, &extra_env, None, false)
    else {
        return std::collections::HashSet::new();
    };
    plan.configs
        .iter()
        .filter(|c| c.is_oneshot)
        .map(|c| litebin_common::types::container_name(project_id, &c.service_name, None))
        .collect()
}

fn extract_subdomain<'a>(host: &'a str, domain: &str) -> Option<&'a str> {
    // Strip port
    let hostname = host.split(':').next()?;
    let suffix = format!(".{}", domain);
    if hostname.ends_with(&suffix) {
        let sub = &hostname[..hostname.len() - suffix.len()];
        if !sub.is_empty() {
            return Some(sub);
        }
    }
    None
}

#[cfg(test)]
mod crash_detection_tests {
    use super::{crashed_containers, is_crashed};
    use axum::{Json, Router};
    use litebin_common::docker::DockerManager;
    use serde_json::json;
    use std::sync::Arc;

    #[test]
    fn only_a_one_shot_that_exited_zero_may_be_down() {
        assert!(!is_crashed(true, None, false));
        assert!(is_crashed(false, Some(0), false));
        assert!(is_crashed(false, Some(1), true));
        assert!(!is_crashed(false, Some(0), true));
    }

    /// Containers are looked up by the ids Docker returned and reported by name, which
    /// is what the caller compares with the public service.
    #[tokio::test]
    async fn a_stopped_container_is_reported_by_name() {
        // Path: /v1.xx/containers/{id}/json
        let app = Router::new().fallback(|uri: axum::http::Uri| async move {
            let id = uri.path().split('/').rev().nth(1).unwrap_or_default().to_string();
            let (name, running) = match id.as_str() {
                "id-api" => ("/litebin-shop.api", false),
                _ => ("/litebin-shop.db", true),
            };
            Json(json!({ "Id": id, "Name": name, "State": { "Running": running, "ExitCode": 1 } }))
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await });

        let mut state = Arc::unwrap_or_clone(super::wake_guard_tests::test_state());
        state.docker = Arc::new(DockerManager::new_for_tests_at(&url));

        let crashed = crashed_containers(&state, "shop", &["id-db".to_string(), "id-api".to_string()]).await;
        assert_eq!(crashed, ["litebin-shop.api"]);
    }
}

#[cfg(test)]
mod wake_guard_tests {
    //! Guards must be handled without holding a DashMap Entry — the completed
    //! branches call `wake_locks.remove()` on the same shard, which deadlocks
    //! if an Entry is still held.

    use super::{HeldRequest, WakeClient, handle_existing_wake_guard};
    use crate::{AgentState, WakeGuard};
    use axum::http::{HeaderMap, Method, StatusCode, Uri};
    use std::sync::Arc;
    use std::time::Duration;

    pub(super) fn test_state() -> Arc<AgentState> {
        Arc::new(AgentState {
            config: Arc::new(crate::config::Config {
                agent_port: 0,
                upload_port: 0,
                backup_port: 0,
                cert_path: String::new(),
                key_path: String::new(),
                ca_cert_path: String::new(),
                public_ip: String::new(),
                caddy_admin_url: "http://127.0.0.1:1".into(),
                cert_pem: String::new(),
                key_pem: String::new(),
            }),
            docker: Arc::new(litebin_common::docker::DockerManager::new_for_tests()),
            caddy: None,
            wake_locks: Arc::new(dashmap::DashMap::new()),
            registration: Arc::new(std::sync::RwLock::new(None)),
            last_caddy_config: Arc::new(std::sync::RwLock::new(None)),
            project_meta: Arc::new(std::sync::RwLock::new(std::collections::HashMap::new())),
            proxy_client: reqwest::Client::new(),
            multi_svc_health_check: Arc::new(dashmap::DashMap::new()),
            upload_store: Arc::new(
                litebin_common::upload::UploadStore::new(
                    std::env::temp_dir().join(format!("l8b-wake-test-{}", std::process::id())),
                    litebin_common::upload::DEFAULT_CHUNK_SIZE,
                )
                .unwrap(),
            ),
            volume_usage_cache: Arc::new(dashmap::DashMap::new()),
            volume_du_refreshing: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            container_disk_cache: Arc::new(dashmap::DashMap::new()),
        })
    }

    /// A failed wake's guard lingers for the retention window; a retry in that
    /// window takes the completed-failed branch.
    fn seed_failed_guard(state: &AgentState, subdomain: &str) {
        let guard = Arc::new(WakeGuard::new());
        guard.finish(false);
        state.wake_locks.insert(subdomain.to_string(), guard);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn completed_failed_guard_is_removed_without_deadlock() {
        let state = test_state();
        seed_failed_guard(&state, "frozen-app");

        let uri = Uri::from_static("/");
        let headers = HeaderMap::new();
        let existing = state.wake_locks.get("frozen-app").map(|g| g.clone()).unwrap();
        let fut = handle_existing_wake_guard(
            &state,
            "frozen-app",
            false,
            WakeClient::Document,
            existing,
            HeldRequest { method: Method::GET, uri: &uri, headers: &headers, body: axum::body::Bytes::new() },
        );
        // Entry-held-across-remove would deadlock; the timeout turns that into a failure.
        let resp = tokio::time::timeout(Duration::from_secs(5), fut).await.expect("must not deadlock");
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
        // The failed-wake page, with the content type and retry hint every waker page carries.
        assert_eq!(
            resp.headers().get("content-type").and_then(|value| value.to_str().ok()),
            Some("text/html; charset=utf-8")
        );
        assert_eq!(resp.headers().get("retry-after").and_then(|value| value.to_str().ok()), Some("30"));
        assert_eq!(resp.headers().get("x-robots-tag").and_then(|value| value.to_str().ok()), Some("noindex"));
        assert!(
            state.wake_locks.get("frozen-app").is_none(),
            "completed-failed guard must be removed so the next request starts a fresh wake"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_retries_of_failed_wake_all_return() {
        let state = test_state();
        seed_failed_guard(&state, "frozen-app");

        let mut handles = Vec::new();
        for _ in 0..8 {
            let state = state.clone();
            handles.push(tokio::spawn(async move {
                let uri = Uri::from_static("/");
                let headers = HeaderMap::new();
                let existing = state.wake_locks.get("frozen-app").map(|g| g.clone());
                match existing {
                    Some(existing) => {
                        let fut = handle_existing_wake_guard(
                            &state,
                            "frozen-app",
                            false,
                            WakeClient::Document,
                            existing,
                            HeldRequest {
                                method: Method::GET,
                                uri: &uri,
                                headers: &headers,
                                body: axum::body::Bytes::new(),
                            },
                        );
                        tokio::time::timeout(Duration::from_secs(5), fut).await.expect("must not deadlock").status()
                    }
                    // Guard already removed by a concurrent task — that is fine.
                    None => StatusCode::SERVICE_UNAVAILABLE,
                }
            }));
        }
        for h in handles {
            assert_eq!(h.await.unwrap(), StatusCode::SERVICE_UNAVAILABLE);
        }
        assert!(state.wake_locks.get("frozen-app").is_none());
    }
}
