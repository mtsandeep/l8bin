use std::time::Duration;

use litebin_common::docker::DockerErrorKind;
use litebin_common::types::{DeployType, Project, ProjectStatus};

use crate::AppState;
use crate::status::{self, ProjectUpdateFields};

/// Background task that periodically stops idle containers.
pub async fn run_janitor(state: AppState, mut shutdown_rx: tokio::sync::watch::Receiver<bool>) {
    let interval = Duration::from_secs(state.config.janitor_interval_secs);

    tracing::info!(interval_secs = state.config.janitor_interval_secs, "janitor started");

    loop {
        tokio::select! {
            _ = shutdown_rx.changed() => {
                tracing::info!("janitor shutting down");
                break;
            }
            _ = tokio::time::sleep(interval) => {
                let r = state.router.read().await.clone();
                if let Err(e) = sweep(&state, r.as_ref()).await {
                    tracing::error!(error = %e, "janitor sweep failed");
                }
            }
        }
    }
}

async fn sweep(state: &AppState, router: &dyn litebin_common::routing::RoutingProvider) -> anyhow::Result<()> {
    if let Err(e) = reap_orphaned_containers(state).await {
        tracing::warn!(error = %e, "janitor: orphan reaper failed");
    }

    // Retire an expired previous domain (24h grace after a domain change).
    let retire_at: Option<i64> =
        match sqlx::query_scalar("SELECT CAST(value AS INTEGER) FROM settings WHERE key = 'previous_domain_retire_at'")
            .fetch_optional(&state.db)
            .await
        {
            Ok(v) => v.flatten(),
            Err(e) => {
                tracing::warn!(error = %e, "janitor: failed to read previous_domain_retire_at");
                None
            }
        };
    if retire_at.is_some_and(|at| at <= chrono::Utc::now().timestamp()) {
        let _ = crate::routes::global_settings::retire_previous_domain(state).await;
    }

    let idle = idle_projects(&state.db, chrono::Utc::now().timestamp()).await?;
    if idle.is_empty() {
        tracing::debug!("janitor: no idle projects");
        return Ok(());
    }
    tracing::info!(count = idle.len(), "janitor: found idle projects");

    // Claim each project, then mark it stopped. One project failing never strands the others.
    let mut claimed = Vec::new();
    for project in idle {
        let project_id = project.id.clone();
        match claim_idle_project(state, project).await {
            Ok(Some(stopping)) => claimed.push(stopping),
            Ok(None) => tracing::debug!(project = %project_id, "janitor: project is busy or active again, skipping"),
            Err(e) => tracing::warn!(project = %project_id, error = %e, "janitor: failed to stop project, skipping"),
        }
    }
    if claimed.is_empty() {
        return Ok(());
    }

    // Resync routes — stopped projects are now excluded, so requests hit the
    // waker instead of a dead upstream (eliminates the 502/timeout window). The
    // containers stop either way: Caddy falls back to the waker on a 502, while a
    // project marked stopped with its containers running would never be swept again.
    if let Err(e) = sync_routes(state, router).await {
        tracing::warn!(error = %e, "janitor: route sync failed; stopping idle containers anyway");
    }

    for stopping in claimed {
        stop_containers(state, &stopping).await;
    }

    Ok(())
}

/// True once a project has gone its whole timeout without traffic. Idleness is
/// anchored at creation when no activity was ever recorded: a missing timestamp
/// must not count as instantly idle.
fn is_idle(project: &Project, now: i64) -> bool {
    now - project.last_active_at.unwrap_or(project.created_at) >= project.auto_stop_timeout_mins * 60
}

/// Running web projects that opted into auto-stop and are past their timeout.
pub(crate) async fn idle_projects(db: &sqlx::SqlitePool, now: i64) -> Result<Vec<Project>, sqlx::Error> {
    let candidates = sqlx::query_as::<_, Project>(
        "SELECT * FROM projects WHERE is_background = 0 AND status = 'running' AND auto_stop_enabled = 1",
    )
    .fetch_all(db)
    .await?;
    Ok(candidates.into_iter().filter(|project| is_idle(project, now)).collect())
}

/// An idle project marked stopped, with the containers left to stop.
pub(crate) struct StoppingProject {
    project: Project,
    container_ids: Vec<String>,
    /// Held until the containers are down, so no wake or deploy starts them meanwhile.
    _permit: tokio::sync::OwnedSemaphorePermit,
}

/// Lock `project` and mark it stopped. `None` when another operation holds it, or
/// when it was used, stopped or redeployed since it was listed as idle.
pub(crate) async fn claim_idle_project(state: &AppState, project: Project) -> anyhow::Result<Option<StoppingProject>> {
    let Some(permit) = state.try_lock_project(&project.id) else { return Ok(None) };

    let current: Option<Project> =
        sqlx::query_as("SELECT * FROM projects WHERE id = ?").bind(&project.id).fetch_optional(&state.db).await?;
    let now = chrono::Utc::now().timestamp();
    let Some(project) =
        current.filter(|p| p.status == ProjectStatus::Running && p.auto_stop_enabled && is_idle(p, now))
    else {
        return Ok(None);
    };

    // Read the containers first: the transition below cascades to the service rows.
    let container_ids: Vec<String> = if project.deploy_type == Some(DeployType::Compose) {
        sqlx::query_scalar(
            "SELECT container_id FROM project_services WHERE project_id = ? AND container_id IS NOT NULL AND container_id != ''",
        )
        .bind(&project.id)
        .fetch_all(&state.db)
        .await?
    } else {
        project.container_id.clone().into_iter().collect()
    };

    status::transition(
        &state.db,
        &project.id,
        ProjectStatus::Stopped,
        &ProjectUpdateFields { mapped_port: Some(None), ..Default::default() },
        None,
    )
    .await?;

    Ok(Some(StoppingProject { project, container_ids, _permit: permit }))
}

async fn sync_routes(state: &AppState, router: &dyn litebin_common::routing::RoutingProvider) -> anyhow::Result<()> {
    let orchestrator_upstream = format!("litebin-orchestrator:{}", state.config.port);
    let routes =
        crate::routing_helpers::resolve_all_routes(&state.db, &state.platform.domain(), &orchestrator_upstream).await?;
    router
        .sync_routes(
            &routes,
            &state.platform.domain(),
            crate::platform::previous_domain(&state.db).await?.as_deref(),
            &orchestrator_upstream,
            &state.platform.dashboard_subdomain(),
            &state.platform.poke_subdomain(),
            false,
        )
        .await
}

/// Stop the project's containers, dependents first, and remove its observation proxy.
async fn stop_containers(state: &AppState, stopping: &StoppingProject) {
    let project = &stopping.project;
    let remote_node = project.node_id.as_deref().filter(|node| *node != "local");
    let proxy_name =
        litebin_common::types::container_name(&project.id, litebin_common::types::DOCKER_PROXY_SERVICE, None);

    for container_id in stopping.container_ids.iter().rev() {
        match remote_node {
            Some(node_id) => stop_remote_container(state, &project.id, node_id, container_id, false).await,
            None => stop_local_container(state, &project.id, container_id).await,
        }
    }
    match remote_node {
        Some(node_id) => stop_remote_container(state, &project.id, node_id, &proxy_name, true).await,
        None => stop_local_container_by_name(state, &project.id, &proxy_name).await,
    }
}

/// Remove `litebin-` containers whose project no longer exists in the DB.
///
/// NOTE: Any new non-project/helper container MUST either avoid the `litebin-`
/// prefix (e.g. use `l8b-`), carry the `litebin.sidecar` label, or be listed in
/// `STACK_CONTAINERS` below so it is not reaped as an orphan.
async fn reap_orphaned_containers(state: &AppState) -> anyhow::Result<()> {
    const STACK_CONTAINERS: [&str; 6] = [
        "litebin-orchestrator",
        "litebin-dashboard",
        "litebin-caddy",
        "litebin-agent",
        "litebin-agent-caddy",
        "litebin-agent-local",
    ];

    let containers = state.docker.list_litebin_containers().await?;
    if containers.is_empty() {
        return Ok(());
    }
    let project_ids: std::collections::HashSet<String> =
        sqlx::query_scalar("SELECT id FROM projects").fetch_all(&state.db).await?.into_iter().collect();

    for (container_id, name, labels) in containers {
        if STACK_CONTAINERS.contains(&name.as_str()) || labels.contains_key("litebin.sidecar") {
            continue;
        }
        let Some(suffix) = name.strip_prefix("litebin-") else { continue };
        // Single-service: litebin-<project>; compose/proxy: litebin-<project>.<service>
        let owned = project_ids.iter().any(|p| suffix == p.as_str() || suffix.starts_with(&format!("{p}.")));
        if owned {
            continue;
        }
        let _ = state.docker.stop_container(&container_id).await;
        match state.docker.remove_container(&container_id).await {
            Ok(()) => tracing::info!(container = %name, "janitor: reaped orphaned container"),
            Err(e) => tracing::warn!(container = %name, error = %e, "janitor: failed to remove orphaned container"),
        }
    }
    Ok(())
}

async fn stop_local_container(state: &AppState, project_id: &str, container_id: &str) {
    if let Err(e) = state.docker.stop_container(container_id).await {
        match DockerErrorKind::from_anyhow(&e) {
            DockerErrorKind::NotFound => {
                tracing::warn!(project = %project_id, "janitor: container gone, already stopped");
            }
            _ => {
                tracing::error!(project = %project_id, error = %e, "janitor: failed to stop container (orphan — cleaned up on next wake)");
            }
        }
    } else {
        tracing::info!(project = %project_id, "janitor: container stopped (idle)");
    }
}

/// Remove a managed sidecar that is not stored in project_services.
async fn stop_local_container_by_name(state: &AppState, project_id: &str, container_name: &str) {
    let prefix = format!("litebin-{}.", project_id);
    if let Ok(containers) = state.docker.list_containers_by_prefix(&prefix).await {
        for cid in &containers {
            if let Ok(inspect) = state.docker.inspect_container(cid).await
                && inspect.name.as_deref().map(|n| n.trim_start_matches('/')) == Some(container_name)
            {
                let _ = state.docker.stop_container(cid).await;
                let _ = state.docker.remove_container(cid).await;
                tracing::info!(project = %project_id, "janitor: Docker observation proxy removed (idle)");
                return;
            }
        }
    }
}

async fn stop_remote_container(state: &AppState, project_id: &str, node_id: &str, container_id: &str, remove: bool) {
    let agent = match crate::nodes::client::AgentClient::resolve(state, node_id).await {
        Ok(a) => a,
        Err(e) => {
            tracing::error!(project = %project_id, error = %e, "janitor: node client unavailable");
            return;
        }
    };

    let result = if remove {
        agent.remove(&litebin_common::agent_api::RemoveRequest { container_id: container_id.to_string() }).await
    } else {
        agent.stop(&litebin_common::agent_api::StopRequest { container_id: container_id.to_string() }).await
    };

    match result {
        Ok(()) => {
            tracing::info!(project = %project_id, "janitor: remote container stopped (idle)");
        }
        Err(crate::nodes::client::AgentClientError::Status { body, .. }) => {
            tracing::warn!(project = %project_id, error = %litebin_common::error::error_message(&body), "janitor: remote stop returned non-success");
        }
        Err(e) => {
            tracing::error!(project = %project_id, error = %e, "janitor: failed to stop remote container");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A sweep touches containers and routes, which tests do not have; both fail
    /// soft, so the sweep must still settle the rows.
    #[tokio::test]
    async fn a_failed_route_sync_does_not_abort_the_sweep() {
        let (state, db) = crate::tests::helpers::build_test_state(crate::tests::helpers::test_config()).await;
        crate::tests::helpers::insert_idle_project(&db, "sleepy").await;

        let router = state.router.read().await.clone();
        sweep(&state, router.as_ref()).await.unwrap();

        let status: String =
            sqlx::query_scalar("SELECT status FROM projects WHERE id = 'sleepy'").fetch_one(&db).await.unwrap();
        assert_eq!(status, "stopped");
        assert!(state.try_lock_project("sleepy").is_some(), "the sweep releases the project");
    }
}
