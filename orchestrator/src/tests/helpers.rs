#![allow(unsafe_code)]

use std::sync::Arc;

use axum::Router;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum_login::AuthManagerLayerBuilder;
use axum_test::{TestServer, TestServerConfig};
use dashmap::DashMap;
use sqlx::SqlitePool;
use tokio::sync::RwLock;
use tower_sessions::SessionManagerLayer;
use tower_sessions_sqlx_store::SqliteStore;

use crate::AppState;
use crate::auth::backend::PasswordBackend;
use crate::config::Config;
use crate::platform::{PlatformHandle, PlatformSettings};
use litebin_common::docker::DockerManager;
use litebin_common::routing::{MasterProxyRouter, RoutingProvider};

/// Registration demands a setup code until the first user exists; tests share a fixed one.
pub(crate) const TEST_SETUP_CODE: &str = "TESTSETUPCODE2345";

// Env-var-backed folders are process-global; tests that repoint them serialize.
pub(crate) static EXPORTS_DIR_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Points `EXPORTS_DIR` at a fresh temp dir for the duration of a test, to the
/// exclusion of the other tests that repoint it. A poisoned lock is taken over
/// — it only excludes, it guards no invariant — and the env var is restored on
/// drop, so a failed assertion can neither fail the next test nor leak the
/// folder into it.
pub(crate) struct ExportsDir {
    _lock: std::sync::MutexGuard<'static, ()>,
    pub(crate) dir: std::path::PathBuf,
}

impl ExportsDir {
    pub(crate) fn new(tag: &str) -> Self {
        let lock = EXPORTS_DIR_LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let dir = std::env::temp_dir().join(format!("{tag}-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        // SAFETY: EXPORTS_DIR is process-global; this test holds EXPORTS_DIR_LOCK.
        unsafe {
            std::env::set_var("EXPORTS_DIR", &dir);
        }
        Self { _lock: lock, dir }
    }
}

impl Drop for ExportsDir {
    fn drop(&mut self) {
        // SAFETY: EXPORTS_DIR is process-global; this test holds EXPORTS_DIR_LOCK.
        unsafe {
            std::env::remove_var("EXPORTS_DIR");
        }
        std::fs::remove_dir_all(&self.dir).ok();
    }
}

/// Spin up an in-memory DB, run migrations, and return both the TestServer and the DB pool.
/// Use this when tests need to insert rows directly (e.g. to set up project fixtures).
pub async fn test_server_with_db() -> (TestServer, SqlitePool) {
    test_server_with_db_config(test_config()).await
}

/// Spin up an in-memory DB, run migrations, and return a TestServer with the full router.
pub async fn test_server() -> TestServer {
    test_server_with_db_config(test_config()).await.0
}

/// Unique synthetic client IP so parallel tests never share a rate-limit bucket.
pub fn next_test_ip() -> String {
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    format!("10.250.{}.{}", (n / 250) % 250, n % 250 + 1)
}

/// Register `username` (the first account becomes the admin) and log in, so the
/// server keeps a session cookie.
pub async fn login(server: &TestServer, username: &str) {
    server
        .post("/auth/register")
        .json(&serde_json::json!({"username": username, "password": "pass", "setup_code": TEST_SETUP_CODE}))
        .await;
    server
        .post("/auth/login")
        .add_header(litebin_common::routing::PROXY_SECRET_HEADER, crate::rate_limit::proxy_secret())
        .add_header("x-forwarded-for", next_test_ip())
        .json(&serde_json::json!({"username": username, "password": "pass"}))
        .await;
}

/// test_server() with a session for `username`.
pub async fn logged_in_server_with(username: &str) -> TestServer {
    let server = test_server().await;
    login(&server, username).await;
    server
}

/// test_server_with_db() with a session for `username`.
pub async fn logged_in_server_with_db(username: &str) -> (TestServer, SqlitePool) {
    let (server, db) = test_server_with_db().await;
    login(&server, username).await;
    (server, db)
}

/// test_server_with_db() with a caller-supplied Config
/// (e.g. dashboard_upstream pointed at a local stub server).
pub(crate) async fn test_server_with_db_config(config: Config) -> (TestServer, SqlitePool) {
    let (state, db) = build_test_state(config).await;
    let app = build_router(state);

    let config = TestServerConfig { save_cookies: true, ..TestServerConfig::new() };
    let server = TestServer::new_with_config(app, config);
    (server, db)
}

/// A running auto-stop project whose one-minute timeout passed long ago.
pub(crate) async fn insert_idle_project(db: &SqlitePool, id: &str) {
    let now = chrono::Utc::now().timestamp();
    sqlx::query(
        "INSERT OR IGNORE INTO users (id, username, password_hash, is_admin, created_at, updated_at)
         VALUES ('test-user', 'testuser', 'hash', 0, ?, ?)",
    )
    .bind(now)
    .bind(now)
    .execute(db)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO projects (id, user_id, image, internal_port, status, container_id, auto_stop_enabled,
             auto_stop_timeout_mins, last_active_at, created_at, updated_at)
         VALUES (?, 'test-user', 'test-image:latest', 8080, 'running', 'fake-container', 1, 1, ?, ?, ?)",
    )
    .bind(id)
    .bind(now - 86400)
    .bind(now - 86400)
    .bind(now)
    .execute(db)
    .await
    .unwrap();
}

/// In-memory DB + full AppState; callers wrap it in a TestServer (or a real-socket server).
pub(crate) async fn build_test_state(config: Config) -> (AppState, SqlitePool) {
    let db = SqlitePool::connect("sqlite::memory:").await.unwrap();
    sqlx::migrate!("src/db/migrations").run(&db).await.unwrap();
    sqlx::query("INSERT INTO settings (key, value) VALUES ('setup_code_hash', ?)")
        .bind(crate::setup_code::hash(TEST_SETUP_CODE))
        .execute(&db)
        .await
        .unwrap();

    // Register local node so select_node works
    let now = chrono::Utc::now().timestamp();
    sqlx::query(
        "INSERT OR IGNORE INTO nodes (id, name, host, agent_port, status, fail_count, created_at, updated_at)
         VALUES ('local', 'Local', 'localhost', 0, 'online', 0, ?, ?)",
    )
    .bind(now)
    .bind(now)
    .execute(&db)
    .await
    .unwrap();

    let config = Arc::new(config);
    let docker = Arc::new(DockerManager::new_for_tests());
    let router: Arc<RwLock<Arc<dyn RoutingProvider>>> = Arc::new(RwLock::new(Arc::new(MasterProxyRouter::new(
        litebin_common::caddy::CaddyClient::new("http://localhost:2019"),
        String::new(),
    ))));

    let platform = PlatformHandle::new(PlatformSettings {
        domain: config.domain.clone(),
        dashboard_subdomain: config.dashboard_subdomain.clone(),
        poke_subdomain: config.poke_subdomain.clone(),
        dns_target: String::new(),
        previous_domain: String::new(),
        staged_domain: String::new(),
    });

    let state = AppState {
        config: config.clone(),
        platform,
        db: db.clone(),
        docker,
        router,
        node_clients: Arc::new(DashMap::new()),
        local_du_refreshing: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        project_locks: Arc::new(DashMap::new()),
        wake_failures: Arc::new(DashMap::new()),
        wake_guards: Arc::new(DashMap::new()),
        route_sync_tx: tokio::sync::mpsc::unbounded_channel().0,
        proxy_client: reqwest::Client::new(),
        multi_svc_health_check: Arc::new(DashMap::new()),
        port_mismatches: Arc::new(DashMap::new()),
        deploy_logs: Arc::new(DashMap::new()),
        https_checks: Arc::new(DashMap::new()),
        domain_jobs: Arc::new(DashMap::new()),
        export_jobs: Arc::new(DashMap::new()),
        destination_health: Arc::new(std::sync::RwLock::new(None)),
        split_dns_status: Arc::new(std::sync::RwLock::new(crate::dns_sidecar::SplitDnsStatus {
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
        usage_cache: Arc::new(DashMap::new()),
        upload_store: Arc::new(
            litebin_common::upload::UploadStore::new(
                std::env::temp_dir().join("l8b-test-upload-store"),
                litebin_common::upload::DEFAULT_CHUNK_SIZE,
            )
            .expect("upload store"),
        ),
    };

    (state, db)
}

/// Build the full router for tests.
/// Uses a custom 401-returning auth guard instead of the redirect-based login_required!.
pub fn build_router(state: AppState) -> Router {
    use axum::routing::{delete, get, patch, post, put};
    use tower_http::cors::CorsLayer;

    use crate::routes;

    let session_store = SqliteStore::new(state.db.clone());
    let session_layer = SessionManagerLayer::new(session_store).with_secure(false);
    let backend = PasswordBackend::new(state.db.clone());
    let auth_layer = AuthManagerLayerBuilder::new(backend, session_layer).build();

    // Auth-public routes (no login required)
    let auth_public = Router::new()
        .route("/caddy/ask", get(routes::caddy::ask))
        .route("/auth/login", post(routes::auth::login))
        .route("/auth/register", post(routes::auth::register))
        .route("/auth/setup", get(routes::auth::setup_check))
        .route("/auth/device/start", post(routes::device_auth::start_device_flow))
        .route("/auth/device/token", post(routes::device_auth::poll_device_token));

    // Auth-protected routes — use axum_login::login_required! but map 307 → 401
    // by wrapping with a middleware that intercepts redirects to /auth/login.
    let auth_protected = Router::new()
        .route("/auth/logout", post(routes::auth::logout))
        .route("/auth/me", get(routes::auth::me))
        .route("/auth/change-password", post(routes::auth::change_password))
        .route("/auth/device", get(routes::device_auth::lookup_device_request))
        .route("/auth/device/approve", post(routes::device_auth::approve_device_request))
        .route("/projects", post(routes::projects::create_project))
        .route_layer(axum::middleware::from_fn_with_state(state.clone(), require_auth_or_401));

    // Read routes (session OR deploy token with scope >= read)
    let read_routes = Router::new()
        .route("/projects", get(routes::projects::list_projects))
        .route("/projects/stats", get(routes::stats::all_project_stats))
        .route("/projects/{id}", get(routes::projects::get_project))
        .route("/projects/{id}/stats", get(routes::stats::project_stats))
        .route("/projects/{id}/logs", get(routes::stats::project_logs))
        .route("/projects/{id}/deploy-logs", get(routes::stats::deploy_logs))
        .route("/projects/{id}/https", get(routes::https::project_https))
        .route("/projects/{id}/env", get(routes::env::get_project_env))
        .route("/nodes", get(routes::nodes::list_nodes))
        .route("/nodes/{id}/layers", get(routes::nodes::node_layers))
        .route("/nodes/{id}/layers/check", post(routes::nodes::check_node_layers))
        .route("/images/layers", get(routes::images::image_layers))
        .route("/meta", get(routes::meta::get_meta))
        .route("/whoami", get(routes::meta::whoami))
        .route_layer(axum::middleware::from_fn_with_state(state.clone(), crate::auth::guard::require_read));

    // Manage routes (session OR deploy token with scope >= manage)
    let manage_routes = Router::new()
        .route("/projects/{id}/settings", patch(routes::settings::update_project_settings))
        .route("/projects/{id}/services/{name}/settings", patch(routes::settings::update_service_settings))
        .route("/projects/{id}/routes", post(routes::projects::create_route))
        .route("/projects/{id}/env", axum::routing::put(routes::env::update_project_env))
        .route("/projects/{id}/env-files", axum::routing::put(routes::env::update_project_env_files))
        .route("/projects/{id}/stop", post(routes::manage::handlers::stop_project))
        .route("/projects/{id}/start", post(routes::manage::handlers::start_project))
        .route("/projects/{id}/duplicate", post(routes::manage::handlers::duplicate_project))
        .route("/projects/{id}/export", post(routes::manage::handlers::export_project))
        .route("/exports", get(routes::exports::list_exports))
        .route("/exports/{file}", get(routes::exports::download_export).delete(routes::exports::delete_export))
        .route("/exports/jobs/{id}", get(routes::exports::export_job_status))
        .route("/imports", get(routes::imports::list_import_archives))
        .route("/imports", post(routes::imports::import_bundle))
        .route("/imports/upload", post(routes::imports::upload_import_archive))
        .route_layer(axum::middleware::from_fn_with_state(state.clone(), crate::auth::guard::require_manage));

    // Admin routes (session OR deploy token with scope = admin)
    let admin_routes = Router::new()
        .route("/projects/{id}", delete(routes::manage::handlers::delete_project))
        .route("/projects/{id}/undo-import", post(routes::scan::undo_import))
        .route("/scan", get(routes::scan::scan_containers))
        .route("/scan/import", post(routes::scan::import_containers))
        .route("/scan/imports", get(routes::scan::import_history))
        .route("/scan/preview", post(routes::scan::preview_import))
        .route("/nodes", post(routes::nodes::create_node))
        .route("/nodes/{id}", axum::routing::patch(routes::nodes::update_node).delete(routes::nodes::delete_node))
        .route("/nodes/{id}/connect", post(routes::nodes::connect_node))
        .route("/settings", get(routes::global_settings::get_settings))
        .route("/settings/cleanup-dns", post(routes::global_settings::cleanup_dns))
        .route("/settings/domain/retire-previous", post(routes::global_settings::retire_previous))
        .route("/settings/domain/jobs/active", get(routes::global_settings::active_domain_job))
        .route("/settings/domain/sslip", get(routes::global_settings::sslip_domain_preview))
        .route("/backup/status", get(routes::backup::backup_status))
        .route("/backup/enable", post(routes::backup::backup_enable))
        .route("/backup/disable", post(routes::backup::backup_disable))
        .route("/backup/s3", post(routes::backup::backup_add_s3))
        .route("/backup/s3", axum::routing::delete(routes::backup::backup_remove_s3))
        .route("/backup/points", post(routes::backup::backup_create_point))
        .route("/backup/points/{id}", axum::routing::delete(routes::backup::backup_delete_point))
        .route("/backup/restore", post(routes::backup::backup_restore))
        .route_layer(axum::middleware::from_fn_with_state(state.clone(), crate::auth::guard::require_admin));

    // Deploy + image upload (session OR deploy token auth — no login_required layer)
    let deploy_routes = Router::new()
        .route("/deploy", post(routes::deploy::single::deploy_create))
        .route("/deploy", put(routes::deploy::single::deploy_update))
        .route("/deploy/compose", post(routes::deploy::compose::deploy_compose))
        .route("/projects/{id}/https", post(routes::https::prepare_project_https))
        .route("/images/upload", post(routes::images::upload_image))
        .route("/images/upload-target", post(routes::images::upload_target))
        .route(&litebin_common::upload::master_status_route(), get(routes::images::chunk_status))
        .route(&litebin_common::upload::master_chunk_route(), post(routes::images::chunk_upload))
        .route(&litebin_common::upload::master_commit_route(), post(routes::images::chunk_commit))
        .route(&litebin_common::upload::master_blob_status_route(), get(routes::images::blob_status))
        .route(&litebin_common::upload::master_blob_chunk_route(), post(routes::images::blob_chunk))
        .route(&litebin_common::upload::master_blob_commit_route(), post(routes::images::blob_commit));

    // Deploy token management (session auth)
    let token_routes = Router::new()
        .route("/deploy-tokens", post(routes::deploy_tokens::create_token))
        .route("/deploy-tokens", get(routes::deploy_tokens::list_tokens))
        .route(
            "/deploy-tokens/{id}",
            patch(routes::deploy_tokens::update_token).delete(routes::deploy_tokens::revoke_token),
        )
        .route_layer(axum::middleware::from_fn_with_state(state.clone(), require_auth_or_401));

    // Registry management (session auth)
    let registry_routes = Router::new()
        .route("/registries", get(routes::registries::list_registries))
        .route("/registries", post(routes::registries::create_registry))
        .route("/registries/{id}", put(routes::registries::update_registry))
        .route("/registries/{id}", delete(routes::registries::delete_registry))
        .route("/registries/{id}/test", post(routes::registries::test_registry))
        .route_layer(axum::middleware::from_fn_with_state(state.clone(), require_auth_or_401));

    let project_backup_routes = Router::new()
        .route("/project-backup/projects", get(routes::project_backup::list_backup_projects))
        .route("/project-backup/nodes", get(routes::project_backup::list_backup_nodes))
        .route("/project-backup/nodes/{node_id}/agent-token", post(routes::project_backup::mint_agent_token))
        .route("/project-backup/local/backup", post(routes::project_backup::local_backup))
        .route("/project-backup/local/jobs", post(routes::project_backup::start_local_backup_job))
        .route("/project-backup/local/jobs/{job_id}", get(routes::project_backup::local_backup_job_status))
        .route("/project-backup/imports/prepare", post(routes::project_backup::direct_import_prepare))
        .route(
            "/project-backup/imports/{project_id}/agent-token",
            post(routes::project_backup::direct_import_agent_token),
        )
        .route("/project-backup/imports/{project_id}/finalize", post(routes::project_backup::direct_import_finalize))
        .route("/project-backup/imports/{project_id}/fail", post(routes::project_backup::direct_import_fail))
        .route("/project-backup/projects/{id}/restore", post(routes::project_backup::restore_existing_local))
        .route("/project-backup/projects/{id}/restore-sessions", post(routes::project_backup::create_staged_restore))
        .route(
            "/project-backup/restore-sessions/{session_id}",
            get(routes::project_backup::get_staged_restore).delete(routes::project_backup::delete_staged_restore),
        )
        .route(
            "/project-backup/restore-sessions/{session_id}/upload-complete",
            post(routes::project_backup::complete_staged_upload),
        )
        .route("/project-backup/projects/{id}/restore/status", get(routes::project_backup::restore_existing_status))
        .route("/project-backup/projects/{id}/restore/prepare", post(routes::project_backup::restore_existing_prepare))
        .route(
            "/project-backup/projects/{id}/restore/agent-token",
            post(routes::project_backup::restore_existing_agent_token),
        )
        .route(
            "/project-backup/projects/{id}/restore/finalize",
            post(routes::project_backup::restore_existing_finalize),
        )
        .route("/project-backup/projects/{id}/restore/fail", post(routes::project_backup::restore_existing_fail))
        .route_layer(axum::middleware::from_fn_with_state(state.clone(), crate::auth::guard::require_backup));
    let api = Router::new()
        .merge(auth_public)
        .merge(auth_protected)
        .merge(project_backup_routes)
        .merge(read_routes)
        .merge(manage_routes)
        .merge(admin_routes)
        .merge(deploy_routes)
        .merge(token_routes)
        .merge(registry_routes)
        .route("/health", get(routes::health::health_check))
        .route("/internal/wake-report", post(routes::wake_report::wake_report));

    // Mirrors app.rs: /api/* is a stripped alias of the API surface.
    Router::new()
        .merge(api.clone())
        .nest("/api", api)
        .fallback(routes::waker::wake)
        .layer(auth_layer)
        .layer(CorsLayer::permissive())
        .with_state(state)
}

/// Middleware: if the user is not authenticated, return 401 instead of redirecting.
async fn require_auth_or_401(
    auth_session: axum_login::AuthSession<PasswordBackend>,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> impl IntoResponse {
    if auth_session.user().await.is_none() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    next.run(request).await
}

pub(crate) fn test_config() -> Config {
    Config {
        domain: "localhost".to_string(),
        caddy_admin_url: "http://localhost:2019".to_string(),
        database_url: "sqlite::memory:".to_string(),
        docker_network: "litebin-test".to_string(),
        host: "127.0.0.1".to_string(),
        port: 5080,
        default_auto_stop_mins: 15,
        janitor_interval_secs: 300,
        flush_interval_secs: 60,
        ca_cert_path: String::new(),
        client_cert_path: String::new(),
        client_key_path: String::new(),
        heartbeat_interval_secs: 30,
        routing_mode: litebin_common::types::RoutingMode::MasterProxy,
        cloudflare_api_token: String::new(),
        cloudflare_zone_id: String::new(),
        public_ip: String::new(),
        dashboard_subdomain: "l8bin".to_string(),
        poke_subdomain: "poke".to_string(),
        dashboard_upstream: "dashboard:80".to_string(),
    }
}
