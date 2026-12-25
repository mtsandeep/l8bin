use std::collections::HashSet;
use std::sync::{LazyLock, Mutex};

use axum::{
    Extension, Json,
    extract::{Path, State},
    http::StatusCode,
};
use axum_login::AuthSession;
use serde_json::json;

use crate::AppState;
use crate::auth::backend::PasswordBackend;
use crate::auth::guard::TokenContext;
use crate::routes::manage::handlers::start_project;
use crate::status::{self, ProjectUpdateFields};
use litebin_common::error::ApiError;
use litebin_common::export::manifest::ExportManifest;
use litebin_common::export::restore::RestoreOptions;
use litebin_common::timeouts::{AGENT_IMAGE_WORK as IMAGE_STREAM_TIMEOUT, AGENT_LIFECYCLE as LIFECYCLE_TIMEOUT};
use litebin_common::types::{Project, ProjectStatus};

use super::agent_tokens::mint_agent_token_raw;
use super::caller_user_id;
use super::restore::{
    AgentImportStart, AgentStagedStatus, finalize_existing_restore_agent, restore_options, restore_status_allowed,
    stop_project_for_restore, validate_restore_manifest,
};
use super::types::{
    ExistingRestoreFinalizeRequest, StagedRestoreCreateRequest, StagedRestoreSessionResponse, StagedRestoreUpload,
    StagedRestoreUploadCompleteRequest,
};

const STAGING_TTL_SECONDS: i64 = 24 * 60 * 60;

#[derive(Debug, Clone, sqlx::FromRow)]
struct RestoreStagingRow {
    id: String,
    project_id: String,
    node_id: String,
    state: String,
    manifest_json: String,
    manifest_sha256: String,
    options_json: String,
    include_config: bool,
    start_after: bool,
    allow_project_mismatch: bool,
    expected_bundle_sha256: String,
    expected_size_bytes: i64,
    stage_job_id: Option<String>,
    stage_status_token: Option<String>,
    apply_job_id: Option<String>,
    apply_status_token: Option<String>,
    was_running: bool,
    warnings_json: String,
    error: Option<String>,
    created_at: i64,
    updated_at: i64,
    expires_at: i64,
}

pub(crate) async fn ensure_project_not_staged(state: &AppState, project_id: &str) -> Result<(), ApiError> {
    let active: Option<(String,)> = sqlx::query_as(
        "SELECT id FROM restore_staging_sessions WHERE project_id = ? AND state NOT IN ('completed','failed','cancelled') LIMIT 1",
    )
    .bind(project_id)
    .fetch_optional(&state.db)
    .await?;
    if let Some((session_id,)) = active {
        return Err(ApiError::conflict(format!("project has an active staged restore '{session_id}'")));
    }
    Ok(())
}

async fn expire_stale_staging_sessions(state: &AppState) {
    let now = chrono::Utc::now().timestamp();
    let rows = sqlx::query_as::<_, RestoreStagingRow>(
        "SELECT * FROM restore_staging_sessions WHERE expires_at <= ? AND state IN ('staging','staged')",
    )
    .bind(now)
    .fetch_all(&state.db)
    .await;
    let Ok(rows) = rows else { return };
    for row in rows {
        let _ =
            sqlx::query("UPDATE restore_staging_sessions SET state = 'failed', error = ?, updated_at = ? WHERE id = ?")
                .bind("staging session expired")
                .bind(now)
                .bind(&row.id)
                .execute(&state.db)
                .await;
        if let (Some(job_id), Some(token)) = (&row.stage_job_id, &row.stage_status_token) {
            delete_agent_staged_artifact(state, &row.node_id, job_id, token).await;
        }
    }
}

async fn delete_agent_staged_artifact(state: &AppState, node_id: &str, job_id: &str, token: &str) {
    let Ok(client) = crate::nodes::client::get_node_client(&state.node_clients, node_id) else { return };
    let endpoint = agent_backup_endpoint(state, node_id).await;
    let Ok(endpoint) = endpoint else { return };
    let url = format!("{endpoint}/imports/stage/{job_id}");
    let _ = client.delete(&url).header("x-l8b-job-token", token).timeout(LIFECYCLE_TIMEOUT).send().await;
}

async fn agent_backup_endpoint(state: &AppState, node_id: &str) -> Result<String, ApiError> {
    let host: Option<(String,)> = sqlx::query_as("SELECT host FROM nodes WHERE id = ?")
        .bind(node_id)
        .fetch_optional(&state.db)
        .await?
        .filter(|_| node_id != "local");
    host.map(|(host,)| format!("https://{}/__l8b_backup", host.trim().trim_end_matches('/')))
        .ok_or_else(|| ApiError::not_found(format!("node '{node_id}' not found")))
}

async fn load_staging_session(
    state: &AppState,
    session_id: &str,
    user_id: &str,
) -> Result<RestoreStagingRow, ApiError> {
    sqlx::query_as::<_, RestoreStagingRow>("SELECT * FROM restore_staging_sessions WHERE id = ? AND user_id = ?")
        .bind(session_id)
        .bind(user_id)
        .fetch_optional(&state.db)
        .await?
        .ok_or_else(|| ApiError::not_found("staged restore session not found"))
}

async fn set_staging_state(
    state: &AppState,
    session_id: &str,
    next: &str,
    error: Option<&str>,
) -> Result<(), ApiError> {
    sqlx::query("UPDATE restore_staging_sessions SET state = ?, error = ?, updated_at = ? WHERE id = ?")
        .bind(next)
        .bind(error)
        .bind(chrono::Utc::now().timestamp())
        .bind(session_id)
        .execute(&state.db)
        .await
        .map_err(|e| ApiError::internal(format!("restore session update failed: {e}")))?;
    Ok(())
}

fn parse_staging_row(row: &RestoreStagingRow, project_status: &str) -> StagedRestoreSessionResponse {
    StagedRestoreSessionResponse {
        session_id: row.id.clone(),
        state: row.state.clone(),
        project_id: row.project_id.clone(),
        project_status: project_status.to_string(),
        target_node_id: row.node_id.clone(),
        warnings: serde_json::from_str(&row.warnings_json).unwrap_or_default(),
        error: row.error.clone(),
        upload: None,
        created_at: row.created_at,
        updated_at: row.updated_at,
        expires_at: row.expires_at,
    }
}

/// POST /project-backup/projects/{id}/restore-sessions — create a staged agent restore.
#[utoipa::path(
    post,
    path = "/project-backup/projects/{id}/restore-sessions",
    request_body = StagedRestoreCreateRequest,
    description = "Create a staged restore session; the project keeps running until upload verification completes.",
    params(("id" = String, Path, description = "Project ID")),
    responses((status = 200, body = StagedRestoreSessionResponse), (status = 400, body = serde_json::Value)),
    tag = "project-backup",
    security(("session_auth" = []), ("backup_token" = []))
)]
pub async fn create_staged_restore(
    State(state): State<AppState>,
    Path(project_id): Path<String>,
    auth_session: AuthSession<PasswordBackend>,
    token: Option<Extension<TokenContext>>,
    Json(payload): Json<StagedRestoreCreateRequest>,
) -> Result<Json<StagedRestoreSessionResponse>, ApiError> {
    let user_id = caller_user_id(&auth_session, token).await?;
    expire_stale_staging_sessions(&state).await;
    let project = sqlx::query_as::<_, Project>("SELECT * FROM projects WHERE id = ? AND user_id = ?")
        .bind(&project_id)
        .bind(&user_id)
        .fetch_optional(&state.db)
        .await?
        .ok_or_else(|| ApiError::not_found(format!("project '{project_id}' not found")))?;
    let node_id = project.node_id.clone().unwrap_or_else(|| "local".to_string());
    if node_id == "local" {
        return Err(ApiError::bad_request("staged restore requires a remote agent target"));
    }
    if payload.mode != "replace_existing" {
        return Err(ApiError::bad_request("only replace_existing staged restores are supported"));
    }
    if !restore_status_allowed(&project.status) {
        return Err(ApiError::conflict(format!("project is {} — wait for it to settle", project.status)));
    }
    ensure_project_not_staged(&state, &project.id).await?;
    let options = restore_options(
        payload.include_files,
        payload.include_env,
        payload.include_volumes,
        payload.include_images,
        payload.include_config,
    )?;
    let warnings =
        validate_restore_manifest(&state, &project, &payload.manifest, payload.allow_project_mismatch).await?;
    if payload.manifest_sha256.is_empty() || payload.bundle_sha256.is_empty() || payload.bundle_size == 0 {
        return Err(ApiError::bad_request("bundle hash and size are required"));
    }

    let now = chrono::Utc::now().timestamp();
    let ttl_seconds = payload.ttl_seconds.unwrap_or(STAGING_TTL_SECONDS as u64).clamp(60, STAGING_TTL_SECONDS as u64);
    let ttl = ttl_seconds as i64;
    let session_id = uuid::Uuid::new_v4().to_string();
    let upload =
        mint_agent_token_raw(&state, &node_id, vec![project.id.clone()], ttl_seconds, false, false, true).await?;
    if !upload.allow_stage {
        return Err(ApiError::new(StatusCode::NOT_IMPLEMENTED, "target agent does not support staged restore"));
    }
    let manifest_json = serde_json::to_string(&payload.manifest)
        .map_err(|e| ApiError::internal(format!("manifest encoding failed: {e}")))?;
    let options_json =
        serde_json::to_string(&options).map_err(|e| ApiError::internal(format!("options encoding failed: {e}")))?;
    let warnings_json =
        serde_json::to_string(&warnings).map_err(|e| ApiError::internal(format!("warnings encoding failed: {e}")))?;
    sqlx::query(
        "INSERT INTO restore_staging_sessions \
         (id, project_id, user_id, node_id, state, manifest_json, manifest_sha256, options_json, include_config, \
          start_after, allow_project_mismatch, expected_bundle_sha256, expected_size_bytes, warnings_json, \
          created_at, updated_at, expires_at) \
         VALUES (?, ?, ?, ?, 'staging', ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&session_id)
    .bind(&project.id)
    .bind(&user_id)
    .bind(&node_id)
    .bind(&manifest_json)
    .bind(&payload.manifest_sha256)
    .bind(&options_json)
    .bind(payload.include_config)
    .bind(payload.start_after)
    .bind(payload.allow_project_mismatch)
    .bind(&payload.bundle_sha256)
    .bind(payload.bundle_size as i64)
    .bind(&warnings_json)
    .bind(now)
    .bind(now)
    .bind(now + ttl)
    .execute(&state.db)
    .await
    .map_err(|e| ApiError::internal(format!("restore session create failed: {e}")))?;

    let response = StagedRestoreSessionResponse {
        session_id,
        state: "staging".to_string(),
        project_id: project.id,
        project_status: project.status.to_string(),
        target_node_id: node_id,
        warnings,
        error: None,
        upload: Some(StagedRestoreUpload {
            token: upload.token,
            endpoint: upload.endpoint,
            ca_cert_pem: upload.ca_cert_pem,
            expires_at: upload.expires_at,
            allow_stage: upload.allow_stage,
        }),
        created_at: now,
        updated_at: now,
        expires_at: now + ttl,
    };
    Ok(Json(response))
}

/// GET /project-backup/restore-sessions/{session_id} — staged restore state.
#[utoipa::path(
    get,
    path = "/project-backup/restore-sessions/{session_id}",
    responses((status = 200, body = StagedRestoreSessionResponse), (status = 404, body = serde_json::Value)),
    tag = "project-backup",
    security(("session_auth" = []), ("backup_token" = []))
)]
pub async fn get_staged_restore(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
    auth_session: AuthSession<PasswordBackend>,
    token: Option<Extension<TokenContext>>,
) -> Result<Json<StagedRestoreSessionResponse>, ApiError> {
    let user_id = caller_user_id(&auth_session, token).await?;
    expire_stale_staging_sessions(&state).await;
    let row = load_staging_session(&state, &session_id, &user_id).await?;
    let project_status: Option<ProjectStatus> = sqlx::query_scalar("SELECT status FROM projects WHERE id = ?")
        .bind(&row.project_id)
        .fetch_optional(&state.db)
        .await?;
    let mut response = parse_staging_row(
        &row,
        project_status.as_ref().map(|status| status.to_string()).as_deref().unwrap_or("deleted"),
    );
    if row.state == "applying" {
        let (job_id, job_token, node_id) =
            (row.apply_job_id.clone(), row.apply_status_token.clone(), row.node_id.clone());
        if let (Some(job_id), Some(job_token)) = (job_id, job_token) {
            resume_staged_apply_monitor(&state, &row, &node_id, &job_id, &job_token);
            response.state = "applying".to_string();
        }
    }
    Ok(Json(response))
}

/// DELETE /project-backup/restore-sessions/{session_id} — clean an unapplied staged restore.
#[utoipa::path(
    delete,
    path = "/project-backup/restore-sessions/{session_id}",
    params(("session_id" = String, Path, description = "Restore session ID")),
    responses((status = 200, body = serde_json::Value), (status = 404, body = serde_json::Value)),
    tag = "project-backup",
    security(("session_auth" = []), ("backup_token" = []))
)]
pub async fn delete_staged_restore(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
    auth_session: AuthSession<PasswordBackend>,
    token: Option<Extension<TokenContext>>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let user_id = caller_user_id(&auth_session, token).await?;
    let row = load_staging_session(&state, &session_id, &user_id).await?;
    if !matches!(row.state.as_str(), "staging" | "staged") {
        return Err(ApiError::conflict("staged restore has already started applying"));
    }
    if let (Some(job_id), Some(job_token)) = (&row.stage_job_id, &row.stage_status_token) {
        delete_agent_staged_artifact(&state, &row.node_id, job_id, job_token).await;
    }
    set_staging_state(&state, &session_id, "cancelled", None).await?;
    Ok(Json(json!({ "session_id": session_id, "state": "cancelled" })))
}

/// POST /project-backup/restore-sessions/{session_id}/upload-complete — verify and apply.
#[utoipa::path(
    post,
    path = "/project-backup/restore-sessions/{session_id}/upload-complete",
    request_body = StagedRestoreUploadCompleteRequest,
    params(("session_id" = String, Path, description = "Restore session ID")),
    responses((status = 200, body = StagedRestoreSessionResponse), (status = 400, body = serde_json::Value)),
    tag = "project-backup",
    security(("session_auth" = []), ("backup_token" = []))
)]
pub async fn complete_staged_upload(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
    auth_session: AuthSession<PasswordBackend>,
    token: Option<Extension<TokenContext>>,
    Json(payload): Json<StagedRestoreUploadCompleteRequest>,
) -> Result<Json<StagedRestoreSessionResponse>, ApiError> {
    let user_id = caller_user_id(&auth_session, token).await?;
    let mut row = load_staging_session(&state, &session_id, &user_id).await?;
    if row.state != "staging" {
        return Err(ApiError::conflict(format!("restore session is {}", row.state)));
    }
    if chrono::Utc::now().timestamp() > row.expires_at {
        set_staging_state(&state, &session_id, "failed", Some("staging session expired")).await?;
        return Err(ApiError::conflict("staging session expired"));
    }
    if payload.bundle_sha256 != row.expected_bundle_sha256 || payload.size_bytes as i64 != row.expected_size_bytes {
        set_staging_state(&state, &session_id, "failed", Some("uploaded bundle hash/size mismatch")).await?;
        return Err(ApiError::bad_request("uploaded bundle hash/size mismatch"));
    }

    let client = crate::nodes::client::get_node_client(&state.node_clients, &row.node_id)?;
    let endpoint = agent_backup_endpoint(&state, &row.node_id).await?;
    let status_url = format!("{endpoint}/imports/stage/{}", payload.stage_job_id);
    let response = client
        .get(&status_url)
        .header("x-l8b-job-token", &payload.stage_status_token)
        .timeout(LIFECYCLE_TIMEOUT)
        .send()
        .await
        .map_err(|e| ApiError::bad_gateway(format!("staged status request failed: {e}")))?;
    let status = response.status();
    let body = response.text().await.unwrap_or_default();
    if !status.is_success() {
        set_staging_state(&state, &session_id, "failed", Some("staged bundle verification failed")).await?;
        return Err(ApiError::bad_gateway(format!(
            "staged status failed ({status}): {}",
            litebin_common::error::error_message(&body)
        )));
    }
    let staged: AgentStagedStatus = serde_json::from_str(&body)
        .map_err(|e| ApiError::bad_gateway(format!("invalid staged status response: {e}")))?;
    let expected_manifest: ExportManifest = serde_json::from_str(&row.manifest_json)
        .map_err(|e| ApiError::internal(format!("stored manifest decode failed: {e}")))?;
    if staged.state != "staged"
        || staged.session_id != session_id
        || staged.project_id != row.project_id
        || staged.old_project_id != expected_manifest.project.id
        || staged.manifest_sha256 != row.manifest_sha256
        || staged.bundle_sha256 != payload.bundle_sha256
        || staged.size_bytes != payload.size_bytes
    {
        set_staging_state(&state, &session_id, "failed", Some("agent staged bundle verification failed")).await?;
        return Err(ApiError::bad_request("agent staged bundle verification failed"));
    }

    let project = sqlx::query_as::<_, Project>("SELECT * FROM projects WHERE id = ?")
        .bind(&row.project_id)
        .fetch_optional(&state.db)
        .await?
        .ok_or_else(|| ApiError::not_found("restore target project not found"))?;
    if !restore_status_allowed(&project.status) {
        set_staging_state(&state, &session_id, "failed", Some("project changed during staging")).await?;
        return Err(ApiError::conflict(format!("project is {} — staged restore cannot start", project.status)));
    }
    let was_running = matches!(project.status, ProjectStatus::Running | ProjectStatus::Degraded);
    crate::routes::deploy::logs::clear_deploy_logs(&state, &project.id);
    crate::routes::deploy::logs::push_deploy_log(&state, &project.id, "staged restore bundle verified");

    set_staging_state(&state, &session_id, "stopping", None).await?;
    sqlx::query("UPDATE restore_staging_sessions SET stage_job_id = ?, stage_status_token = ?, was_running = ?, updated_at = ? WHERE id = ?")
        .bind(&payload.stage_job_id)
        .bind(&payload.stage_status_token)
        .bind(was_running)
        .bind(chrono::Utc::now().timestamp())
        .bind(&session_id)
        .execute(&state.db)
        .await
        .map_err(|e| ApiError::internal(format!("restore session update failed: {e}")))?;
    row.stage_job_id = Some(payload.stage_job_id.clone());
    row.stage_status_token = Some(payload.stage_status_token.clone());
    row.was_running = was_running;
    if let Err(error) = stop_project_for_restore(&state, &project.id, &row.node_id).await {
        set_staging_state(&state, &session_id, "failed", Some(error.message())).await?;
        let _ =
            status::transition(&state.db, &project.id, ProjectStatus::Stopped, &ProjectUpdateFields::default(), None)
                .await;
        return Err(error);
    }

    let apply_token =
        mint_agent_token_raw(&state, &row.node_id, vec![row.project_id.clone()], 3600, true, true, false).await?;
    if !apply_token.allow_replace {
        set_staging_state(&state, &session_id, "failed", Some("target agent does not support staged apply")).await?;
        let _ =
            status::transition(&state.db, &project.id, ProjectStatus::Stopped, &ProjectUpdateFields::default(), None)
                .await;
        crate::routes::manage::helpers::sync_caddy(&state).await;
        return Err(ApiError::new(StatusCode::NOT_IMPLEMENTED, "target agent does not support staged restore"));
    }

    let options: RestoreOptions = serde_json::from_str(&row.options_json)
        .map_err(|e| ApiError::internal(format!("restore options decode failed: {e}")))?;
    let manifest: ExportManifest = serde_json::from_str(&row.manifest_json)
        .map_err(|e| ApiError::internal(format!("stored manifest decode failed: {e}")))?;
    let apply_url = format!("{endpoint}/imports/stage/{}/apply", payload.stage_job_id);
    let query = [
        ("project_id", row.project_id.clone()),
        ("old_project_id", manifest.project.id.clone()),
        ("include_files", options.include_files.to_string()),
        ("include_env", options.include_env.to_string()),
        ("include_volumes", options.include_volumes.to_string()),
        ("include_images", options.include_images.to_string()),
        ("include_config", options.include_config.to_string()),
        ("allow_project_mismatch", row.allow_project_mismatch.to_string()),
        ("session_id", session_id.clone()),
        ("bundle_size", payload.size_bytes.to_string()),
    ];
    let response = client
        .post(&apply_url)
        .query(&query)
        .header("x-l8b-backup-token", &apply_token.token)
        .header("x-l8b-job-token", &payload.stage_status_token)
        .timeout(LIFECYCLE_TIMEOUT)
        .send()
        .await
        .map_err(|e| ApiError::bad_gateway(format!("staged apply request failed: {e}")))?;
    let apply_status = response.status();
    let apply_body = response.text().await.unwrap_or_default();
    if !apply_status.is_success() {
        set_staging_state(&state, &session_id, "failed", Some("agent staged apply rejected")).await?;
        let _ =
            status::transition(&state.db, &project.id, ProjectStatus::Stopped, &ProjectUpdateFields::default(), None)
                .await;
        crate::routes::manage::helpers::sync_caddy(&state).await;
        return Err(ApiError::bad_gateway(format!(
            "staged apply failed ({apply_status}): {}",
            litebin_common::error::error_message(&apply_body)
        )));
    }
    let start: AgentImportStart = serde_json::from_str(&apply_body)
        .map_err(|e| ApiError::bad_gateway(format!("invalid staged apply response: {e}")))?;
    set_staging_state(&state, &session_id, "applying", None).await?;
    sqlx::query(
        "UPDATE restore_staging_sessions SET apply_job_id = ?, apply_status_token = ?, updated_at = ? WHERE id = ?",
    )
    .bind(&start.job_id)
    .bind(&start.status_token)
    .bind(chrono::Utc::now().timestamp())
    .bind(&session_id)
    .execute(&state.db)
    .await
    .map_err(|e| ApiError::internal(format!("restore session update failed: {e}")))?;
    resume_staged_apply_monitor(&state, &row, &row.node_id, &start.job_id.clone(), &start.status_token.clone());

    let project_status: Option<ProjectStatus> = sqlx::query_scalar("SELECT status FROM projects WHERE id = ?")
        .bind(&row.project_id)
        .fetch_optional(&state.db)
        .await?;
    let mut response = parse_staging_row(
        &row,
        project_status.as_ref().map(|status| status.to_string()).as_deref().unwrap_or("importing"),
    );
    response.state = "applying".to_string();
    Ok(Json(response))
}

fn resume_staged_apply_monitor(
    state: &AppState,
    row: &RestoreStagingRow,
    node_id: &str,
    apply_job_id: &str,
    apply_status_token: &str,
) {
    // One monitor per session; polls while `applying` reuse the live task.
    if !claim_apply_monitor(&row.id) {
        return;
    }
    let state = state.clone();
    let session_id = row.id.clone();
    let project_id = row.project_id.clone();
    let node_id = node_id.to_string();
    let manifest_json = row.manifest_json.clone();
    let include_config = row.include_config;
    let start_after = row.start_after;
    let was_running = row.was_running;
    let stage_job_id = row.stage_job_id.clone();
    let stage_status_token = row.stage_status_token.clone();
    let apply_job_id = apply_job_id.to_string();
    let apply_status_token = apply_status_token.to_string();
    tokio::spawn(async move {
        if let Err(error) = monitor_staged_apply(
            &state,
            &session_id,
            &project_id,
            &node_id,
            &apply_job_id,
            &apply_status_token,
            stage_job_id.as_deref(),
            stage_status_token.as_deref(),
            &manifest_json,
            include_config,
            start_after,
            was_running,
        )
        .await
        {
            tracing::error!(session = %session_id, project = %project_id, error = %error, "staged restore monitor failed");
        }
        release_apply_monitor(&session_id);
    });
}

static APPLY_MONITOR_CLAIMS: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(|| Mutex::new(HashSet::new()));

pub(crate) fn claim_apply_monitor(session_id: &str) -> bool {
    let mut claims = match APPLY_MONITOR_CLAIMS.lock() {
        Ok(claims) => claims,
        Err(poisoned) => poisoned.into_inner(),
    };
    claims.insert(session_id.to_string())
}

pub(crate) fn release_apply_monitor(session_id: &str) {
    let mut claims = match APPLY_MONITOR_CLAIMS.lock() {
        Ok(claims) => claims,
        Err(poisoned) => poisoned.into_inner(),
    };
    claims.remove(session_id);
}

#[allow(clippy::too_many_arguments)]
async fn monitor_staged_apply(
    state: &AppState,
    session_id: &str,
    project_id: &str,
    node_id: &str,
    apply_job_id: &str,
    apply_status_token: &str,
    stage_job_id: Option<&str>,
    stage_status_token: Option<&str>,
    manifest_json: &str,
    include_config: bool,
    start_after: bool,
    was_running: bool,
) -> anyhow::Result<()> {
    let logs = crate::routes::deploy::logs::push_deploy_log;
    let client = crate::nodes::client::get_node_client(&state.node_clients, node_id)?;
    let endpoint = agent_backup_endpoint(state, node_id).await.map_err(|e| anyhow::anyhow!("{}", e.message()))?;
    let status_url = format!("{endpoint}/imports/stage/{apply_job_id}");
    let deadline = tokio::time::Instant::now() + IMAGE_STREAM_TIMEOUT;
    let job = loop {
        let response = client
            .get(&status_url)
            .header("x-l8b-job-token", apply_status_token)
            .timeout(LIFECYCLE_TIMEOUT)
            .send()
            .await
            .map_err(|e| anyhow::anyhow!("staged apply status failed: {e}"))?;
        if !response.status().is_success() {
            let code = response.status();
            let body = response.text().await.unwrap_or_default();
            anyhow::bail!("staged apply status failed ({code}): {}", litebin_common::error::error_message(&body));
        }
        let job: AgentStagedStatus =
            response.json().await.map_err(|e| anyhow::anyhow!("invalid staged apply status: {e}"))?;
        match job.state.as_str() {
            "completed" => break job,
            "failed" => {
                let rolled_back = job.rolled_back.unwrap_or(true);
                logs(
                    state,
                    project_id,
                    &format!("restore failed: {}", job.error.clone().unwrap_or_else(|| "staged apply failed".into())),
                );
                set_staging_state(state, session_id, "failed", Some("staged apply failed"))
                    .await
                    .map_err(|error| anyhow::anyhow!("{}", error.message()))?;
                if rolled_back {
                    status::transition(
                        &state.db,
                        project_id,
                        ProjectStatus::Stopped,
                        &ProjectUpdateFields::default(),
                        None,
                    )
                    .await?;
                    if was_running {
                        logs(state, project_id, "restoring previous project state after failed staged restore");
                        let _ = start_project(
                            axum::extract::State(state.clone()),
                            axum::extract::Path(project_id.to_string()),
                        )
                        .await;
                    }
                } else {
                    status::transition(
                        &state.db,
                        project_id,
                        ProjectStatus::Error,
                        &ProjectUpdateFields::default(),
                        None,
                    )
                    .await?;
                }
                anyhow::bail!(job.error.unwrap_or_else(|| "staged apply failed".to_string()));
            }
            _ => {
                if tokio::time::Instant::now() >= deadline {
                    set_staging_state(state, session_id, "failed", Some("staged apply timed out"))
                        .await
                        .map_err(|error| anyhow::anyhow!("{}", error.message()))?;
                    anyhow::bail!("staged apply timed out");
                }
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            }
        }
    };
    if let (Some(stage_job), Some(stage_token)) = (stage_job_id, stage_status_token) {
        delete_agent_staged_artifact(state, node_id, stage_job, stage_token).await;
    }
    let _ = client
        .delete(&status_url)
        .header("x-l8b-job-token", apply_status_token)
        .timeout(LIFECYCLE_TIMEOUT)
        .send()
        .await;

    set_staging_state(state, session_id, "finalizing", None)
        .await
        .map_err(|error| anyhow::anyhow!("{}", error.message()))?;
    let manifest: ExportManifest =
        serde_json::from_str(manifest_json).map_err(|e| anyhow::anyhow!("stored manifest decode failed: {e}"))?;
    let finalize = ExistingRestoreFinalizeRequest {
        start_after,
        image_repoints: job.image_repoints,
        include_config,
        manifest: Some(manifest),
    };
    let outcome = finalize_existing_restore_agent(state, project_id, finalize)
        .await
        .map_err(|error| anyhow::anyhow!("{}", error.message()));
    match outcome {
        Ok(_) => {
            set_staging_state(state, session_id, "completed", None)
                .await
                .map_err(|error| anyhow::anyhow!("{}", error.message()))?;
            logs(state, project_id, "staged restore complete");
            Ok(())
        }
        Err(error) => {
            logs(state, project_id, &format!("restore failed: {error}"));
            set_staging_state(state, session_id, "failed", Some(&error.to_string()))
                .await
                .map_err(|set_error| anyhow::anyhow!("{}", set_error.message()))?;
            let _ = status::transition(
                &state.db,
                project_id,
                ProjectStatus::Stopped,
                &ProjectUpdateFields::default(),
                None,
            )
            .await;
            Err(error)
        }
    }
}
