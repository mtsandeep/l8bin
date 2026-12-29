#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used))]

mod config;
pub mod routes;

use std::collections::HashMap;
use std::sync::Arc;

use axum::{
    Router,
    routing::{delete, get, post},
};
use dashmap::DashMap;
use litebin_common::caddy::CaddyClient;
use litebin_common::docker::DockerManager;
use litebin_common::error::panic_response;
use litebin_common::upload::UploadStore;
use tower_http::catch_panic::CatchPanicLayer;

pub use config::{AgentRegistration, Config};
pub use litebin_common::wake_wait::WakeGuard;

const REGISTRATION_FILE: &str = "data/agent-state.json";
const CADDY_CONFIG_FILE: &str = "data/caddy-config.json";
const PROJECT_META_FILE: &str = "data/project-meta.json";

#[derive(Clone)]
pub struct AgentState {
    pub config: Arc<Config>,
    pub docker: Arc<DockerManager>,
    pub caddy: Option<Arc<CaddyClient>>,
    pub wake_locks: Arc<DashMap<String, Arc<WakeGuard>>>,
    pub registration: Arc<std::sync::RwLock<Option<AgentRegistration>>>,
    pub last_caddy_config: Arc<std::sync::RwLock<Option<serde_json::Value>>>,
    pub project_meta: Arc<std::sync::RwLock<HashMap<String, ProjectMetaEntry>>>,
    pub proxy_client: reqwest::Client,
    pub multi_svc_health_check: Arc<DashMap<String, std::time::Instant>>,
    /// Chunked direct-upload token store + staging. Used by the loopback upload
    /// server (status/chunk/commit) and the mTLS mint endpoint.
    pub upload_store: Arc<UploadStore>,
    /// Cached volume `du` byte sizes `(bytes, sampled_at)` keyed by requested volume name.
    pub volume_usage_cache: Arc<DashMap<String, (u64, std::time::Instant)>>,
    /// Guards background volume `du` refresh so at most one runs at a time.
    pub volume_du_refreshing: Arc<std::sync::atomic::AtomicBool>,
    /// Cached container `inspect(size: true)` results `(disk_usage, sampled_at)` keyed by container ID.
    pub container_disk_cache: Arc<DashMap<String, (litebin_common::docker::DiskUsage, std::time::Instant)>>,
}

#[derive(serde::Serialize, serde::Deserialize, Clone, Default)]
pub struct ProjectMetaEntry {
    pub auto_start_enabled: bool,
    #[serde(default)]
    pub is_background: bool,
    #[serde(default)]
    pub allow_raw_ports: bool,
    #[serde(default)]
    pub docker_observe: bool,
    #[serde(default)]
    pub host_network: bool,
    #[serde(default)]
    pub default_memory_limit_mb: Option<i64>,
    #[serde(default)]
    pub default_cpu_limit: Option<f64>,
    /// Custom path routes ({path -> upstream}) pushed by the orchestrator.
    #[serde(default)]
    pub path_routes: Option<std::collections::HashMap<String, String>>,
}

pub fn load_registration_from_file() -> anyhow::Result<Option<AgentRegistration>> {
    let data = std::fs::read_to_string(REGISTRATION_FILE)?;
    let reg: AgentRegistration = serde_json::from_str(&data)?;
    tracing::info!(node_id = %reg.node_id, "loaded persisted registration from file");
    Ok(Some(reg))
}

pub fn save_registration_to_file(reg: &AgentRegistration) -> anyhow::Result<()> {
    if let Some(parent) = std::path::Path::new(REGISTRATION_FILE).parent() {
        std::fs::create_dir_all(parent)?;
    }
    let data = serde_json::to_string_pretty(reg)?;
    std::fs::write(REGISTRATION_FILE, data)?;
    tracing::info!(node_id = %reg.node_id, "persisted registration to file");
    Ok(())
}

pub fn load_caddy_config_from_file() -> Option<serde_json::Value> {
    let data = std::fs::read_to_string(CADDY_CONFIG_FILE).ok()?;
    let config: serde_json::Value = serde_json::from_str(&data).ok()?;
    tracing::info!("loaded persisted caddy config from file");
    Some(config)
}

pub(crate) fn save_caddy_config_to_file(config: &serde_json::Value) {
    if let Some(parent) = std::path::Path::new(CADDY_CONFIG_FILE).parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    match serde_json::to_string_pretty(config) {
        Ok(data) => {
            if let Err(e) = std::fs::write(CADDY_CONFIG_FILE, data) {
                tracing::warn!(error = %e, "failed to persist caddy config to file");
            }
        }
        Err(e) => tracing::warn!(error = %e, "failed to serialize caddy config"),
    }
}

pub fn load_project_meta_from_file() -> Option<HashMap<String, ProjectMetaEntry>> {
    let data = std::fs::read_to_string(PROJECT_META_FILE).ok()?;
    let meta: HashMap<String, ProjectMetaEntry> = serde_json::from_str(&data).ok()?;
    tracing::info!("loaded persisted project meta from file");
    Some(meta)
}

pub(crate) fn save_project_meta_to_file(meta: &HashMap<String, ProjectMetaEntry>) {
    if let Some(parent) = std::path::Path::new(PROJECT_META_FILE).parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    match serde_json::to_string_pretty(meta) {
        Ok(data) => {
            if let Err(e) = std::fs::write(PROJECT_META_FILE, data) {
                tracing::warn!(error = %e, "failed to persist project meta to file");
            }
        }
        Err(e) => tracing::warn!(error = %e, "failed to serialize project meta"),
    }
}

/// Build the agent HTTP application around an already initialized state.
///
/// The production binary and integration tests use the same route handlers;
/// transport security is applied by the caller.
pub fn build_router(state: AgentState) -> Router {
    Router::new()
        .route("/health", get(routes::health::health))
        .route("/internal/register", post(routes::register::register))
        .route("/internal/mint-upload-token", post(routes::upload::mint_upload_token))
        .route("/internal/mint-backup-token", post(routes::backup::mint_backup_token))
        .route("/internal/backup-cache", get(routes::backup::get_backup_cache_usage))
        .route("/internal/backup-cache/clean", post(routes::backup::clean_backup_cache))
        .route("/internal/project-meta", post(routes::project_meta::update_project_meta))
        .route("/internal/dns-zone", post(routes::dns_zone::push_dns_zone))
        .route("/containers/run", post(routes::containers::run_container))
        .route("/containers/recreate", post(routes::containers::recreate_container))
        .route("/containers/start", post(routes::containers::start_container))
        .route("/containers/stop", post(routes::containers::stop_container))
        .route("/containers/stop-service", post(routes::containers::stop_service))
        .route("/containers/stop-project", post(routes::containers::stop_project))
        .route("/containers/remove", post(routes::containers::remove_container))
        .route("/containers/{id}/status", get(routes::containers::container_status))
        .route("/containers/anonymous-volumes", get(routes::volumes::anonymous_volumes))
        .route("/containers/{id}/logs", get(routes::containers::container_logs))
        .route("/containers/{id}/disk-usage", get(routes::containers::container_disk_usage))
        .route("/containers/stats", post(routes::containers::batch_container_stats))
        .route("/containers/batch-run", post(routes::containers::batch_run))
        .route("/containers/cleanup", post(routes::containers::cleanup_project))
        .route("/containers/scan", get(routes::containers::scan_containers))
        .route("/containers/import", post(routes::containers::import_containers))
        .route("/containers/undo-import", post(routes::containers::undo_import))
        .route("/containers/compose-file", get(routes::containers::get_compose_file))
        .route("/containers/env", get(routes::containers::container_env))
        .route("/images/load", post(routes::images::load_image))
        .route("/images/inspect", get(routes::images::inspect_image))
        .route("/images/layers", get(routes::images::image_layers))
        .route("/images/layers/all", get(routes::images::image_layers_all))
        .route("/images/export", post(routes::volumes::export_image))
        .route("/images/remove-unused", post(routes::images::remove_unused_image))
        .route("/images/prune", post(routes::images::prune_images))
        .route("/volumes/export", post(routes::volumes::export_volume))
        .route("/volumes/remove", post(routes::volumes::remove_volume))
        .route("/volumes/usage", get(routes::volumes::volume_usage))
        .route("/volumes/batch-usage", post(routes::volumes::batch_volume_usage))
        .route(
            "/volumes/import",
            post(routes::volumes::import_volume).layer(axum::extract::DefaultBodyLimit::max(64 * 1024 * 1024 * 1024)),
        )
        .route("/caddy/sync", post(routes::caddy::sync_caddy))
        .route("/internal/env", get(routes::env::get_env).post(routes::env::write_env))
        .route("/internal/env-files", post(routes::env::write_env_files))
        .route("/update", post(routes::update::trigger_update))
        .route("/update/restart", post(routes::update::restart_agent))
        .route("/update/status", get(routes::update::update_status))
        .fallback(routes::waker::wake)
        .layer(CatchPanicLayer::custom(panic_response))
        .layer(axum::middleware::from_fn(litebin_common::error::label_request))
        .with_state(state)
}

/// Loopback/Docker-network-only router for backup jobs, reached by the agent
/// Caddy on `:443` via the `/__l8b_backup/*` reverse-proxy route. Token-gated.
pub fn build_backup_router(state: AgentState) -> Router {
    Router::new()
        .route("/__l8b_backup/jobs", post(routes::backup::start_backup_job))
        .route("/__l8b_backup/jobs/{job_id}", get(routes::backup::backup_job_status))
        .route("/__l8b_backup/exports", post(routes::export::start_export_job))
        .route(
            "/__l8b_backup/exports/{job_id}",
            get(routes::export::export_job_status).delete(routes::export::delete_export_job),
        )
        .route("/__l8b_backup/exports/{job_id}/archive", get(routes::export::download_export_archive))
        .route(
            "/__l8b_backup/imports",
            post(routes::import::start_import_job).layer(axum::extract::DefaultBodyLimit::max(64 * 1024 * 1024 * 1024)),
        )
        .route(
            "/__l8b_backup/imports/stage",
            post(routes::import::stage_import_job).layer(axum::extract::DefaultBodyLimit::max(64 * 1024 * 1024 * 1024)),
        )
        .route("/__l8b_backup/imports/stage/{stage_job_id}", get(routes::import::stage_import_status))
        .route("/__l8b_backup/imports/stage/{stage_job_id}/apply", post(routes::import::apply_staged_import))
        .route("/__l8b_backup/imports/stage/{stage_job_id}", delete(routes::import::delete_staged_import))
        .route(
            "/__l8b_backup/imports/{job_id}",
            get(routes::import::import_job_status).delete(routes::import::delete_import_job),
        )
        .layer(axum::extract::DefaultBodyLimit::max(4 * 1024 * 1024))
        .layer(CatchPanicLayer::custom(panic_response))
        .layer(axum::middleware::from_fn(litebin_common::error::label_request))
        .with_state(state)
}

/// Loopback/Docker-network-only router for direct uploads, reached by the agent
/// Caddy on `:443` via the `/__l8b_upload/*` reverse-proxy route. Token-gated.
pub fn build_upload_router(state: AgentState) -> Router {
    use litebin_common::upload::{MAX_UPLOAD_BODY, agent_chunk_route, agent_commit_route, agent_status_route};
    Router::new()
        .route(&agent_status_route(), get(routes::upload::upload_status))
        .route(&agent_chunk_route(), post(routes::upload::upload_chunk))
        .route(&agent_commit_route(), post(routes::upload::commit_upload))
        .route(&litebin_common::upload::agent_blob_status_route(), get(routes::upload::blob_status))
        .route(&litebin_common::upload::agent_blob_chunk_route(), post(routes::upload::blob_chunk))
        .route(&litebin_common::upload::agent_blob_commit_route(), post(routes::upload::blob_commit))
        .layer(axum::extract::DefaultBodyLimit::max(MAX_UPLOAD_BODY))
        .layer(CatchPanicLayer::custom(panic_response))
        .layer(axum::middleware::from_fn(litebin_common::error::label_request))
        .with_state(state)
}
