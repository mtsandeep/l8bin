use std::sync::Arc;
use tokio::task::JoinSet;

use serde_json::json;

use crate::AgentState;

use super::caddy::rebuild_local_caddy;
use litebin_common::sync;

async fn rollback_wake_containers(
    docker: &litebin_common::docker::DockerManager,
    container_ids: &Arc<std::sync::Mutex<Vec<String>>>,
) {
    let ids = container_ids.lock().map(|ids| ids.clone()).unwrap_or_default();
    for container_id in ids.iter().rev() {
        let _ = docker.stop_container(container_id).await;
        let _ = docker.remove_container(container_id).await;
    }
}

/// Wake a multi-service project: read compose.yaml, parse topological order,
/// start all service containers in dependency order, rebuild Caddy, report to master.
pub(super) async fn wake_multi_service(state: &AgentState, project_id: &str) -> anyhow::Result<()> {
    // Read compose.yaml from disk
    let compose_yaml = match litebin_common::docker::DockerManager::read_compose(project_id) {
        Some(yaml) => yaml,
        None => {
            anyhow::bail!("no compose.yaml found for multi-service project {}", project_id);
        }
    };

    let extra_env = crate::routes::containers::read_project_env(project_id);

    let mut plan =
        litebin_common::compose_run::build_compose_run_plan(&compose_yaml, project_id, &extra_env, None, true)?;

    // Capability gate: waking degraded would silently drop host ports or strip
    // sockets — refuse instead.
    let meta = sync::read(&state.project_meta).get(project_id).cloned();
    let is_background = meta.as_ref().map(|e| e.is_background).unwrap_or(false);
    let required = match compose_bollard::analyze_compose_yaml_for_workload(
        &compose_yaml,
        None,
        Some(project_id),
        is_background,
    ) {
        Ok((_, report)) => report.required_capabilities,
        Err(_) => Vec::new(), // analysis failures surface via build_compose_run_plan above
    };
    let conflicts = wake_capability_conflicts(&required, meta.as_ref());
    if !conflicts.is_empty() {
        anyhow::bail!(
            "project '{}' requires capabilities that are not granted: {}. Grant them (Settings → Capabilities), then start again",
            project_id,
            conflicts.join(", ")
        );
    }

    let requests_host_network = plan.configs.iter().any(|config| config.host_network);
    if requests_host_network {
        if !meta.as_ref().is_some_and(|entry| entry.host_network && entry.is_background) {
            anyhow::bail!("host-network workload is not authorized as a background project");
        }
        let host = state.docker.host_info().await.ok();
        litebin_common::docker::require_host_network_eligible(host.as_ref().and_then(|info| info.rootless), Some(3))?;
    }

    // Apply allow_raw_ports flag from agent state
    let allow_raw = meta.as_ref().map(|e| e.allow_raw_ports).unwrap_or(false);
    for config in plan.configs.iter_mut() {
        config.allow_raw_ports = allow_raw;
    }

    // Inject read-only Docker observation only when explicitly granted.
    let docker_observe = meta.as_ref().map(|e| e.docker_observe).unwrap_or(false);
    let proxy_injected = if docker_observe { plan.inject_docker_observe_proxy(project_id)? } else { false };
    let host_observers = plan.host_docker_observer_names();
    let current_proxy =
        if proxy_injected { state.docker.current_docker_observe_proxy(project_id).await? } else { None };
    let reusable_proxy = current_proxy.as_ref().is_some_and(|(_, port)| host_observers.is_empty() || port.is_some());
    let force_recreate_services = if reusable_proxy {
        if let Some((_, Some(port))) = current_proxy {
            plan.inject_host_docker_proxy_endpoint(port);
        }
        plan.reuse_existing_docker_observe_proxy();
        std::collections::HashSet::new()
    } else {
        host_observers
    };
    if proxy_injected && !reusable_proxy {
        state
            .docker
            .pull_image_with_opts(litebin_common::types::DOCKER_OBSERVE_PROXY_IMAGE, false)
            .await
            .map_err(|e| anyhow::anyhow!("failed to prepare Docker observation proxy: {e}"))?;
    } else if !proxy_injected {
        state.docker.remove_by_service_name(project_id, litebin_common::types::DOCKER_PROXY_SERVICE, None).await?;
    }

    // Apply global defaults for services without explicit limits
    if let Some(entry) = meta.as_ref() {
        for config in plan.configs.iter_mut() {
            if config.memory_limit_mb.is_none() {
                config.memory_limit_mb = entry.default_memory_limit_mb;
            }
            if config.cpu_limit.is_none() {
                config.cpu_limit = entry.default_cpu_limit;
            }
        }
    }

    tracing::info!(
        project_id = %project_id,
        services = ?plan.service_order,
        "wake_multi_service: starting services in dependency order"
    );

    // Ensure per-project network
    state.docker.ensure_project_network(project_id, None).await?;
    if proxy_injected {
        let network = litebin_common::types::docker_observe_network_name(project_id, None);
        state.docker.ensure_named_network(&network).await?;
    }

    // Connect the AGENT's Caddy to the project network so it can proxy to containers.
    let caddy_container = litebin_common::types::agent_caddy_container_name();
    let project_network = litebin_common::types::project_network_name(project_id, None);
    let _ = state.docker.connect_container_to_network(&caddy_container, &project_network).await;

    // Connect agent to the project network so it can proxy to containers
    let agent_container = std::env::var("AGENT_CONTAINER_NAME").unwrap_or_else(|_| "litebin-agent".into());
    let _ = state.docker.connect_container_to_network(&agent_container, &project_network).await;

    // Build owned lookup: service_name -> RunServiceConfig
    let mut configs_map: std::collections::HashMap<String, litebin_common::types::RunServiceConfig> =
        plan.configs.iter().map(|c| (c.service_name.clone(), c.clone())).collect();
    let healthy_wait_set: std::collections::HashSet<String> =
        plan.service_order.iter().filter(|s| plan.needs_healthy_wait(s)).cloned().collect();
    let completed_wait_set: std::collections::HashSet<String> =
        plan.service_order.iter().filter(|s| plan.needs_completed_wait(s)).cloned().collect();
    let has_healthcheck: std::collections::HashSet<String> = plan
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

    let mut public_container_id: Option<String> = None;
    let mut public_mapped_port: Option<u16> = None;
    let any_created = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let changed_container_ids = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));

    // Start services level by level — parallel within each level
    for level in &plan.service_levels {
        let mut tasks: JoinSet<Result<(String, String, u16, bool), String>> = JoinSet::new();

        for svc_name in level {
            let run_config = configs_map[svc_name].clone();
            let docker = state.docker.clone();
            let svc = svc_name.clone();
            let is_public = run_config.is_public;
            let is_oneshot = run_config.is_oneshot;
            let is_host_network = run_config.host_network;
            let needs_healthy = healthy_wait_set.contains(svc_name) && has_healthcheck.contains(svc_name);
            let needs_completed = completed_wait_set.contains(svc_name) || is_oneshot;
            let pid = project_id.to_string();
            let any_created = any_created.clone();
            let changed_container_ids = changed_container_ids.clone();
            let force_recreate = force_recreate_services.contains(svc_name);

            tasks.spawn(async move {
                let cname = litebin_common::types::container_name(&pid, &svc, None);

                // Check if container already exists and is running
                if let Ok(Some(existing_id)) = docker.find_container_by_name(&cname).await {
                    if force_recreate {
                        docker.stop_container(&existing_id).await.ok();
                        docker
                            .remove_container(&existing_id)
                            .await
                            .map_err(|e| format!("failed to replace service '{}': {}", svc, e))?;
                    } else {
                        if docker.is_container_running(&existing_id).await.unwrap_or(false) {
                            tracing::info!(
                                project_id = %pid,
                                service = %svc,
                                "wake_multi_service: service already running, skipping"
                            );
                            let port = run_config.port.unwrap_or(80) as u16;
                            return Ok((svc.clone(), existing_id, port, is_public));
                        }

                        // One-shot already exited successfully — leave it alone
                        if is_oneshot {
                            if matches!(docker.container_exit_code(&existing_id).await.ok().flatten(), Some(0)) {
                                tracing::info!(
                                    project_id = %pid,
                                    service = %svc,
                                    "wake_multi_service: one-shot already completed, skipping"
                                );
                                let port = run_config.port.unwrap_or(80) as u16;
                                return Ok((svc.clone(), existing_id, port, is_public));
                            }
                            // Failed or unknown exit — recreate
                            let _ = docker.remove_container(&existing_id).await;
                        } else {
                            // Long-running container exists but is stopped — start it
                            docker
                                .start_existing_container(&existing_id, &svc, is_oneshot)
                                .await
                                .map_err(|e| format!("failed to start service '{}': {}", svc, e))?;
                            if let Ok(mut ids) = changed_container_ids.lock() {
                                ids.push(existing_id.clone());
                            }
                            tracing::info!(
                                project_id = %pid,
                                service = %svc,
                                container = %existing_id,
                                "wake_multi_service: started existing stopped container"
                            );
                            let port = run_config.port.unwrap_or(80) as u16;
                            return Ok((svc.clone(), existing_id, port, is_public));
                        }
                    }
                }

                let (container_id, mapped_port) = docker
                    .run_service_container(&run_config)
                    .await
                    .map_err(|e| format!("failed to start service '{}': {}", svc, e))?;

                any_created.store(true, std::sync::atomic::Ordering::Relaxed);
                if let Ok(mut ids) = changed_container_ids.lock() {
                    ids.push(container_id.clone());
                }

                if svc == litebin_common::types::DOCKER_PROXY_SERVICE
                    && let Err(e) = docker.wait_for_healthy(&container_id, true).await
                {
                    let _ = docker.stop_container(&container_id).await;
                    let _ = docker.remove_container(&container_id).await;
                    return Err(format!("Docker observation proxy failed health check: {e}"));
                }

                if !is_host_network && docker.is_container_running(&container_id).await.unwrap_or(false) {
                    let _ = docker.wait_for_network_ready(&container_id).await;
                }

                if needs_healthy && let Err(e) = docker.wait_for_healthy(&container_id, true).await {
                    tracing::warn!(
                        project_id = %pid,
                        service = %svc,
                        error = %e,
                        "wake_multi_service: healthcheck failed, continuing"
                    );
                }

                if needs_completed {
                    docker
                        .wait_for_completed_successfully(&container_id)
                        .await
                        .map_err(|e| format!("one-shot service '{}' failed: {}", svc, e))?;
                }

                tracing::info!(
                    project_id = %pid,
                    service = %svc,
                    container = %container_id,
                    port = %mapped_port,
                    "wake_multi_service: service created"
                );

                Ok((svc, container_id, mapped_port, is_public))
            });
        }

        // Collect results from this level
        while let Some(result) = tasks.join_next().await {
            match result {
                Ok(Ok((service_name, container_id, mapped_port, is_public))) => {
                    if service_name == litebin_common::types::DOCKER_PROXY_SERVICE
                        && configs_map.values().any(|config| config.host_network && config.docker_observe)
                    {
                        let port = match state.docker.inspect_mapped_port_for(&container_id, "2375/tcp").await {
                            Ok(Some(port)) => port,
                            Ok(None) => {
                                rollback_wake_containers(&state.docker, &changed_container_ids).await;
                                anyhow::bail!("Docker observation proxy did not receive its required loopback mapping");
                            }
                            Err(error) => {
                                rollback_wake_containers(&state.docker, &changed_container_ids).await;
                                return Err(error);
                            }
                        };
                        for config in configs_map.values_mut() {
                            if config.host_network && config.docker_observe {
                                config.env.retain(|value| !value.starts_with("DOCKER_HOST="));
                                config.env.push(format!("DOCKER_HOST=tcp://127.0.0.1:{port}"));
                            }
                        }
                    }
                    if is_public {
                        public_container_id = Some(container_id.clone());
                        public_mapped_port = Some(mapped_port);
                    }
                }
                Ok(Err(e)) => {
                    tracing::error!(error = %e, "wake_multi_service: failed to start service");
                    tasks.abort_all();
                    while tasks.join_next().await.is_some() {}
                    rollback_wake_containers(&state.docker, &changed_container_ids).await;
                    anyhow::bail!("{}", e);
                }
                Err(e) => {
                    tracing::error!(error = %e, "wake_multi_service: service task panicked");
                    tasks.abort_all();
                    while tasks.join_next().await.is_some() {}
                    rollback_wake_containers(&state.docker, &changed_container_ids).await;
                    anyhow::bail!("service task panicked");
                }
            }
        }
    }

    // Rebuild local Caddy with all running containers
    rebuild_local_caddy(state).await?;

    // Report to master with public service info
    if let (Some(cid), Some(port)) = (public_container_id, public_mapped_port) {
        report_wake_to_master(state, project_id, &cid, port).await;
    }

    tracing::info!(project_id = %project_id, "wake_multi_service: all services started");

    // No DNS wait — the readiness probe polls by container name (DNS + accept); a blind sleep would blow the 2s silent hold.

    Ok(())
}

/// Best-effort report to orchestrator about a successful wake.
/// Fire-and-forget — if master is down, this silently fails.
/// Requests are HMAC-signed so the orchestrator can verify authenticity.
pub(super) async fn report_wake_to_master(state: &AgentState, project_id: &str, container_id: &str, mapped_port: u16) {
    let reg = match sync::read(&state.registration).clone() {
        Some(r) => r,
        None => {
            tracing::debug!(project_id, "skipping wake report: agent not registered");
            return;
        }
    };

    let url = reg.wake_report_url;
    let node_id = &reg.node_id;
    let secret = &reg.secret;

    let timestamp = chrono::Utc::now().timestamp();

    // Compute HMAC-SHA256(secret, "{timestamp}\n{node_id}")
    let signature = match litebin_common::agent_auth::sign_agent_request(secret, node_id, timestamp) {
        Some(s) => s,
        None => {
            tracing::warn!("failed to create HMAC");
            return;
        }
    };

    let body = json!({
        "project_id": project_id,
        "container_id": container_id,
        "mapped_port": mapped_port,
    });

    // Fire-and-forget: use a short timeout and ignore errors
    let client = reqwest::Client::new();
    match client
        .post(&url)
        .header("Content-Type", "application/json")
        .header("X-Agent-Id", node_id.as_str())
        .header("X-Agent-Timestamp", timestamp.to_string())
        .header("X-Agent-Signature", signature)
        .json(&body)
        .timeout(litebin_common::timeouts::AGENT_REPORT)
        .send()
        .await
    {
        Ok(resp) if resp.status().is_success() => {
            tracing::info!(project_id, "wake report accepted by orchestrator");
        }
        Ok(resp) => {
            tracing::debug!(
                project_id,
                status = %resp.status(),
                "wake report rejected by orchestrator"
            );
        }
        Err(e) => {
            tracing::debug!(
                project_id,
                error = %e,
                "wake report failed (orchestrator may be down)"
            );
        }
    }
}

/// Required capabilities the pushed project meta does not grant; unknown ids
/// fail closed.
fn wake_capability_conflicts(required: &[String], meta: Option<&crate::ProjectMetaEntry>) -> Vec<String> {
    required
        .iter()
        .filter(|cap| match cap.as_str() {
            "raw-ports" => !meta.map(|e| e.allow_raw_ports).unwrap_or(false),
            "docker-observe" => !meta.map(|e| e.docker_observe).unwrap_or(false),
            "host-network" => !meta.map(|e| e.host_network).unwrap_or(false),
            _ => true,
        })
        .cloned()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::wake_capability_conflicts;
    use crate::ProjectMetaEntry;

    fn entry(allow_raw_ports: bool, docker_observe: bool, host_network: bool) -> ProjectMetaEntry {
        ProjectMetaEntry {
            path_routes: None,
            auto_start_enabled: true,
            is_background: host_network,
            allow_raw_ports,
            docker_observe,
            host_network,
            default_memory_limit_mb: None,
            default_cpu_limit: None,
        }
    }

    #[test]
    fn no_requirements_means_no_conflicts() {
        assert!(wake_capability_conflicts(&[], None).is_empty());
        assert!(wake_capability_conflicts(&[], Some(&entry(false, false, false))).is_empty());
    }

    #[test]
    fn missing_meta_conflicts_with_any_requirement() {
        let required = vec!["raw-ports".to_string()];
        assert_eq!(wake_capability_conflicts(&required, None), required);
    }

    #[test]
    fn granted_capabilities_do_not_conflict() {
        let required = vec!["raw-ports".to_string(), "docker-observe".to_string()];
        let meta = entry(true, true, false);
        assert!(wake_capability_conflicts(&required, Some(&meta)).is_empty());
    }

    #[test]
    fn ungranted_requirements_are_reported_verbatim() {
        let required = vec!["raw-ports".to_string(), "host-network".to_string()];
        let meta = entry(false, false, false);
        assert_eq!(wake_capability_conflicts(&required, Some(&meta)), required);
    }

    #[test]
    fn unknown_capability_fails_closed() {
        let required = vec!["time-travel".to_string()];
        let meta = entry(true, true, true);
        assert_eq!(wake_capability_conflicts(&required, Some(&meta)), required);
    }
}
