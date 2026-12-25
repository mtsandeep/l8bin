use std::collections::HashSet;
use std::sync::{LazyLock, Mutex};

use axum::{
    Extension, Json,
    extract::{Path, State},
    http::HeaderMap,
};
use axum_login::AuthSession;
use dashmap::DashMap;

use crate::AppState;
use crate::auth::backend::PasswordBackend;
use crate::auth::guard::TokenContext;
use litebin_common::docker::{RusticBackupImagesSpec, RusticBackupSpec, validate_image_refs};
use litebin_common::error::ApiError;

use super::caller_user_id;
use super::staged_restore::ensure_project_not_staged;
use super::types::{LocalBackupJobStartResponse, LocalBackupJobStatus, LocalBackupRequest, LocalBackupResponse};

const JOB_TOKEN_HEADER: &str = "x-l8b-job-token";
const JOB_RETENTION_SECONDS: i64 = 24 * 60 * 60;

#[derive(Debug, Clone)]
struct LocalBackupJobEntry {
    job: LocalBackupJobStatus,
    status_token: String,
    finished_at: Option<i64>,
}

static LOCAL_JOBS: LazyLock<DashMap<String, LocalBackupJobEntry>> = LazyLock::new(DashMap::new);

fn prune_expired_local_jobs(now: i64) {
    LOCAL_JOBS.retain(|_, entry| entry.finished_at.map(|f| f + JOB_RETENTION_SECONDS > now).unwrap_or(true));
}

fn validate_backup_target(repository: &str, password: &str) -> Result<(String, String), ApiError> {
    let repository = repository.trim().to_string();
    if repository.is_empty() || repository.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err(ApiError::bad_request("repository must be a non-empty repository URL without whitespace"));
    }
    if !(repository.starts_with("rest:") || repository.starts_with("sftp:")) {
        return Err(ApiError::bad_request("repository must use the rest: or sftp: backend"));
    }
    if password.is_empty() {
        return Err(ApiError::bad_request("password is required"));
    }
    Ok((repository, password.to_string()))
}

static ACTIVE_LOCAL_BACKUPS: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(|| Mutex::new(HashSet::new()));

struct ActiveLocalBackupGuard(String);

impl Drop for ActiveLocalBackupGuard {
    fn drop(&mut self) {
        let mut active = match ACTIVE_LOCAL_BACKUPS.lock() {
            Ok(active) => active,
            Err(poisoned) => poisoned.into_inner(),
        };
        active.remove(&self.0);
    }
}

fn claim_local_backup(project_id: &str) -> Option<ActiveLocalBackupGuard> {
    let mut active = match ACTIVE_LOCAL_BACKUPS.lock() {
        Ok(active) => active,
        Err(poisoned) => poisoned.into_inner(),
    };
    active.insert(project_id.to_string()).then(|| ActiveLocalBackupGuard(project_id.to_string()))
}

pub(crate) fn has_active_local_backup() -> bool {
    let active = match ACTIVE_LOCAL_BACKUPS.lock() {
        Ok(active) => active,
        Err(poisoned) => poisoned.into_inner(),
    };
    !active.is_empty()
}

struct PreparedLocalBackup {
    project_id: String,
    repository: String,
    password: String,
    image_refs: Vec<String>,
    spec: RusticBackupSpec,
    guard: ActiveLocalBackupGuard,
}

async fn prepare_local_backup(
    state: &AppState,
    user_id: &str,
    payload: LocalBackupRequest,
) -> Result<PreparedLocalBackup, ApiError> {
    let (repository, password) = validate_backup_target(&payload.repository, &payload.password)?;
    let row: Option<(String, Option<String>)> =
        sqlx::query_as("SELECT id, node_id FROM projects WHERE id = ? AND user_id = ?")
            .bind(&payload.project_id)
            .bind(user_id)
            .fetch_optional(&state.db)
            .await?;
    let Some((project_id, node_id)) = row else {
        return Err(ApiError::not_found(format!("project '{}' not found", payload.project_id)));
    };
    if node_id.as_deref().unwrap_or("local") != "local" {
        return Err(ApiError::bad_request("project is not on the local node"));
    }
    ensure_project_not_staged(state, &project_id).await?;
    let guard = claim_local_backup(&project_id)
        .ok_or_else(|| ApiError::conflict(format!("backup already running for project '{project_id}'")))?;
    let volumes: Vec<String> =
        sqlx::query_scalar("SELECT volume_name FROM project_volumes WHERE project_id = ? ORDER BY rowid")
            .bind(&project_id)
            .fetch_all(&state.db)
            .await?;
    let mut tags = vec![format!("litebin:project={project_id}"), "litebin:node=local".to_string()];
    for tag in payload.tags {
        let tag = tag.trim();
        if !tag.is_empty() && tag.len() <= 200 && tag.chars().all(|c| c.is_ascii_alphanumeric() || ":._-/".contains(c))
        {
            tags.push(tag.to_string());
        }
    }
    let image_refs = validate_image_refs(&payload.image_refs).map_err(|e| ApiError::bad_request(e.to_string()))?;
    let spec = RusticBackupSpec {
        project_id: project_id.clone(),
        named_volumes: volumes,
        repository: repository.clone(),
        password: password.clone(),
        tags,
        initialize_repo: payload.initialize_repo,
        include_env: payload.include_env,
    };
    Ok(PreparedLocalBackup { project_id, repository, password, image_refs, spec, guard })
}

async fn execute_local_backup(
    state: &AppState,
    project_id: &str,
    repository: &str,
    password: &str,
    image_refs: &[String],
    spec: &RusticBackupSpec,
) -> Result<LocalBackupResponse, anyhow::Error> {
    let result = state.docker.rustic_backup_project(spec).await?;
    let images = if image_refs.is_empty() {
        litebin_common::docker::remove_project_image_cache(project_id);
        None
    } else {
        Some(
            state
                .docker
                .rustic_backup_images(&RusticBackupImagesSpec {
                    parent_snapshot_id: result.snapshot_id.clone(),
                    project_id: project_id.to_string(),
                    image_refs: image_refs.to_vec(),
                    repository: repository.to_string(),
                    password: password.to_string(),
                })
                .await?,
        )
    };
    let _ = sqlx::query("UPDATE nodes SET backup_capable = 1 WHERE id = 'local'").execute(&state.db).await;
    Ok(LocalBackupResponse {
        snapshot_id: result.snapshot_id,
        data_added_packed: result.data_added_packed,
        images_snapshot_id: images.as_ref().map(|images| images.images_snapshot_id.clone()),
        captured_images: images.as_ref().map(|images| images.captured_images.clone()).unwrap_or_default(),
        captured_new: images.as_ref().map(|images| images.captured_new),
        cached_reused: images.as_ref().map(|images| images.cached_reused),
    })
}

#[utoipa::path(
    post,
    path = "/project-backup/local/backup",
    request_body = LocalBackupRequest,
    description = "Run a rustic backup of a local-node project into the given repository.",
    responses((status = 200, body = LocalBackupResponse)),
    tag = "project-backup",
    security(("session_auth" = []), ("backup_token" = []))
)]
pub async fn local_backup(
    State(state): State<AppState>,
    auth_session: AuthSession<PasswordBackend>,
    token: Option<Extension<TokenContext>>,
    Json(payload): Json<LocalBackupRequest>,
) -> Result<Json<LocalBackupResponse>, ApiError> {
    let user_id = caller_user_id(&auth_session, token).await?;
    let prepared = prepare_local_backup(&state, &user_id, payload).await?;
    let response = execute_local_backup(
        &state,
        &prepared.project_id,
        &prepared.repository,
        &prepared.password,
        &prepared.image_refs,
        &prepared.spec,
    )
    .await
    .map_err(|error| ApiError::internal(format!("rustic backup failed: {error}")))?;
    Ok(Json(response))
}

#[utoipa::path(
    post,
    path = "/project-backup/local/jobs",
    request_body = LocalBackupRequest,
    description = "Start an asynchronous rustic backup job for a local-node project.",
    responses((status = 200, body = LocalBackupJobStartResponse)),
    tag = "project-backup",
    security(("session_auth" = []), ("backup_token" = []))
)]
pub async fn start_local_backup_job(
    State(state): State<AppState>,
    auth_session: AuthSession<PasswordBackend>,
    token: Option<Extension<TokenContext>>,
    Json(payload): Json<LocalBackupRequest>,
) -> Result<Json<LocalBackupJobStartResponse>, ApiError> {
    let user_id = caller_user_id(&auth_session, token).await?;
    let prepared = prepare_local_backup(&state, &user_id, payload).await?;
    let now = chrono::Utc::now().timestamp();
    prune_expired_local_jobs(now);

    let job_id = hex::encode(rand::random::<[u8; 16]>());
    let status_token = hex::encode(rand::random::<[u8; 32]>());
    LOCAL_JOBS.insert(
        job_id.clone(),
        LocalBackupJobEntry {
            job: LocalBackupJobStatus {
                job_id: job_id.clone(),
                status: "running".to_string(),
                snapshot_id: None,
                data_added_packed: None,
                images_snapshot_id: None,
                captured_images: Vec::new(),
                captured_new: None,
                cached_reused: None,
                error: None,
                created_at: now,
                updated_at: now,
            },
            status_token: status_token.clone(),
            finished_at: None,
        },
    );

    let job_id_task = job_id.clone();
    tokio::spawn(async move {
        let _guard = prepared.guard;
        let outcome = execute_local_backup(
            &state,
            &prepared.project_id,
            &prepared.repository,
            &prepared.password,
            &prepared.image_refs,
            &prepared.spec,
        )
        .await;
        let finished = chrono::Utc::now().timestamp();
        if let Some(mut entry) = LOCAL_JOBS.get_mut(&job_id_task) {
            entry.job.updated_at = finished;
            entry.finished_at = Some(finished);
            match outcome {
                Ok(res) => {
                    entry.job.status = "success".to_string();
                    entry.job.snapshot_id = Some(res.snapshot_id);
                    entry.job.data_added_packed = res.data_added_packed;
                    entry.job.images_snapshot_id = res.images_snapshot_id;
                    entry.job.captured_images = res.captured_images;
                    entry.job.captured_new = res.captured_new;
                    entry.job.cached_reused = res.cached_reused;
                }
                Err(error) => {
                    entry.job.status = "failed".to_string();
                    entry.job.error = Some(error.to_string());
                }
            }
        }
    });

    Ok(Json(LocalBackupJobStartResponse { job_id, status_token }))
}

#[utoipa::path(
    get,
    path = "/project-backup/local/jobs/{job_id}",
    params(("job_id" = String, Path, description = "Local backup job ID")),
    responses((status = 200, body = LocalBackupJobStatus), (status = 404, body = serde_json::Value)),
    tag = "project-backup",
    security(("session_auth" = []), ("backup_token" = []))
)]
pub async fn local_backup_job_status(
    Path(job_id): Path<String>,
    headers: HeaderMap,
) -> Result<Json<LocalBackupJobStatus>, ApiError> {
    let token = headers
        .get(JOB_TOKEN_HEADER)
        .and_then(|v| v.to_str().ok())
        .filter(|v| !v.is_empty())
        .ok_or_else(|| ApiError::unauthorized("job token required"))?;
    prune_expired_local_jobs(chrono::Utc::now().timestamp());
    let entry = LOCAL_JOBS.get(&job_id).ok_or_else(|| ApiError::not_found("backup job not found"))?;
    if entry.status_token != token {
        return Err(ApiError::unauthorized("invalid backup job token"));
    }
    Ok(Json(entry.job.clone()))
}
