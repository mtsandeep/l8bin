use axum::{
    Extension, Json,
    extract::{Path, State},
    http::{StatusCode, header},
};
use axum_login::AuthSession;
use serde::Deserialize;
use serde_json::json;
use tokio_util::io::ReaderStream;

use crate::AppState;
use crate::auth::backend::PasswordBackend;
use crate::auth::guard::TokenContext;
use crate::copy_engine;
use crate::status::{self, ProjectUpdateFields};
use litebin_common::agent_api::{ImageRefRepoint, StopProjectRequest};
use litebin_common::error::ApiError;
use litebin_common::export::bundle;
use litebin_common::export::manifest::{ExportManifest, MANIFEST_FORMAT, MANIFEST_VERSION};
use litebin_common::export::restore::{RestoreOptions, restore_existing_project};
use litebin_common::timeouts::{AGENT_IMAGE_WORK as IMAGE_STREAM_TIMEOUT, AGENT_LIFECYCLE as LIFECYCLE_TIMEOUT};
use litebin_common::types::{DeployType, Project, ProjectStatus};

use super::agent_tokens::mint_agent_token_raw;
use super::caller_user_id;
use super::staged_restore::ensure_project_not_staged;
use super::types::{
    AgentTokenResponse, DirectImportFinalizeResponse, DirectImportPrepareResponse, ExistingRestoreAgentTokenRequest,
    ExistingRestoreFailRequest, ExistingRestoreFinalizeRequest, ExistingRestorePrepareRequest, ExistingRestoreRequest,
    RestoreStatusResponse,
};

pub(super) fn restore_status_allowed(status: &ProjectStatus) -> bool {
    !matches!(
        status,
        ProjectStatus::Pending
            | ProjectStatus::Deploying
            | ProjectStatus::Importing
            | ProjectStatus::Stopping
            | ProjectStatus::Starting
            | ProjectStatus::Migrating
            | ProjectStatus::Exporting
    )
}

pub(super) fn restore_options(
    include_files: bool,
    include_env: bool,
    include_volumes: bool,
    include_images: bool,
    include_config: bool,
) -> Result<RestoreOptions, ApiError> {
    let options = RestoreOptions { include_files, include_env, include_volumes, include_images, include_config };
    options.validate().map_err(|error| ApiError::bad_request(error.to_string()))?;
    Ok(options)
}

/// Replace the target project's manifest-backed configuration. The project id,
/// owner, node, status, and created_at are preserved.
pub(crate) async fn apply_manifest_config(
    state: &AppState,
    project_id: &str,
    m: &ExportManifest,
    warnings: &mut Vec<String>,
) -> Result<(), ApiError> {
    let now = chrono::Utc::now().timestamp();
    let mut custom_domain: Option<String> = sqlx::query_scalar("SELECT custom_domain FROM projects WHERE id = ?")
        .bind(project_id)
        .fetch_optional(&state.db)
        .await?
        .flatten();
    if let Some(domain) = m.project.custom_domain.as_deref().filter(|domain| !domain.is_empty()) {
        let claimed: Option<String> = sqlx::query_scalar("SELECT id FROM projects WHERE custom_domain = ? AND id != ?")
            .bind(domain)
            .bind(project_id)
            .fetch_optional(&state.db)
            .await?;
        if claimed.is_some() {
            warnings.push(format!(
                "custom domain '{domain}' is already claimed by another project; kept the current domain"
            ));
        } else {
            custom_domain = Some(domain.to_string());
        }
    } else {
        custom_domain = None;
    }

    let deploy_type = match m.project.deploy_type.as_deref() {
        Some("compose") => DeployType::Compose,
        _ => DeployType::Image,
    };
    let mut tx = state.db.begin().await?;
    sqlx::query(
        "UPDATE projects SET name = ?, description = ?, is_background = ?, image = ?, internal_port = ?, cmd = ?, \
         memory_limit_mb = ?, cpu_limit = ?, auto_stop_enabled = ?, auto_stop_timeout_mins = ?, \
         auto_start_enabled = ?, allow_raw_ports = ?, allow_docker_access = ?, volumes = ?, deploy_type = ?, \
         custom_domain = ?, updated_at = ? WHERE id = ?",
    )
    .bind(&m.project.name)
    .bind(&m.project.description)
    .bind(m.project.is_background)
    .bind(&m.project.image)
    .bind(m.project.internal_port)
    .bind(&m.project.cmd)
    .bind(m.project.memory_limit_mb)
    .bind(m.project.cpu_limit)
    .bind(m.project.auto_stop_enabled)
    .bind(m.project.auto_stop_timeout_mins)
    .bind(m.project.auto_start_enabled)
    .bind(m.project.allow_raw_ports)
    .bind(m.project.allow_docker_access)
    .bind(&m.project.volumes)
    .bind(deploy_type)
    .bind(&custom_domain)
    .bind(now)
    .bind(project_id)
    .execute(&mut *tx)
    .await?;

    sqlx::query("DELETE FROM project_services WHERE project_id = ?").bind(project_id).execute(&mut *tx).await?;
    for svc in &m.services {
        sqlx::query(
            "INSERT INTO project_services (project_id, service_name, image, port, cmd, is_public, depends_on, \
             memory_limit_mb, cpu_limit, status, is_oneshot) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, 'stopped', ?)",
        )
        .bind(project_id)
        .bind(&svc.service_name)
        .bind(&svc.image)
        .bind(svc.port)
        .bind(&svc.cmd)
        .bind(svc.is_public)
        .bind(&svc.depends_on)
        .bind(svc.memory_limit_mb)
        .bind(svc.cpu_limit)
        .bind(svc.is_oneshot)
        .execute(&mut *tx)
        .await?;
    }

    sqlx::query("DELETE FROM project_capabilities WHERE project_id = ?").bind(project_id).execute(&mut *tx).await?;
    for cap in &m.capabilities {
        sqlx::query("INSERT OR IGNORE INTO project_capabilities (project_id, capability, granted_at) VALUES (?, ?, ?)")
            .bind(project_id)
            .bind(cap)
            .bind(now)
            .execute(&mut *tx)
            .await?;
    }

    sqlx::query("DELETE FROM project_volumes WHERE project_id = ?").bind(project_id).execute(&mut *tx).await?;
    for vol in &m.volumes {
        sqlx::query(
            "INSERT INTO project_volumes (project_id, service_name, volume_name, container_path) VALUES (?, ?, ?, ?)",
        )
        .bind(project_id)
        .bind(&vol.service_name)
        .bind(litebin_common::types::rescope_volume(&vol.scoped_name, &m.project.id, project_id))
        .bind(&vol.container_path)
        .execute(&mut *tx)
        .await?;
    }

    sqlx::query("DELETE FROM project_routes WHERE project_id = ?").bind(project_id).execute(&mut *tx).await?;
    for route in &m.routes {
        if route.route_type == "alias"
            && let Some(sub) = route.subdomain.as_deref()
        {
            let alias_taken: Option<String> = sqlx::query_scalar(
                "SELECT subdomain FROM project_routes WHERE route_type = 'alias' AND subdomain = ? LIMIT 1",
            )
            .bind(sub)
            .fetch_optional(&mut *tx)
            .await?;
            let project_taken: Option<String> =
                sqlx::query_scalar("SELECT id FROM projects WHERE id = ?").bind(sub).fetch_optional(&mut *tx).await?;
            if alias_taken.is_some() || project_taken.is_some() {
                warnings.push(format!("subdomain alias '{sub}' is already used by another project; skipped"));
                continue;
            }
        }
        sqlx::query(
            "INSERT INTO project_routes (id, project_id, route_type, path, subdomain, upstream, priority, created_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(uuid::Uuid::new_v4().to_string())
        .bind(project_id)
        .bind(&route.route_type)
        .bind(&route.path)
        .bind(&route.subdomain)
        .bind(&route.upstream)
        .bind(route.priority)
        .bind(now)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(())
}

pub(super) async fn validate_restore_manifest(
    state: &AppState,
    project: &Project,
    manifest: &ExportManifest,
    allow_project_mismatch: bool,
) -> Result<Vec<String>, ApiError> {
    if manifest.format != MANIFEST_FORMAT {
        return Err(ApiError::bad_request("unsupported archive format"));
    }
    if manifest.version != MANIFEST_VERSION {
        return Err(ApiError::bad_request(format!(
            "unsupported archive manifest v{} (expected v{MANIFEST_VERSION})",
            manifest.version
        )));
    }
    let mut warnings = Vec::new();
    if manifest.project.id != project.id {
        if !allow_project_mismatch {
            return Err(ApiError::bad_request(format!(
                "bundle project '{}' does not match restore target '{}'",
                manifest.project.id, project.id
            )));
        }
        warnings.push(format!(
            "bundle is from project '{}' — restoring its data into '{}'",
            manifest.project.id, project.id
        ));
    }
    let node_id = project.node_id.clone().unwrap_or_else(|| "local".to_string());
    let target_arch: Option<String> = sqlx::query_scalar("SELECT architecture FROM nodes WHERE id = ?")
        .bind(&node_id)
        .fetch_optional(&state.db)
        .await?
        .flatten();
    if let (Some(source), Some(target)) = (manifest.source.architecture.as_deref(), target_arch.as_deref())
        && source != target
    {
        return Err(ApiError::bad_request(format!(
            "bundle was built for '{source}' but node '{node_id}' is '{target}' — restore on a '{source}' node"
        )));
    }
    let target_warnings = crate::routes::imports::validate_import_target(state, manifest, &node_id).await?;
    warnings.extend(target_warnings);
    Ok(warnings)
}

pub(super) async fn stop_project_for_restore(
    state: &AppState,
    project_id: &str,
    node_id: &str,
) -> Result<(), ApiError> {
    if node_id == "local" {
        crate::routes::manage::multi_service::stop_services(state, project_id, None).await?;
    } else {
        crate::routes::manage::helpers::ensure_node_reachable(state, node_id).await?;
        let agent = crate::nodes::client::AgentClient::resolve(state, node_id)
            .await
            .map_err(|error| ApiError::service_unavailable(format!("node client unavailable: {error}")))?;
        agent
            .stop_project(&StopProjectRequest { project_id: project_id.to_string() })
            .await
            .map_err(|error| ApiError::service_unavailable(format!("agent project stop failed: {error}")))?;
        status::set_non_oneshot_services_stopped(&state.db, project_id)
            .await
            .map_err(|error| ApiError::internal(format!("failed to persist stopped services: {error}")))?;
    }
    status::transition(&state.db, project_id, ProjectStatus::Importing, &ProjectUpdateFields::default(), None).await?;
    crate::routes::manage::helpers::sync_caddy(state).await;
    Ok(())
}

async fn sync_remote_env_to_master(state: &AppState, node_id: &str, project_id: &str) -> Result<(), ApiError> {
    let agent = crate::nodes::client::AgentClient::resolve(state, node_id)
        .await
        .map_err(|error| ApiError::service_unavailable(format!("node client unavailable: {error}")))?;
    let content = agent
        .get_env_file(project_id)
        .await
        .map_err(|error| ApiError::bad_gateway(format!("failed to read env from node: {error}")))?
        .content;
    let dir = litebin_common::types::projects_dir().join(project_id);
    std::fs::create_dir_all(&dir)
        .map_err(|error| ApiError::internal(format!("failed to create project dir: {error}")))?;
    let env_path = dir.join(".env");
    std::fs::write(&env_path, content)
        .map_err(|error| ApiError::internal(format!("failed to write local .env: {error}")))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&env_path, std::fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

async fn apply_image_repoints(
    state: &AppState,
    project_id: &str,
    repoints: &[ImageRefRepoint],
) -> Result<(), ApiError> {
    for repoint in repoints {
        if repoint.from.trim().is_empty() || repoint.to.trim().is_empty() {
            return Err(ApiError::bad_request("image repoint refs must be non-empty"));
        }
        sqlx::query("UPDATE projects SET image = ? WHERE id = ? AND image = ?")
            .bind(&repoint.to)
            .bind(project_id)
            .bind(&repoint.from)
            .execute(&state.db)
            .await?;
        sqlx::query("UPDATE project_services SET image = ? WHERE project_id = ? AND image = ?")
            .bind(&repoint.to)
            .bind(project_id)
            .bind(&repoint.from)
            .execute(&state.db)
            .await?;
    }
    Ok(())
}

async fn finalize_restored_project(state: &AppState, project_id: &str, start_after: bool) -> Result<String, ApiError> {
    let logs = crate::routes::deploy::logs::push_deploy_log;
    let missing_caps = crate::capabilities::missing_for_start(&state.db, project_id).await.unwrap_or_default();
    if !missing_caps.is_empty() {
        status::transition(&state.db, project_id, ProjectStatus::Unconfigured, &ProjectUpdateFields::default(), None)
            .await?;
        let names: Vec<&str> = missing_caps.iter().map(|missing| missing.info.id.as_str()).collect();
        logs(
            state,
            project_id,
            &format!("restore staged — grant {} in Settings → Capabilities, then start the project", names.join(", ")),
        );
        logs(state, project_id, "restore complete");
        return Ok("unconfigured".to_string());
    }
    status::transition(&state.db, project_id, ProjectStatus::Stopped, &ProjectUpdateFields::default(), None).await?;
    let mut label = "stopped";
    if start_after {
        logs(state, project_id, "starting");
        match crate::routes::manage::handlers::start_project(
            axum::extract::State(state.clone()),
            axum::extract::Path(project_id.to_string()),
        )
        .await
        {
            Ok(_) => {
                logs(state, project_id, "started");
                label = "started";
            }
            Err(error) if error.status() == StatusCode::FORBIDDEN => {
                status::transition(
                    &state.db,
                    project_id,
                    ProjectStatus::Unconfigured,
                    &ProjectUpdateFields::default(),
                    None,
                )
                .await?;
                logs(state, project_id, error.message());
                return Ok("unconfigured".to_string());
            }
            Err(error) => {
                logs(state, project_id, &format!("start failed ({}): {}", error.status(), error.message()));
                let _ = status::transition(
                    &state.db,
                    project_id,
                    ProjectStatus::Error,
                    &ProjectUpdateFields::default(),
                    None,
                )
                .await;
                return Err(ApiError::internal(format!("start failed ({}): {}", error.status(), error.message())));
            }
        }
    }
    let project = sqlx::query_as::<_, Project>("SELECT * FROM projects WHERE id = ?")
        .bind(project_id)
        .fetch_optional(&state.db)
        .await?;
    if let Some(project) = project
        && let Some(node_id) = project.node_id.as_deref().filter(|node| *node != "local")
    {
        crate::cloudflare_router::push_project_meta_to_agent(node_id, &state.db, &state.node_clients, &state.config)
            .await;
    }
    let _ = state.route_sync_tx.send(());
    logs(state, project_id, "restore complete");
    Ok(label.to_string())
}

/// Agent direct-import wire responses (mirrors the agent's backup router).
#[derive(Debug, Deserialize)]
pub(super) struct AgentImportStart {
    #[serde(alias = "stage_job_id")]
    pub(super) job_id: String,
    #[serde(alias = "stage_status_token")]
    pub(super) status_token: String,
}
#[derive(Debug, Deserialize)]
struct AgentImportStatus {
    status: String,
    #[serde(default)]
    pub(super) error: Option<String>,
    #[serde(default)]
    pub(super) image_repoints: Vec<ImageRefRepoint>,
}
#[derive(Debug, Deserialize)]
pub(super) struct AgentStagedStatus {
    pub(super) state: String,
    pub(super) session_id: String,
    pub(super) project_id: String,
    pub(super) old_project_id: String,
    pub(super) manifest_sha256: String,
    pub(super) bundle_sha256: String,
    pub(super) size_bytes: u64,
    #[serde(default)]
    pub(super) error: Option<String>,
    #[serde(default)]
    pub(super) rolled_back: Option<bool>,
    #[serde(default)]
    pub(super) image_repoints: Vec<ImageRefRepoint>,
}

/// Master-orchestrated restore on an agent node: stream the imports bundle to
/// the agent's `/__l8b_backup/imports`, wait for the job, then finalize.
#[allow(clippy::too_many_arguments)]
async fn run_existing_restore_agent(
    state: &AppState,
    project_id: &str,
    node_id: &str,
    bundle_path: &std::path::Path,
    manifest: &ExportManifest,
    options: RestoreOptions,
    include_config: bool,
    allow_project_mismatch: bool,
    start_after: bool,
    delete_after_restore: bool,
) -> anyhow::Result<()> {
    let logs = crate::routes::deploy::logs::push_deploy_log;
    logs(state, project_id, &format!("restoring project data on agent '{node_id}'"));
    let token = mint_agent_token_raw(state, node_id, vec![project_id.to_string()], 900, true, true, false)
        .await
        .map_err(|error| anyhow::anyhow!("{}", error.message()))?;
    if !token.allow_replace {
        let _ =
            status::transition(&state.db, project_id, ProjectStatus::Stopped, &ProjectUpdateFields::default(), None)
                .await;
        crate::routes::manage::helpers::sync_caddy(state).await;
        anyhow::bail!("target agent does not support in-place restore");
    }

    let client = crate::nodes::client::get_node_client(&state.node_clients, node_id)?;
    let start_url = format!("{}/imports", token.endpoint.trim_end_matches('/'));
    let query = [
        ("project_id", project_id.to_string()),
        ("old_project_id", manifest.project.id.clone()),
        ("include_files", options.include_files.to_string()),
        ("include_env", options.include_env.to_string()),
        ("include_volumes", options.include_volumes.to_string()),
        ("include_images", options.include_images.to_string()),
        ("include_config", options.include_config.to_string()),
        ("allow_project_mismatch", allow_project_mismatch.to_string()),
        ("replace_existing", "true".to_string()),
    ];
    let file = tokio::fs::File::open(bundle_path).await?;
    let stream = ReaderStream::with_capacity(file, 1024 * 1024);
    let response = client
        .post(&start_url)
        .query(&query)
        .header("x-l8b-backup-token", &token.token)
        .header(header::CONTENT_TYPE, "application/octet-stream")
        .timeout(IMAGE_STREAM_TIMEOUT)
        .body(reqwest::Body::wrap_stream(stream))
        .send()
        .await?;
    if !response.status().is_success() {
        let code = response.status();
        let body = response.text().await.unwrap_or_default();
        anyhow::bail!("agent import start failed ({code}): {}", litebin_common::error::error_message(&body));
    }
    let start: AgentImportStart = response.json().await?;

    let status_url = format!("{}/imports/{}", token.endpoint.trim_end_matches('/'), start.job_id);
    let deadline = tokio::time::Instant::now() + IMAGE_STREAM_TIMEOUT;
    let repoints = loop {
        let response = client
            .get(&status_url)
            .header("x-l8b-job-token", &start.status_token)
            .timeout(LIFECYCLE_TIMEOUT)
            .send()
            .await?;
        if response.status() == StatusCode::NOT_FOUND {
            anyhow::bail!("agent import job disappeared");
        }
        if !response.status().is_success() {
            let code = response.status();
            let body = response.text().await.unwrap_or_default();
            anyhow::bail!("agent import status failed ({code}): {}", litebin_common::error::error_message(&body));
        }
        let job: AgentImportStatus = response.json().await?;
        match job.status.as_str() {
            "success" | "completed" => break job.image_repoints,
            "failed" => {
                anyhow::bail!(job.error.unwrap_or_else(|| "agent import failed".to_string()));
            }
            _ => {
                if tokio::time::Instant::now() >= deadline {
                    anyhow::bail!("agent import timed out");
                }
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            }
        }
    };
    let _ = client
        .delete(&status_url)
        .header("x-l8b-job-token", &start.status_token)
        .timeout(LIFECYCLE_TIMEOUT)
        .send()
        .await;

    let finalize = ExistingRestoreFinalizeRequest {
        start_after,
        image_repoints: repoints,
        include_config,
        manifest: Some(manifest.clone()),
    };
    finalize_existing_restore_agent(state, project_id, finalize)
        .await
        .map_err(|error| anyhow::anyhow!("{}", error.message()))?;
    if delete_after_restore {
        let _ = tokio::fs::remove_file(bundle_path).await;
    }
    Ok(())
}

async fn run_existing_restore_local(
    state: &AppState,
    project_id: &str,
    bundle_path: &std::path::Path,
    options: RestoreOptions,
    include_config: bool,
    start_after: bool,
    delete_after_restore: bool,
) -> anyhow::Result<()> {
    let logs = crate::routes::deploy::logs::push_deploy_log;
    let tmp = copy_engine::spool_dir(state);
    let extract_root = tmp.join(format!("restore-{}", uuid::Uuid::new_v4().simple()));
    let spool_root = extract_root.join("spool");
    logs(state, project_id, "restoring project data from flat archive");
    let result = async {
        let (manifest, footer) = bundle::extract_flat_bundle(bundle_path, &extract_root).await?;
        if manifest.version != MANIFEST_VERSION {
            anyhow::bail!("unsupported archive manifest v{} (expected v{MANIFEST_VERSION})", manifest.version);
        }
        tokio::fs::create_dir_all(&spool_root).await?;
        let repoints = restore_existing_project(
            &state.docker,
            &extract_root,
            &spool_root,
            &manifest,
            &footer,
            project_id,
            options,
        )
        .await?;
        if include_config {
            let mut config_warnings = Vec::new();
            apply_manifest_config(state, project_id, &manifest, &mut config_warnings)
                .await
                .map_err(|error| anyhow::anyhow!("{}", error.message()))?;
            for warning in config_warnings {
                logs(state, project_id, &warning);
            }
        }
        apply_image_repoints(state, project_id, &repoints)
            .await
            .map_err(|error| anyhow::anyhow!("{}", error.message()))?;
        anyhow::Ok(())
    }
    .await;
    let _ = tokio::fs::remove_dir_all(&extract_root).await;
    result?;
    logs(state, project_id, "project data restored");
    finalize_restored_project(state, project_id, start_after)
        .await
        .map_err(|error| anyhow::anyhow!("{}", error.message()))?;
    if delete_after_restore {
        let _ = tokio::fs::remove_file(bundle_path).await;
    }
    Ok(())
}

#[utoipa::path(
    post,
    path = "/project-backup/projects/{id}/restore",
    request_body = ExistingRestoreRequest,
    description = "Restore a bundle from the imports folder into an existing project on its current node: stop it, replace selected files/volumes/images/config, then optionally start.",
    params(("id" = String, Path, description = "Project ID")),
    responses((status = 202, body = serde_json::Value), (status = 400, body = serde_json::Value)),
    tag = "project-backup",
    security(("session_auth" = []), ("backup_token" = []))
)]
pub async fn restore_existing_local(
    State(state): State<AppState>,
    Path(project_id): Path<String>,
    auth_session: AuthSession<PasswordBackend>,
    token: Option<Extension<TokenContext>>,
    Json(payload): Json<ExistingRestoreRequest>,
) -> Result<(StatusCode, Json<serde_json::Value>), ApiError> {
    let user_id = caller_user_id(&auth_session, token).await?;
    let project = sqlx::query_as::<_, Project>("SELECT * FROM projects WHERE id = ? AND user_id = ?")
        .bind(&project_id)
        .bind(&user_id)
        .fetch_optional(&state.db)
        .await?
        .ok_or_else(|| ApiError::not_found(format!("project '{project_id}' not found")))?;
    let node_id = project.node_id.clone().unwrap_or_else(|| "local".to_string());
    if !restore_status_allowed(&project.status) {
        return Err(ApiError::conflict(format!("project is {} — wait for it to settle", project.status)));
    }
    let options = restore_options(
        payload.include_files,
        payload.include_env,
        payload.include_volumes,
        payload.include_images,
        payload.include_config,
    )?;
    crate::routes::project_backup::ensure_project_not_staged(&state, &project.id).await?;
    let Some(path) = crate::routes::imports::import_path(&payload.file) else {
        return Err(ApiError::bad_request("invalid bundle file name"));
    };
    if !path.exists() {
        return Err(ApiError::not_found(format!("bundle '{}' not found in imports folder", payload.file)));
    }
    let manifest = bundle::read_manifest(&path)
        .await
        .map_err(|error| ApiError::bad_request(format!("not a LiteBin export bundle: {error}")))?;
    let warnings = validate_restore_manifest(&state, &project, &manifest, payload.allow_project_mismatch).await?;
    let state_bg = state.clone();
    let project_id_bg = project.id.clone();
    let node_id_bg = node_id.clone();
    let manifest_bg = manifest.clone();
    let payload_bg = payload.clone();
    crate::routes::deploy::logs::clear_deploy_logs(&state, &project.id);
    status::transition(&state.db, &project.id, ProjectStatus::Importing, &ProjectUpdateFields::default(), None).await?;
    tokio::spawn(async move {
        let stop_result = stop_project_for_restore(&state_bg, &project_id_bg, &node_id_bg).await;
        let result = match stop_result {
            Ok(()) if node_id_bg == "local" => {
                run_existing_restore_local(
                    &state_bg,
                    &project_id_bg,
                    &path,
                    options,
                    payload_bg.include_config,
                    payload_bg.start_after,
                    payload_bg.delete_after_restore,
                )
                .await
            }
            Ok(()) => {
                run_existing_restore_agent(
                    &state_bg,
                    &project_id_bg,
                    &node_id_bg,
                    &path,
                    &manifest_bg,
                    options,
                    payload_bg.include_config,
                    payload_bg.allow_project_mismatch,
                    payload_bg.start_after,
                    payload_bg.delete_after_restore,
                )
                .await
            }
            Err(error) => Err(anyhow::anyhow!("{}", error.message())),
        };
        if let Err(error) = result {
            tracing::error!(project = %project_id_bg, error = %error, "restore failed");
            crate::routes::deploy::logs::push_deploy_log(
                &state_bg,
                &project_id_bg,
                &format!("restore failed: {error}"),
            );
            let _ = status::transition(
                &state_bg.db,
                &project_id_bg,
                ProjectStatus::Error,
                &ProjectUpdateFields::default(),
                None,
            )
            .await;
        }
    });
    Ok((StatusCode::ACCEPTED, Json(json!({ "project_id": project_id, "status": "restoring", "warnings": warnings }))))
}

/// GET /project-backup/projects/{id}/restore/status — outcome of the latest restore for a project.
#[utoipa::path(
    get,
    path = "/project-backup/projects/{id}/restore/status",
    description = "Report whether the latest background restore for a project is restoring, completed, failed, or unknown.",
    params(("id" = String, Path, description = "Project ID")),
    responses((status = 200, body = RestoreStatusResponse), (status = 404, body = serde_json::Value)),
    tag = "project-backup",
    security(("session_auth" = []), ("backup_token" = []))
)]
pub async fn restore_existing_status(
    State(state): State<AppState>,
    Path(project_id): Path<String>,
    auth_session: AuthSession<PasswordBackend>,
    token: Option<Extension<TokenContext>>,
) -> Result<Json<RestoreStatusResponse>, ApiError> {
    let user_id = caller_user_id(&auth_session, token).await?;
    let project = sqlx::query_as::<_, Project>("SELECT * FROM projects WHERE id = ? AND user_id = ?")
        .bind(&project_id)
        .bind(&user_id)
        .fetch_optional(&state.db)
        .await?
        .ok_or_else(|| ApiError::not_found(format!("project '{project_id}' not found")))?;
    let lines: Vec<String> =
        state.deploy_logs.get(&project_id).map(|entry| litebin_common::sync::lock(&entry).clone()).unwrap_or_default();
    let error = lines
        .iter()
        .rev()
        .find_map(|line| line.split_once("] restore failed:").map(|(_, message)| message.trim().to_string()));
    let completed = lines.iter().any(|line| line.contains("] restore complete"));
    let (state_name, error) = if let Some(message) = error {
        ("failed", Some(message))
    } else if project.status == ProjectStatus::Error {
        ("failed", Some("restore failed".to_string()))
    } else if completed {
        ("completed", None)
    } else if project.status == ProjectStatus::Importing {
        ("restoring", None)
    } else {
        ("unknown", None)
    };
    Ok(Json(RestoreStatusResponse {
        project_id,
        state: state_name.to_string(),
        project_status: project.status.to_string(),
        error,
    }))
}

/// POST /project-backup/projects/{id}/restore/prepare — validate and stop an agent project for direct restore.
#[utoipa::path(
    post,
    path = "/project-backup/projects/{id}/restore/prepare",
    request_body = ExistingRestorePrepareRequest,
    description = "Validate a bundle manifest for an existing agent project, stop it, and prepare direct restore.",
    params(("id" = String, Path, description = "Project ID")),
    responses((status = 200, body = DirectImportPrepareResponse), (status = 400, body = serde_json::Value)),
    tag = "project-backup",
    security(("session_auth" = []), ("backup_token" = []))
)]
pub async fn restore_existing_prepare(
    State(state): State<AppState>,
    Path(project_id): Path<String>,
    auth_session: AuthSession<PasswordBackend>,
    token: Option<Extension<TokenContext>>,
    Json(payload): Json<ExistingRestorePrepareRequest>,
) -> Result<Json<DirectImportPrepareResponse>, ApiError> {
    let user_id = caller_user_id(&auth_session, token).await?;
    let project = sqlx::query_as::<_, Project>("SELECT * FROM projects WHERE id = ? AND user_id = ?")
        .bind(&project_id)
        .bind(&user_id)
        .fetch_optional(&state.db)
        .await?
        .ok_or_else(|| ApiError::not_found(format!("project '{project_id}' not found")))?;
    let node_id = project.node_id.clone().unwrap_or_else(|| "local".to_string());
    if node_id == "local" {
        return Err(ApiError::bad_request("local project restore uses POST /project-backup/projects/{id}/restore"));
    }
    if !restore_status_allowed(&project.status) {
        return Err(ApiError::conflict(format!("project is {} — wait for it to settle", project.status)));
    }
    ensure_project_not_staged(&state, &project.id).await?;
    restore_options(
        payload.include_files,
        payload.include_env,
        payload.include_volumes,
        payload.include_images,
        payload.include_config,
    )?;
    let warnings =
        validate_restore_manifest(&state, &project, &payload.manifest, payload.allow_project_mismatch).await?;
    stop_project_for_restore(&state, &project.id, &node_id).await?;
    Ok(Json(DirectImportPrepareResponse {
        project_id: project.id,
        old_project_id: payload.manifest.project.id,
        target_node_id: node_id,
        warnings,
    }))
}

/// POST /project-backup/projects/{id}/restore/agent-token — mint an import token for an existing agent project.
#[utoipa::path(
    post,
    path = "/project-backup/projects/{id}/restore/agent-token",
    request_body = ExistingRestoreAgentTokenRequest,
    description = "Mint an import-scoped agent token for restoring data into an existing project.",
    params(("id" = String, Path, description = "Project ID")),
    responses((status = 200, body = AgentTokenResponse), (status = 501, body = serde_json::Value)),
    tag = "project-backup",
    security(("session_auth" = []), ("backup_token" = []))
)]
pub async fn restore_existing_agent_token(
    State(state): State<AppState>,
    Path(project_id): Path<String>,
    auth_session: AuthSession<PasswordBackend>,
    token: Option<Extension<TokenContext>>,
    Json(payload): Json<ExistingRestoreAgentTokenRequest>,
) -> Result<Json<AgentTokenResponse>, ApiError> {
    let user_id = caller_user_id(&auth_session, token).await?;
    let row: Option<(Option<String>, ProjectStatus)> =
        sqlx::query_as("SELECT node_id, status FROM projects WHERE id = ? AND user_id = ?")
            .bind(&project_id)
            .bind(&user_id)
            .fetch_optional(&state.db)
            .await?;
    let Some((node_id, status)) = row else {
        return Err(ApiError::not_found(format!("project '{project_id}' not found")));
    };
    let node_id = node_id.unwrap_or_else(|| "local".to_string());
    if node_id == "local" {
        return Err(ApiError::bad_request("local project restore does not use agent tokens"));
    }
    if status != ProjectStatus::Importing {
        return Err(ApiError::conflict("project is not pending restore"));
    }
    let ttl = payload.ttl_seconds.unwrap_or(900).clamp(60, 3600);
    let response = mint_agent_token_raw(&state, &node_id, vec![project_id.clone()], ttl, true, true, false).await?;
    if !response.allow_replace {
        let _ =
            status::transition(&state.db, &project_id, ProjectStatus::Stopped, &ProjectUpdateFields::default(), None)
                .await;
        crate::routes::manage::helpers::sync_caddy(&state).await;
        return Err(ApiError::new(StatusCode::NOT_IMPLEMENTED, "target agent does not support in-place restore"));
    }
    Ok(Json(response))
}

/// POST /project-backup/projects/{id}/restore/finalize — finish an agent project restore.
#[utoipa::path(
    post,
    path = "/project-backup/projects/{id}/restore/finalize",
    request_body = ExistingRestoreFinalizeRequest,
    description = "Finalize an existing-project restore: apply image refs and optionally start the project.",
    params(("id" = String, Path, description = "Project ID")),
    responses((status = 200, body = DirectImportFinalizeResponse), (status = 400, body = serde_json::Value)),
    tag = "project-backup",
    security(("session_auth" = []), ("backup_token" = []))
)]
pub async fn restore_existing_finalize(
    State(state): State<AppState>,
    Path(project_id): Path<String>,
    auth_session: AuthSession<PasswordBackend>,
    token: Option<Extension<TokenContext>>,
    Json(payload): Json<ExistingRestoreFinalizeRequest>,
) -> Result<Json<DirectImportFinalizeResponse>, ApiError> {
    let user_id = caller_user_id(&auth_session, token).await?;
    let row: Option<(Option<String>,)> = sqlx::query_as("SELECT node_id FROM projects WHERE id = ? AND user_id = ?")
        .bind(&project_id)
        .bind(&user_id)
        .fetch_optional(&state.db)
        .await?;
    let Some((node_id,)) = row else {
        return Err(ApiError::not_found(format!("project '{project_id}' not found")));
    };
    if node_id.unwrap_or_else(|| "local".to_string()) == "local" {
        return Err(ApiError::bad_request("local project restore finalizes on the master"));
    }
    let response = finalize_existing_restore_agent(&state, &project_id, payload).await?;
    Ok(Json(response))
}

/// Shared finalize body for the direct-agent restore route and the
/// master-orchestrated agent restore job.
pub(crate) async fn finalize_existing_restore_agent(
    state: &AppState,
    project_id: &str,
    payload: ExistingRestoreFinalizeRequest,
) -> Result<DirectImportFinalizeResponse, ApiError> {
    let project = sqlx::query_as::<_, Project>("SELECT * FROM projects WHERE id = ?")
        .bind(project_id)
        .fetch_optional(&state.db)
        .await?
        .ok_or_else(|| ApiError::not_found(format!("project '{project_id}' not found")))?;
    let node_id = project.node_id.clone().unwrap_or_else(|| "local".to_string());
    if node_id == "local" {
        return Err(ApiError::bad_request("local project restore finalizes on the master"));
    }
    if project.status != ProjectStatus::Importing {
        return Err(ApiError::conflict("project is not pending restore"));
    }
    let mut config_warnings = Vec::new();
    if payload.include_config {
        let Some(manifest) = payload.manifest.as_ref() else {
            return Err(ApiError::bad_request("include_config requires the bundle manifest"));
        };
        apply_manifest_config(state, project_id, manifest, &mut config_warnings).await?;
        for warning in config_warnings {
            crate::routes::deploy::logs::push_deploy_log(state, project_id, &warning);
        }
    }
    apply_image_repoints(state, project_id, &payload.image_repoints).await?;
    let project = sqlx::query_as::<_, Project>("SELECT * FROM projects WHERE id = ?")
        .bind(project_id)
        .fetch_one(&state.db)
        .await?;
    if project.deploy_type == Some(DeployType::Compose) {
        if payload.include_config {
            crate::routes::manage::helpers::refresh_remote_compose_yaml(state, &node_id, project_id).await?;
        } else {
            crate::routes::manage::helpers::remote_compose_yaml(state, &node_id, project_id).await?;
        }
    }
    sync_remote_env_to_master(state, &node_id, project_id).await?;
    let status_label = finalize_restored_project(state, project_id, payload.start_after).await?;
    Ok(DirectImportFinalizeResponse { project_id: project_id.to_string(), status: status_label })
}

/// POST /project-backup/projects/{id}/restore/fail — mark an existing project restore failed.
#[utoipa::path(
    post,
    path = "/project-backup/projects/{id}/restore/fail",
    request_body = ExistingRestoreFailRequest,
    description = "Mark an existing project restore failed and record the error in project logs.",
    params(("id" = String, Path, description = "Project ID")),
    responses((status = 200, body = serde_json::Value)),
    tag = "project-backup",
    security(("session_auth" = []), ("backup_token" = []))
)]
pub async fn restore_existing_fail(
    State(state): State<AppState>,
    Path(project_id): Path<String>,
    auth_session: AuthSession<PasswordBackend>,
    token: Option<Extension<TokenContext>>,
    Json(payload): Json<ExistingRestoreFailRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let user_id = caller_user_id(&auth_session, token).await?;
    let row: Option<(ProjectStatus,)> = sqlx::query_as("SELECT status FROM projects WHERE id = ? AND user_id = ?")
        .bind(&project_id)
        .bind(&user_id)
        .fetch_optional(&state.db)
        .await?;
    let Some((status,)) = row else {
        return Err(ApiError::not_found(format!("project '{project_id}' not found")));
    };
    if matches!(
        status,
        ProjectStatus::Running | ProjectStatus::Starting | ProjectStatus::Deploying | ProjectStatus::Migrating
    ) {
        return Err(ApiError::conflict("project is already running"));
    }
    let message = payload.error.trim();
    let error = if message.is_empty() { "restore failed" } else { message };
    crate::routes::deploy::logs::push_deploy_log(&state, &project_id, &format!("restore failed: {error}"));
    status::transition(&state.db, &project_id, ProjectStatus::Error, &ProjectUpdateFields::default(), None).await?;
    Ok(Json(json!({ "project_id": project_id, "status": "error" })))
}
