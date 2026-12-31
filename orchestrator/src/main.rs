#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used, clippy::cast_possible_truncation))]

mod activity;
mod app;
mod auth;
mod backup;
mod capabilities;
mod cli;
mod cloudflare_router;
mod config;
mod copy_engine;
use utoipa::OpenApi;
mod db;
mod demo;
mod dns_ledger;
mod dns_sidecar;
mod github;
mod https;
mod nodes;
mod openapi;
mod platform;
mod rate_limit;
mod routes;
mod routing_helpers;
mod setup_code;
mod sleep;
mod status;
mod validation;

#[cfg(test)]
mod tests;

// jemalloc decays and unmaps freed pages, so RSS tracks live usage instead of
// the historical peak (glibc retains freed chunks in per-thread arenas).
#[cfg(not(target_env = "msvc"))]
#[global_allocator]
static GLOBAL_ALLOC: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

use std::sync::Arc;

use dashmap::DashMap;
use sqlx::SqlitePool;
use tokio::sync::{RwLock, Semaphore};

use config::Config;
use litebin_common::docker::DockerManager;
use litebin_common::routing::RoutingProvider;

#[derive(Clone)]
pub struct AppState {
    pub config: Arc<Config>,
    /// Live platform hostname settings (DB-backed; prefer over config.domain/subdomains).
    pub platform: platform::PlatformHandle,
    pub db: SqlitePool,
    pub docker: Arc<DockerManager>,
    pub router: Arc<RwLock<Arc<dyn RoutingProvider>>>,
    pub node_clients: Arc<DashMap<String, Arc<reqwest::Client>>>,
    /// Guards background local volume `du` refresh so at most one runs at a time.
    pub local_du_refreshing: Arc<std::sync::atomic::AtomicBool>,
    pub project_locks: Arc<DashMap<String, Arc<Semaphore>>>,
    pub wake_failures: Arc<DashMap<String, std::time::Instant>>,
    /// Single-flight wake completion guards — concurrent requests await these
    /// instead of polling the waker.
    pub wake_guards: Arc<DashMap<String, Arc<litebin_common::wake_wait::WakeGuard>>>,
    // Debounced route sync channel — send a signal to trigger a batched route sync
    pub route_sync_tx: tokio::sync::mpsc::UnboundedSender<()>,
    // Reverse proxy client for multi-service projects (always routed through orchestrator)
    pub proxy_client: reqwest::Client,
    // Per-project throttle for multi-service health checks (5s cooldown)
    pub multi_svc_health_check: Arc<DashMap<String, std::time::Instant>>,
    /// Waker wrong-port signal (id -> (routed port, container's declared ports)); dashboard hint.
    pub port_mismatches: Arc<DashMap<String, (u16, Vec<u16>)>>,
    // In-memory deploy log buffers (project_id -> log lines)
    pub deploy_logs: Arc<DashMap<String, std::sync::Mutex<Vec<String>>>>,
    /// Certificate status per host.
    pub https_checks: https::HttpsChecks,
    /// In-flight platform domain change jobs (job_id -> job).
    pub domain_jobs: Arc<DashMap<String, platform::DomainJob>>,
    /// Export bundle jobs (job_id -> job); artifacts live in the exports folder.
    pub export_jobs: Arc<DashMap<String, routes::exports::ExportJob>>,
    /// Chunked upload store + staging for local-node and relay uploads.
    pub upload_store: Arc<litebin_common::upload::UploadStore>,
    /// Disk-usage samples with timestamps (du is too heavy for every stats poll).
    pub usage_cache: Arc<DashMap<String, routes::stats::UsageEntry>>,
    /// Live s3/r2 destination health (probe- and sidecar-error-driven).
    pub destination_health: Arc<std::sync::RwLock<Option<backup::DestinationHealth>>>,
    /// Live split-horizon DNS state (Dashboard status) + toggle wake-up.
    pub split_dns_status: Arc<std::sync::RwLock<dns_sidecar::SplitDnsStatus>>,
    pub split_dns_notify: Arc<tokio::sync::Notify>,
    /// Coalesces concurrent /projects/stats computations.
    pub stats_lock: Arc<tokio::sync::Mutex<()>>,
    /// Last computed stats response (served while fresh).
    pub stats_cache: Arc<std::sync::RwLock<Option<(std::time::Instant, routes::stats::BatchStatsResponse)>>>,
    /// Coalesces concurrent /system/stats computations.
    pub system_stats_lock: Arc<tokio::sync::Mutex<()>>,
    /// Last computed system stats response (served while fresh).
    pub system_stats_cache: Arc<std::sync::RwLock<Option<(std::time::Instant, routes::health::SystemStatsResponse)>>>,
    /// Stack container disk samples (container name -> (sampled_at, size_root_fs)).
    pub system_disk_cache: Arc<DashMap<String, (std::time::Instant, u64)>>,
}

impl AppState {
    fn project_lock(&self, project_id: &str) -> Arc<Semaphore> {
        self.project_locks.entry(project_id.to_string()).or_insert_with(|| Arc::new(Semaphore::new(1))).clone()
    }

    /// Wait for exclusive use of a project's containers. The permit is owned: work
    /// that continues in a spawned task must take the permit with it, or the lock
    /// is gone when the handler returns.
    pub async fn lock_project(
        &self,
        project_id: &str,
    ) -> Result<tokio::sync::OwnedSemaphorePermit, litebin_common::error::ApiError> {
        self.project_lock(project_id)
            .acquire_owned()
            .await
            .map_err(|_| litebin_common::error::ApiError::internal("project lock closed"))
    }

    /// [`Self::lock_project`] without waiting: `None` while another operation holds the project.
    pub fn try_lock_project(&self, project_id: &str) -> Option<tokio::sync::OwnedSemaphorePermit> {
        self.project_lock(project_id).try_acquire_owned().ok()
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // Install rustls crypto provider (required before any TLS operations)
    litebin_common::tls::crypto_provider()
        .install_default()
        .map_err(|e| anyhow::anyhow!("failed to install rustls crypto provider: {e:?}"))?;

    // Load .env if present
    dotenvy::dotenv().ok();

    // --dump-openapi: print OpenAPI spec to stdout and exit (for docs generation)
    #[allow(clippy::unwrap_used)] // serializing the static, JSON-safe spec cannot fail
    if std::env::args().any(|a| a == "--dump-openapi") {
        println!("{}", serde_json::to_string_pretty(&openapi::ApiDoc::openapi()).unwrap());
        return Ok(());
    }

    // Subcommand dispatch (runs entirely offline, no HTTP server is started).
    // This is unreachable from the network: no route is registered, no socket
    // is opened. The only way to reach this branch is via the process argv.
    let first_arg = std::env::args().nth(1);
    match first_arg.as_deref() {
        Some("reset-password") => return cli::reset_password().await,
        Some("create-admin") => return cli::create_admin().await,
        Some("setup-code") => return cli::setup_code().await,
        Some("set-domain") => {
            let domain = std::env::args().nth(2);
            match domain {
                Some(d) => return cli::set_domain(&d).await,
                None => {
                    eprintln!("usage: litebin-orchestrator set-domain <domain>");
                    std::process::exit(2);
                }
            }
        }
        Some("set-dashboard-subdomain") => {
            let label = std::env::args().nth(2);
            match label {
                Some(l) => return cli::set_dashboard_subdomain(&l).await,
                None => {
                    eprintln!("usage: litebin-orchestrator set-dashboard-subdomain <label>");
                    std::process::exit(2);
                }
            }
        }
        // Long-running: the split-horizon DNS sidecar (its own tracing init).
        Some("dns") => return litebin_common::dns_server::run().await,
        Some(other) if !other.starts_with('-') => {
            eprintln!("unknown subcommand: {other}");
            eprintln!(
                "available subcommands: reset-password, create-admin, setup-code, set-domain, set-dashboard-subdomain, dns"
            );
            eprintln!("run with no arguments to start the orchestrator server");
            std::process::exit(2);
        }
        _ => {}
    }

    // Init tracing
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "litebin_orchestrator=info,litebin_common=info,tower_http=info".into()),
        )
        .init();

    // Load config
    let mut config = Config::from_env()?;
    tracing::info!(port = %config.port, domain = %config.domain, "loading config");

    // Auto-detect public IP if not set
    if config.public_ip.is_empty() {
        match litebin_common::net::detect_public_ip().await {
            Some(ip) => {
                tracing::info!(public_ip = %ip, "auto-detected public IP");
                config.public_ip = ip;
            }
            None => {
                tracing::warn!("could not auto-detect public IP; set PUBLIC_IP env var manually if needed");
            }
        }
    }

    // Apply a pending backup restore (from POST /backup/restore) before opening the DB
    let mut restored_this_boot = false;
    if let Some(data_dir) = backup::resolve_data_dir(&config.database_url) {
        restored_this_boot = backup::apply_pending_restore(&data_dir);
    }

    // Init database
    let db = db::init_pool(&config.database_url).await?;

    // Self-heal litestream's stale-index-page restore bug (upstream #1164): rebuild
    // indexes and verify after any restore swap.
    if restored_this_boot {
        if let Err(e) = sqlx::query("REINDEX").execute(&db).await {
            tracing::error!(error = %e, "post-restore REINDEX failed");
        } else {
            match sqlx::query_scalar::<_, String>("PRAGMA quick_check").fetch_all(&db).await {
                Ok(rows) if rows.iter().all(|r| r == "ok") => {
                    tracing::info!("post-restore REINDEX applied, quick_check ok")
                }
                Ok(rows) => tracing::error!(results = ?rows, "post-restore quick_check failed"),
                Err(e) => tracing::warn!(error = %e, "post-restore quick_check could not run"),
            }
        }
    }

    litebin_common::caddy::warn_if_admin_exposed(&config.caddy_admin_url);

    // Ensure projects directory exists
    std::fs::create_dir_all("projects")?;

    // Seed global settings if not already set.
    // Default to 1 GB / 1 vCPU, or 256 MB / 0.5 vCPU on low-RAM (< 1 GB) hosts.
    let total_mem_mb = {
        let mut sys = sysinfo::System::new();
        sys.refresh_memory();
        sys.total_memory() / (1024 * 1024)
    };
    let (seed_mem_mb, seed_cpu_limit): (i64, f64) =
        if total_mem_mb > 0 && total_mem_mb < 1024 { (256, 0.5) } else { (1024, 1.0) };
    sqlx::query(
        "INSERT OR IGNORE INTO settings (key, value) VALUES ('default_memory_limit_mb', ?), ('default_cpu_limit', ?), ('routing_mode', ?), ('cloudflare_api_token', ?), ('cloudflare_zone_id', ?), ('dashboard_subdomain', ?), ('poke_subdomain', ?)"
    )
    .bind(seed_mem_mb.to_string())
    .bind(seed_cpu_limit.to_string())
    .bind(&config.routing_mode)
    .bind(&config.cloudflare_api_token)
    .bind(&config.cloudflare_zone_id)
    .bind(&config.dashboard_subdomain)
    .bind(&config.poke_subdomain)
    .execute(&db)
    .await?;

    // A server with no admin can only be claimed with a setup code.
    if let Some(notice) = setup_code::startup_notice(&db).await? {
        tracing::info!("{notice}");
    }

    // Platform hostname settings: seed from env once, then prefer DB
    let platform = platform::load_platform_settings(&db, &config).await?;

    // Prefer routing_mode + CF credentials from DB over env after seed
    let db_routing_mode: String = sqlx::query_scalar("SELECT value FROM settings WHERE key = 'routing_mode'")
        .fetch_optional(&db)
        .await?
        .unwrap_or_else(|| config.routing_mode.to_string());
    let routing_mode: litebin_common::types::RoutingMode = match db_routing_mode.as_str() {
        "cloudflare_dns" => litebin_common::types::RoutingMode::CloudflareDns,
        _ => litebin_common::types::RoutingMode::MasterProxy,
    };
    let cf_token: String = sqlx::query_scalar("SELECT value FROM settings WHERE key = 'cloudflare_api_token'")
        .fetch_optional(&db)
        .await?
        .unwrap_or_else(|| config.cloudflare_api_token.clone());
    let cf_zone: String = sqlx::query_scalar("SELECT value FROM settings WHERE key = 'cloudflare_zone_id'")
        .fetch_optional(&db)
        .await?
        .unwrap_or_else(|| config.cloudflare_zone_id.clone());

    // Read actual global defaults from DB (user may have changed them after initial seed)
    let default_mem_mb: i64 = sqlx::query_scalar("SELECT value FROM settings WHERE key = 'default_memory_limit_mb'")
        .fetch_one(&db)
        .await
        .ok()
        .and_then(|v: String| v.parse().ok())
        .unwrap_or(seed_mem_mb);
    let default_cpu_limit: f64 = sqlx::query_scalar("SELECT value FROM settings WHERE key = 'default_cpu_limit'")
        .fetch_one(&db)
        .await
        .ok()
        .and_then(|v: String| v.parse().ok())
        .unwrap_or(seed_cpu_limit);
    tracing::info!(memory_mb = default_mem_mb, cpu = default_cpu_limit, "global defaults loaded");

    // Auto-register local node
    let now = chrono::Utc::now().timestamp();
    sqlx::query(
        "INSERT OR IGNORE INTO nodes (id, name, host, public_ip, agent_port, status, fail_count, created_at, updated_at)
         VALUES ('local', 'Local', 'localhost', ?, 0, 'online', 0, ?, ?)",
    )
    .bind(&config.public_ip)
    .bind(now)
    .bind(now)
    .execute(&db)
    .await?;
    tracing::info!(public_ip = %config.public_ip, "local node registered");

    // Init Docker manager with global defaults
    let mut docker =
        DockerManager::new(config.docker_network.clone(), default_mem_mb * 1024 * 1024, default_cpu_limit)?;
    docker.detect_host_projects_dir().await;
    // Clear helpers/stages left by a predecessor killed mid-transfer/backup.
    docker.reap_leaked_transfer_helpers().await;
    litebin_common::docker::cleanup_stale_backup_stages();
    // Same-host reachability: alias host.docker.internal + every platform host
    // to the host gateway inside created project containers (NAT hairpin fix).
    docker.set_host_aliases(platform::host_alias_list(&platform.snapshot()));

    // Registry credentials for local pulls (kept fresh by the /registries endpoints)
    if let Err(e) = routes::registries::refresh_registry_state(&db, &docker).await {
        tracing::warn!(error = %e, "failed to load registry state");
    }

    // Refresh litestream.yml and re-ensure the backup sidecar when enabled
    backup::reconcile(&db, &config, &docker).await;

    // Initialize node client pool and load existing online nodes
    let node_clients: Arc<DashMap<String, Arc<reqwest::Client>>> = Arc::new(DashMap::new());

    let online_nodes =
        sqlx::query_as::<_, db::models::Node>("SELECT * FROM nodes WHERE status = 'online' AND id != 'local'")
            .fetch_all(&db)
            .await?;

    for node in online_nodes {
        match nodes::client::build_node_client(&config.ca_cert_path, &config.client_cert_path, &config.client_key_path)
        {
            Ok(client) => {
                node_clients.insert(node.id.clone(), Arc::new(client));
                tracing::info!(node_id = %node.id, "loaded node into client pool");
            }
            Err(e) => {
                tracing::warn!(node_id = %node.id, error = %e, "failed to build client for node");
            }
        }
    }

    let project_locks: Arc<DashMap<String, Arc<Semaphore>>> = Arc::new(DashMap::new());
    let wake_failures: Arc<DashMap<String, std::time::Instant>> = Arc::new(DashMap::new());
    // Verify Docker connectivity
    docker.ping().await?;
    tracing::info!("docker connection verified");
    let removed_unsafe = docker.cleanup_unsafe_docker_socket_containers().await?;
    if removed_unsafe > 0 {
        tracing::warn!(count = removed_unsafe, "removed unsafe legacy Docker socket containers");
    }

    // Connect orchestrator to all existing project networks so it can proxy to containers
    let orchestrator_id =
        std::env::var("ORCHESTRATOR_CONTAINER_NAME").unwrap_or_else(|_| "litebin-orchestrator".into());
    docker.connect_to_project_networks(&orchestrator_id).await;

    // Seed local node with real system memory, cpu, and disk
    let mut sys = sysinfo::System::new_all();
    sys.refresh_all();
    let local_memory = sys.total_memory() as i64;
    let local_available = sys.available_memory() as i64;
    let local_cpu = sys.cpus().len() as f64;
    let (local_disk_free, local_disk_total) = litebin_common::sys::disk_space();
    let local_disk_free = local_disk_free as i64;
    let local_disk_total = local_disk_total as i64;
    let now_mem = chrono::Utc::now().timestamp();
    sqlx::query(
        "UPDATE nodes SET total_memory = ?, total_cpu = ?, available_memory = ?, disk_free = ?, disk_total = ?, public_ip = ?, architecture = ?, version = ?, last_seen_at = ?, updated_at = ? WHERE id = 'local'",
    )
    .bind(local_memory)
    .bind(local_cpu)
    .bind(local_available)
    .bind(local_disk_free)
    .bind(local_disk_total)
    .bind(&config.public_ip)
    .bind(std::env::consts::ARCH)
    .bind(env!("CARGO_PKG_VERSION"))
    .bind(now_mem)
    .bind(now_mem)
    .execute(&db)
    .await?;
    tracing::info!(
        memory_bytes = local_memory,
        available_bytes = local_available,
        disk_free_bytes = local_disk_free,
        disk_total_bytes = local_disk_total,
        "local node stats seeded"
    );

    // Ensure the app network exists
    docker.ensure_network().await?;

    // Load or persist the Caddy proxy secret so restarts keep Caddy working.
    rate_limit::init_proxy_secret(&db).await?;

    // Init routing provider (routing_mode + CF from DB)
    let router = Arc::new(RwLock::new(routing_helpers::build_routing_provider(
        &routing_mode,
        &cf_token,
        &cf_zone,
        &config.caddy_admin_url,
        node_clients.clone(),
        db.clone(),
        Arc::new(config.clone()),
    )));

    // Init debounced route sync channel
    let (route_sync_tx, route_sync_rx) = tokio::sync::mpsc::unbounded_channel();

    let state = AppState {
        config: Arc::new(config.clone()),
        platform: platform.clone(),
        db: db.clone(),
        docker: Arc::new(docker),
        router: router.clone(),
        node_clients,
        local_du_refreshing: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        project_locks,
        wake_failures,
        wake_guards: Arc::new(DashMap::new()),
        route_sync_tx,
        // Never follow redirects: this client proxies visitor traffic, where a
        // 3xx (e.g. an app's `/ → /admin` setup redirect) must reach the
        // browser verbatim — following it internally serves the wrong page at
        // the wrong URL and breaks SPA routing.
        proxy_client: litebin_common::net::client_builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap_or_default(),
        multi_svc_health_check: Arc::new(DashMap::new()),
        port_mismatches: Arc::new(DashMap::new()),
        deploy_logs: Arc::new(DashMap::new()),
        https_checks: Arc::new(DashMap::new()),
        domain_jobs: Arc::new(DashMap::new()),
        export_jobs: Arc::new(DashMap::new()),
        upload_store: Arc::new(litebin_common::upload::UploadStore::new(
            "data/uploads",
            litebin_common::upload::DEFAULT_CHUNK_SIZE,
        )?),
        usage_cache: Arc::new(DashMap::new()),
        destination_health: Arc::new(std::sync::RwLock::new(None)),
        split_dns_status: Arc::new(std::sync::RwLock::new(dns_sidecar::SplitDnsStatus {
            enabled: false,
            healthy: false,
            bind_ip: String::new(),
            zone_sha256: None,
            error: None,
        })),
        split_dns_notify: Arc::new(tokio::sync::Notify::new()),
        stats_lock: Arc::new(tokio::sync::Mutex::new(())),
        stats_cache: Arc::new(std::sync::RwLock::new(None)),
        system_stats_lock: Arc::new(tokio::sync::Mutex::new(())),
        system_stats_cache: Arc::new(std::sync::RwLock::new(None)),
        system_disk_cache: Arc::new(DashMap::new()),
    };

    backup::spawn_daily_snapshots(state.db.clone(), state.config.clone(), state.docker.clone());
    backup::spawn_destination_probes(
        state.db.clone(),
        state.config.clone(),
        state.docker.clone(),
        state.destination_health.clone(),
    );
    routes::stats::spawn_stats_warmup(state.clone());

    // Export/import folders + copy-engine spool dir (host-bind mounted in prod).
    for dir in [copy_engine::exports_dir(), copy_engine::imports_dir(), copy_engine::spool_dir(&state)] {
        if let Err(e) = std::fs::create_dir_all(&dir) {
            tracing::warn!(dir = %dir.display(), error = %e, "failed to create transfer dir");
        }
    }
    if let Ok(entries) = std::fs::read_dir(copy_engine::spool_dir(&state)) {
        for entry in entries.flatten() {
            if !entry.file_name().to_string_lossy().starts_with("backup-images-") {
                continue;
            }
            let path = entry.path();
            let result = if entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                std::fs::remove_dir_all(&path)
            } else {
                std::fs::remove_file(&path)
            };
            if let Err(e) = result {
                tracing::warn!(path = %path.display(), error = %e, "failed to remove stale backup image spool");
            }
        }
    }

    // Export jobs are in-memory; a restart mid-export would leave the project
    // 'exporting' forever — settle it to stopped so it can be started again.
    match sqlx::query("UPDATE projects SET status = 'stopped' WHERE status = 'exporting'").execute(&state.db).await {
        Ok(r) if r.rows_affected() > 0 => {
            tracing::warn!(count = r.rows_affected(), "settled stale 'exporting' projects to stopped")
        }
        Ok(_) => {}
        Err(e) => tracing::warn!(error = %e, "failed to settle stale 'exporting' projects"),
    }

    // Periodic GC of expired upload sessions + orphaned staging dirs.
    {
        let gc_store = state.upload_store.clone();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(std::time::Duration::from_secs(300));
            interval.tick().await; // skip the immediate first tick
            loop {
                interval.tick().await;
                gc_store.gc().await;
            }
        });
    }

    // Split-horizon DNS (docs/topics/domains.md): Dashboard-
    // toggled via the `split_dns_enabled` setting. The reconcile task
    // ensures/removes the litebin-dns sidecar, pushes zones, and health-gates
    // per-container DNS injection; it no-ops while disabled.
    {
        let reconcile_state = std::sync::Arc::new(state.clone());
        tokio::spawn(dns_sidecar::run_sidecar_reconcile(reconcile_state));
    }

    // Route sync runs in the background — a dead node must never block the bind;
    // Caddy keeps its last config until the push lands.
    {
        let db = db.clone();
        let router = router.clone();
        let config = config.clone();
        let platform = platform.clone();
        tokio::spawn(async move {
            let platform_snap = platform.snapshot();
            let orchestrator_upstream = format!("litebin-orchestrator:{}", config.port);
            for attempt in 1..=5 {
                let r = router.read().await.clone();
                let synced = async {
                    let routes =
                        routing_helpers::resolve_all_routes(&db, &platform_snap.domain, &orchestrator_upstream).await?;
                    r.sync_routes(
                        &routes,
                        &platform_snap.domain,
                        crate::platform::previous_domain(&db).await?.as_deref(),
                        &orchestrator_upstream,
                        &platform_snap.dashboard_subdomain,
                        &platform_snap.poke_subdomain,
                        true,
                    )
                    .await
                }
                .await;
                match synced {
                    Ok(_) => {
                        tracing::info!("startup route sync complete");
                        break;
                    }
                    Err(e) => {
                        if attempt == 5 {
                            tracing::warn!(error = %e, "failed to sync routes after 5 attempts");
                        } else {
                            tracing::info!(attempt, error = %e, "startup route sync failed, retrying in 2s...");
                            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                        }
                    }
                }
            }
        });
    }

    // Stack updates recreate caddy without its project-network memberships;
    // reattach (the orchestrator reconnects itself earlier at boot).
    let caddy_id = std::env::var("CADDY_CONTAINER_NAME").unwrap_or_else(|_| "litebin-caddy".into());
    state.docker.connect_to_project_networks(&caddy_id).await;

    // Create shutdown signal channel
    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);

    // Spawn signal handler: sends shutdown signal on Ctrl+C or SIGTERM
    {
        let signal_tx = shutdown_tx.clone();
        tokio::spawn(async move {
            litebin_common::sys::wait_for_shutdown_signal().await;
            tracing::info!("shutdown signal received, draining connections...");
            let _ = signal_tx.send(true);
        });
    }

    // Spawn janitor background task
    tokio::spawn(sleep::janitor::run_janitor(state.clone(), shutdown_rx.clone()));

    // Spawn demo lifecycle loop (scheduled resets, session TTL teardown)
    demo::janitor::spawn(state.clone());

    // Spawn heartbeat background task
    tokio::spawn(nodes::heartbeat::run_heartbeat(state.clone(), shutdown_rx.clone()));

    // Spawn activity tracker (updates last_active_at based on real traffic)
    tokio::spawn(activity::run_activity_tracker(state.clone(), shutdown_rx.clone()));

    // Spawn debounced route sync background task
    tokio::spawn(routing_helpers::run_route_sync(
        route_sync_rx,
        state.db.clone(),
        state.router.clone(),
        state.config.clone(),
        state.platform.clone(),
        shutdown_rx.clone(),
    ));

    // Spawn periodic status reconciliation background task
    tokio::spawn(status::run_periodic_sync(state.clone(), shutdown_rx.clone()));

    // Run startup reconciliation pass
    nodes::reconciliation::run_reconciliation(state.clone(), None).await;

    let app = app::build_app(state);

    // Bracket a bare IPv6 literal so `{host}:{port}` parses as a SocketAddr.
    let bind_host = if config.host.contains(':') && !config.host.starts_with('[') {
        format!("[{}]", config.host)
    } else {
        config.host.clone()
    };
    // The default [::] falls back to 0.0.0.0 on kernels without IPv6.
    let addr = if bind_host == "[::]" {
        litebin_common::net::wildcard_addr(config.port).to_string()
    } else {
        format!("{}:{}", bind_host, config.port)
    };

    let listener = tokio::net::TcpListener::bind(&addr).await?;
    tracing::info!(
        addr = %addr,
        domain = %platform.domain(),
        version = env!("CARGO_PKG_VERSION"),
        "startup complete — accepting connections"
    );

    let mut server_shutdown_rx = shutdown_rx.clone();
    axum::serve(listener, app.into_make_service_with_connect_info::<std::net::SocketAddr>())
        .with_graceful_shutdown(async move {
            let _ = server_shutdown_rx.changed().await;
        })
        .await?;

    // --- Shutdown sequence (signal already logged by signal handler) ---

    // Signal all background tasks to stop
    let _ = shutdown_tx.send(true);

    // Close the DB pool
    db.close().await;

    tracing::info!("shutdown complete");

    Ok(())
}
