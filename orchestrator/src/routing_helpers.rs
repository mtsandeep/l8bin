use std::sync::Arc;
use std::time::Duration;

use dashmap::DashMap;
use sqlx::SqlitePool;
use tokio::sync::RwLock;

use crate::cloudflare_router::CloudflareDnsRouter;
use crate::config::Config;
use litebin_common::caddy::CaddyClient;
use litebin_common::cloudflare::CloudflareClient;
use litebin_common::routing::{MasterProxyRouter, ProjectCustomRoute, ProjectRoute, RoutingProvider};
use litebin_common::types::{Project, ProjectService, ProjectStatus, container_name};

/// Construct the appropriate routing provider based on the given mode.
/// Used both at startup and during hot-swap when settings change.
pub(crate) fn build_routing_provider(
    routing_mode: &litebin_common::types::RoutingMode,
    cf_token: &str,
    cf_zone: &str,
    caddy_admin_url: &str,
    node_clients: Arc<DashMap<String, Arc<reqwest::Client>>>,
    db: SqlitePool,
    config: Arc<Config>,
) -> Arc<dyn RoutingProvider> {
    let caddy_client = CaddyClient::new(caddy_admin_url);
    let secret = crate::rate_limit::proxy_secret();
    match routing_mode {
        litebin_common::types::RoutingMode::CloudflareDns => {
            tracing::info!(zone_id = %cf_zone, "using cloudflare_dns routing mode");
            let cloudflare = CloudflareClient::new(cf_token, cf_zone);
            Arc::new(
                CloudflareDnsRouter::new(cloudflare, caddy_client, node_clients, db, config).with_proxy_secret(secret),
            )
        }
        _ => Arc::new(MasterProxyRouter::new(caddy_client, config.ca_cert_path.clone()).with_proxy_secret(secret)),
    }
}

/// Look up a node's host address and public_ip by node_id.
/// Returns None if the node doesn't exist in the database.
pub(crate) async fn lookup_node_host(
    db: &SqlitePool,
    node_id: &str,
) -> anyhow::Result<Option<(String, Option<String>)>> {
    let row: Option<(String, Option<String>)> =
        sqlx::query_as("SELECT host, public_ip FROM nodes WHERE id = ?").bind(node_id).fetch_optional(db).await?;
    Ok(row)
}

/// Bulk-load custom routes for a set of project IDs. Returns a map of project_id -> Vec<ProjectCustomRoute>.
async fn resolve_custom_routes(
    db: &SqlitePool,
    project_ids: &[String],
) -> anyhow::Result<std::collections::HashMap<String, Vec<ProjectCustomRoute>>> {
    if project_ids.is_empty() {
        return Ok(std::collections::HashMap::new());
    }

    let placeholders = project_ids.iter().map(|_| "?").collect::<Vec<_>>().join(",");
    let query = format!(
        "SELECT id, project_id, route_type, path, subdomain, upstream, priority, created_at FROM project_routes WHERE project_id IN ({}) ORDER BY priority, created_at",
        placeholders
    );

    let mut builder = sqlx::query_as::<_, (String, String, String, Option<String>, Option<String>, String, i64, i64)>(
        sqlx::AssertSqlSafe(query),
    );
    for pid in project_ids {
        builder = builder.bind(pid);
    }

    let rows = builder.fetch_all(db).await?;

    let mut map: std::collections::HashMap<String, Vec<ProjectCustomRoute>> = std::collections::HashMap::new();
    for (id, project_id, route_type, path, subdomain, upstream, priority, _created_at) in rows {
        map.entry(project_id.clone()).or_default().push(ProjectCustomRoute {
            id,
            project_id,
            route_type,
            path,
            subdomain,
            upstream,
            priority,
        });
    }

    Ok(map)
}

/// Resolve the upstream address for each project by looking up its assigned node.
/// Local projects use `host.docker.internal:{port}`, remote projects use `{node_host}:{port}`.
pub async fn resolve_routes(projects: &[Project], db: &SqlitePool, domain: &str) -> anyhow::Result<Vec<ProjectRoute>> {
    // Bulk-load custom routes for all projects
    let project_ids: Vec<String> = projects.iter().map(|p| p.id.clone()).collect();
    let custom_routes_map = resolve_custom_routes(db, &project_ids).await?;

    let mut routes = Vec::with_capacity(projects.len());

    for project in projects {
        if project.is_background {
            continue;
        }
        // Compose deploys don't bind host ports (traffic flows via Docker network),
        // so mapped_port is NULL for them. internal_port is the app's actual listen
        // port and is what the upstream dial address is built from below.
        if project.internal_port.is_none() || project.status != ProjectStatus::Running {
            continue;
        }

        // Look up the public service from project_services to get the correct container name.
        // Single-image projects use service_name="web" which container_name() maps to "litebin-{id}",
        // while compose projects use the actual service name (e.g. "api" → "litebin-{id}.api").
        let public_svc: Option<ProjectService> = sqlx::query_as(
            "SELECT * FROM project_services WHERE project_id = ? AND is_public = 1 AND status = 'running' LIMIT 1",
        )
        .bind(&project.id)
        .fetch_optional(db)
        .await?;

        let (upstream_name, internal_port, container_upstream) = match public_svc {
            Some(svc) => {
                let port = u16::try_from(svc.port.unwrap_or(project.internal_port.unwrap_or(0))).unwrap_or(0);
                let cname = container_name(&project.id, &svc.service_name, None);
                // container_upstream is the direct Docker-network address; set for ALL
                // projects (the container name is deterministic). The master still dials
                // `upstream` (host:443 for remote agents), but the agent's own Caddy uses
                // container_upstream to reach the container locally instead of looping back
                // to its own public :443.
                let cu = format!("{}:{}", cname, port);
                (cname, port as i64, Some(cu))
            }
            None => {
                let port = project.internal_port.unwrap_or(0);
                (format!("litebin-{}", project.id), port, Some(format!("litebin-{}:{}", project.id, port)))
            }
        };

        let (upstream, node_public_ip) = match project.node_id.as_deref() {
            Some(node_id) if node_id != "local" => match lookup_node_host(db, node_id).await? {
                Some((host, public_ip)) => (format!("{}:443", host), public_ip),
                None => {
                    tracing::warn!(
                        project_id = %project.id,
                        node_id = %node_id,
                        "node not found in DB, skipping route"
                    );
                    continue;
                }
            },
            _ => {
                let local_ip: Option<String> = sqlx::query_scalar("SELECT public_ip FROM nodes WHERE id = 'local'")
                    .fetch_optional(db)
                    .await?
                    .flatten();
                (format!("{}:{}", upstream_name, internal_port), local_ip)
            }
        };

        let custom_routes = custom_routes_map.get(&project.id).cloned().unwrap_or_default();

        routes.push(ProjectRoute {
            project_id: project.id.clone(),
            subdomain_host: format!("{}.{}", project.id, domain),
            upstream,
            custom_domain: project.custom_domain.clone(),
            node_id: project.node_id.clone(),
            node_public_ip,
            host_rewrite: None,
            upstream_tls: project.node_id.as_deref() != Some("local") && project.node_id.is_some(),
            container_upstream,
            gatekeeper: false,
            custom_routes,
        });
    }

    Ok(routes)
}

/// Resolve routes for sleeping projects that have custom domains.
/// These routes point to the orchestrator waker so that visiting a custom domain
/// of a sleeping app triggers the wake (same as the `*.{domain}` catch-all does for subdomains).
async fn resolve_sleeping_custom_domain_routes(
    db: &SqlitePool,
    domain: &str,
    orchestrator_upstream: &str,
) -> anyhow::Result<Vec<ProjectRoute>> {
    let sleeping = sqlx::query_as::<_, Project>(
        "SELECT * FROM projects WHERE is_background = 0 AND status IN ('stopped', 'stopping') AND custom_domain IS NOT NULL AND custom_domain != ''",
    )
    .fetch_all(db)
    .await?;

    let mut routes = Vec::with_capacity(sleeping.len());
    for project in &sleeping {
        let node_public_ip = match project.node_id.as_deref() {
            Some(node_id) if node_id != "local" => {
                let row: Option<(Option<String>,)> =
                    sqlx::query_as("SELECT public_ip FROM nodes WHERE id = ?").bind(node_id).fetch_optional(db).await?;
                row.and_then(|(ip,)| ip)
            }
            _ => None,
        };

        routes.push(ProjectRoute {
            project_id: project.id.clone(),
            subdomain_host: format!("{}.{}", project.id, domain),
            upstream: orchestrator_upstream.to_string(),
            custom_domain: project.custom_domain.clone(),
            node_id: project.node_id.clone(),
            node_public_ip,
            host_rewrite: Some(format!("{}.{}", project.id, domain)),
            upstream_tls: false,      // sleeping routes proxy to local orchestrator
            container_upstream: None, // sleeping projects have no running container
            gatekeeper: false,
            custom_routes: vec![], // sleeping projects don't need custom routes
        });
    }

    Ok(routes)
}

/// Resolve all routes: running projects + sleeping custom domain routes.
/// This is the single entry point that every call site should use.
///
/// All or nothing: a sync replaces Caddy's whole config, so a partial list would
/// take the missing projects offline. On error, keep the config Caddy has.
pub async fn resolve_all_routes(
    db: &SqlitePool,
    domain: &str,
    orchestrator_upstream: &str,
) -> anyhow::Result<Vec<ProjectRoute>> {
    let mut routes = resolve_routes_for_domain(db, domain, orchestrator_upstream).await?;
    // The retained previous domain serves the same projects during its grace window.
    if let Some(prev) = crate::platform::previous_domain(db).await?
        && prev != domain
    {
        routes.extend(resolve_routes_for_domain(db, &prev, orchestrator_upstream).await?);
    }
    Ok(routes)
}

pub(crate) async fn resolve_routes_for_domain(
    db: &SqlitePool,
    domain: &str,
    orchestrator_upstream: &str,
) -> anyhow::Result<Vec<ProjectRoute>> {
    // All running projects (single and multi-service) get direct container routes.
    // Caddy's handle_response catches 502/503/504 and falls back to the orchestrator
    // for auto-wake when the container is down.
    let all_running =
        sqlx::query_as::<_, Project>("SELECT * FROM projects WHERE status = 'running'").fetch_all(db).await?;

    let mut routes = resolve_routes(&all_running, db, domain).await?;

    // Demo mode: the parent's host is the gatekeeper's surface and instance
    // hosts must not be reachable container-direct (they'd bypass session
    // capacity) — both route through the orchestrator on the master. The
    // container upstream stays: it is how the orchestrator itself reaches an
    // instance once the gatekeeper lets a request through.
    {
        let mut demo_ids: std::collections::HashSet<String> =
            sqlx::query_scalar("SELECT project_id FROM demo_config").fetch_all(db).await?.into_iter().collect();
        demo_ids.extend(
            sqlx::query_scalar::<_, String>("SELECT id FROM projects WHERE demo_parent_id IS NOT NULL")
                .fetch_all(db)
                .await?,
        );
        for route in routes.iter_mut() {
            if demo_ids.contains(&route.project_id) {
                route.upstream = orchestrator_upstream.to_string();
                route.upstream_tls = false;
                route.host_rewrite = None;
                route.gatekeeper = true;
            }
        }
    }

    let background_projects =
        sqlx::query_as::<_, Project>("SELECT * FROM projects WHERE is_background = 1").fetch_all(db).await?;
    for project in background_projects {
        routes.push(ProjectRoute {
            project_id: project.id.clone(),
            subdomain_host: format!("{}.{}", project.id, domain),
            upstream: orchestrator_upstream.to_string(),
            custom_domain: None,
            node_id: Some("local".to_string()),
            node_public_ip: None,
            host_rewrite: None,
            upstream_tls: false,
            container_upstream: None,
            gatekeeper: false,
            custom_routes: vec![],
        });
    }

    // Degraded projects (some services stopped) — route to orchestrator so waker can recover
    let degraded =
        sqlx::query_as::<_, Project>("SELECT * FROM projects WHERE status = 'degraded'").fetch_all(db).await?;

    for project in &degraded {
        if project.is_background {
            continue;
        }
        let is_local = project.node_id.as_deref().map(|n| n == "local").unwrap_or(true);
        let (upstream, node_public_ip) = if is_local {
            let local_ip: Option<String> = sqlx::query_scalar("SELECT public_ip FROM nodes WHERE id = 'local'")
                .fetch_optional(db)
                .await?
                .flatten();
            (orchestrator_upstream.to_string(), local_ip)
        } else {
            let node_id = project.node_id.as_deref().unwrap_or("local");
            match lookup_node_host(db, node_id).await? {
                Some((host, public_ip)) => (format!("{}:443", host), public_ip),
                None => {
                    tracing::warn!(project_id = %project.id, node_id = %node_id, "node not found, skipping degraded route");
                    continue;
                }
            }
        };

        routes.push(ProjectRoute {
            project_id: project.id.clone(),
            subdomain_host: format!("{}.{}", project.id, domain),
            upstream,
            custom_domain: project.custom_domain.clone(),
            node_id: project.node_id.clone(),
            node_public_ip,
            host_rewrite: if is_local { None } else { Some(format!("{}.{}", project.id, domain)) },
            upstream_tls: !is_local && project.node_id.is_some(),
            container_upstream: None,
            gatekeeper: false,
            custom_routes: vec![],
        });
    }

    routes.extend(resolve_sleeping_custom_domain_routes(db, domain, orchestrator_upstream).await?);

    Ok(routes)
}

/// Background task that debounces route sync signals.
/// Receives signals via the channel, waits 500ms after the first signal
/// to batch any rapid-fire completions, then performs a single sync.
pub async fn run_route_sync(
    mut rx: tokio::sync::mpsc::UnboundedReceiver<()>,
    db: SqlitePool,
    router: Arc<RwLock<Arc<dyn RoutingProvider>>>,
    config: Arc<Config>,
    platform: crate::platform::PlatformHandle,
    mut shutdown_rx: tokio::sync::watch::Receiver<bool>,
) {
    loop {
        tokio::select! {
            _ = shutdown_rx.changed() => {
                tracing::info!("route sync shutting down");
                break;
            }
            result = rx.recv() => {
                if result.is_none() {
                    break;
                }
            }
        }

        // Debounce: wait for more signals to accumulate (with shutdown check)
        tokio::select! {
            _ = shutdown_rx.changed() => {
                tracing::info!("route sync shutting down");
                break;
            }
            _ = tokio::time::sleep(Duration::from_millis(500)) => {}
        }
        while rx.try_recv().is_ok() {}

        // Perform a single route sync for the entire batch
        let snap = platform.snapshot();
        let orchestrator_upstream = format!("litebin-orchestrator:{}", config.port);
        let routes = match resolve_all_routes(&db, &snap.domain, &orchestrator_upstream).await {
            Ok(r) => r,
            Err(e) => {
                tracing::error!(error = %e, "route sync: failed to resolve routes");
                continue;
            }
        };

        let r = router.read().await.clone();
        let previous = match crate::platform::previous_domain(&db).await {
            Ok(previous) => previous.filter(|p| p != &snap.domain),
            Err(e) => {
                tracing::error!(error = %e, "route sync: failed to read the previous domain");
                continue;
            }
        };
        if let Err(e) = r
            .sync_routes(
                &routes,
                &snap.domain,
                previous.as_deref(),
                &orchestrator_upstream,
                &snap.dashboard_subdomain,
                &snap.poke_subdomain,
                true,
            )
            .await
        {
            tracing::error!(error = %e, "route sync: failed to push routes");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Demo hosts lead to the orchestrator (the gatekeeper) from the master and
    /// keep the container address their node dials once it forwards; every other
    /// project keeps its plain node route.
    #[tokio::test]
    async fn demo_routes_go_through_the_gatekeeper_and_keep_the_container_upstream() {
        let db = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
        sqlx::migrate!("src/db/migrations").run(&db).await.unwrap();
        let now = chrono::Utc::now().timestamp();
        sqlx::query(
            "INSERT INTO users (id, username, password_hash, created_at, updated_at) VALUES ('u1', 'u1', 'x', ?, ?)",
        )
        .bind(now)
        .bind(now)
        .execute(&db)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO nodes (id, name, host, public_ip, created_at, updated_at) VALUES ('node-1', 'node-1', '10.0.0.1', '203.0.113.10', ?, ?)",
        )
        .bind(now)
        .bind(now)
        .execute(&db)
        .await
        .unwrap();
        for (id, demo_parent_id) in [("myapp", None), ("myapp-edit-1a2b", Some("myapp")), ("plain", None)] {
            sqlx::query(
                "INSERT INTO projects (id, user_id, name, status, node_id, demo_parent_id, internal_port, deploy_type, is_background,              auto_stop_enabled, auto_stop_timeout_mins, auto_start_enabled, allow_raw_ports,              allow_docker_access, created_at, updated_at)              VALUES (?, 'u1', ?, 'running', 'node-1', ?, 80, 'compose', 0, 1, 15, 0, 0, 0, ?, ?)",
            )
            .bind(id)
            .bind(id)
            .bind(demo_parent_id)
            .bind(now)
            .bind(now)
            .execute(&db)
            .await
            .unwrap();
        }
        sqlx::query("INSERT INTO demo_config (project_id, updated_at) VALUES ('myapp', ?)")
            .bind(now)
            .execute(&db)
            .await
            .unwrap();

        let routes = resolve_routes_for_domain(&db, "example.com", "litebin-orchestrator:5080").await.unwrap();
        let route =
            |id: &str| routes.iter().find(|route| route.project_id == id).unwrap_or_else(|| panic!("{id} is routed"));

        for id in ["myapp", "myapp-edit-1a2b"] {
            let demo = route(id);
            assert!(demo.gatekeeper, "{id}");
            assert_eq!(demo.upstream, "litebin-orchestrator:5080", "{id}");
            assert!(!demo.upstream_tls, "{id}");
            let container = format!("litebin-{id}:80");
            assert_eq!(demo.container_upstream.as_deref(), Some(container.as_str()), "{id}");
        }

        let plain = route("plain");
        assert!(!plain.gatekeeper);
        assert_eq!(plain.upstream, "10.0.0.1:443");
        assert!(plain.upstream_tls);
    }
}
