use std::collections::HashSet;
use std::sync::LazyLock;

use axum::{
    Json,
    extract::{Path, State},
    http::HeaderMap,
};
use dashmap::DashMap;
use litebin_common::agent_api::{BACKUP_TOKEN_HEADER, MintBackupTokenRequest, MintBackupTokenResponse};
use litebin_common::docker::{RusticBackupImagesSpec, RusticBackupSpec, RusticCapturedImage, validate_image_refs};
use litebin_common::error::ApiError;
use serde::{Deserialize, Serialize};

use crate::AgentState;

pub(crate) const JOB_TOKEN_HEADER: &str = "x-l8b-job-token";
const JOB_RETENTION_SECONDS: i64 = 24 * 60 * 60;

#[derive(Debug, Clone)]
pub struct BackupToken {
    pub project_ids: HashSet<String>,
    pub expires_at: i64,
    pub allow_import: bool,
    pub allow_replace: bool,
    pub allow_stage: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BackupJobRequest {
    pub project_id: String,
    pub repository: String,
    pub password: String,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub named_volumes: Vec<String>,
    #[serde(default)]
    pub initialize_repo: bool,
    /// Include top-level project `.env*` files (default true).
    #[serde(default = "default_true")]
    pub include_env: bool,
    /// Uploaded (`sha256:`) images to capture into a companion snapshot.
    #[serde(default)]
    pub image_refs: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct BackupJobStartResponse {
    pub job_id: String,
    pub status_token: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct BackupJobStatus {
    pub job_id: String,
    pub status: String,
    pub snapshot_id: Option<String>,
    pub data_added_packed: Option<u64>,
    pub images_snapshot_id: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub captured_images: Vec<RusticCapturedImage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub captured_new: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cached_reused: Option<usize>,
    pub error: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone)]
struct BackupJobEntry {
    job: BackupJobStatus,
    status_token: String,
    finished_at: Option<i64>,
}

static TOKENS: LazyLock<DashMap<String, BackupToken>> = LazyLock::new(DashMap::new);
static JOBS: LazyLock<DashMap<String, BackupJobEntry>> = LazyLock::new(DashMap::new);
static ACTIVE_BACKUPS: LazyLock<DashMap<String, ()>> = LazyLock::new(DashMap::new);

struct ActiveBackupGuard(String);

impl Drop for ActiveBackupGuard {
    fn drop(&mut self) {
        ACTIVE_BACKUPS.remove(&self.0);
    }
}

fn prune_expired(now: i64) {
    TOKENS.retain(|_, value| value.expires_at > now);
    JOBS.retain(|_, entry| entry.finished_at.map(|finished| finished + JOB_RETENTION_SECONDS > now).unwrap_or(true));
}

pub(crate) fn safe_project_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id != "."
        && id != ".."
        && id.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        && !id.contains("..")
}

fn default_true() -> bool {
    true
}

fn validate_job_request(req: &BackupJobRequest) -> Result<(), ApiError> {
    if !safe_project_id(&req.project_id) {
        return Err(ApiError::bad_request("invalid project_id"));
    }
    if req.repository.is_empty() || req.repository.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err(ApiError::bad_request("repository must be a non-empty URL without whitespace"));
    }
    if !(req.repository.starts_with("rest:") || req.repository.starts_with("sftp:")) {
        return Err(ApiError::bad_request("repository must use the rest: or sftp: backend"));
    }
    if req.password.is_empty() {
        return Err(ApiError::bad_request("password is required"));
    }
    for volume in &req.named_volumes {
        if volume.is_empty()
            || volume.len() > 255
            || volume == "."
            || volume == ".."
            || !volume.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
        {
            return Err(ApiError::bad_request("invalid named volume"));
        }
    }
    validate_image_refs(&req.image_refs).map_err(|e| ApiError::bad_request(e.to_string()))?;
    Ok(())
}

pub(crate) fn read_header<'a>(headers: &'a HeaderMap, name: &str) -> Result<&'a str, ApiError> {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .filter(|value| !value.is_empty())
        .ok_or_else(|| ApiError::unauthorized("backup token required"))
}

/// POST /internal/mint-backup-token — mTLS-only mint of a short-lived backup token.
pub async fn mint_backup_token(
    Json(req): Json<MintBackupTokenRequest>,
) -> Result<Json<MintBackupTokenResponse>, ApiError> {
    let now = chrono::Utc::now().timestamp();
    prune_expired(now);
    let mut projects = HashSet::new();
    for id in req.project_ids {
        let id = id.trim();
        if !id.is_empty() {
            if !safe_project_id(id) {
                return Err(ApiError::bad_request("invalid project_id in token request"));
            }
            projects.insert(id.to_string());
        }
    }
    if projects.is_empty() {
        return Err(ApiError::bad_request("project_ids must contain at least one project"));
    }
    let ttl = if req.allow_stage {
        req.ttl_seconds.clamp(60, 24 * 60 * 60) as i64
    } else {
        req.ttl_seconds.clamp(60, 3600) as i64
    };
    let token = hex::encode(rand::random::<[u8; 32]>());
    let expires_at = now + ttl;
    TOKENS.insert(
        token.clone(),
        BackupToken {
            project_ids: projects,
            expires_at,
            allow_import: req.allow_import || req.allow_replace,
            allow_replace: req.allow_replace,
            allow_stage: req.allow_stage,
        },
    );
    Ok(Json(MintBackupTokenResponse {
        token,
        expires_at,
        allow_import: req.allow_import || req.allow_replace,
        allow_replace: req.allow_replace,
        allow_stage: req.allow_stage,
    }))
}

fn token_for_project(token: &str, project_id: &str) -> Result<BackupToken, ApiError> {
    let now = chrono::Utc::now().timestamp();
    prune_expired(now);
    let entry = TOKENS.get(token).ok_or_else(|| ApiError::unauthorized("invalid or expired backup token"))?;
    if !entry.project_ids.contains(project_id) {
        return Err(ApiError::forbidden("backup token is not valid for this project"));
    }
    Ok(entry.clone())
}

/// Validate a backup/export token and its project scope.
pub fn check_backup_token(token: &str, project_id: &str) -> Result<(), ApiError> {
    let entry = token_for_project(token, project_id)?;
    if entry.allow_import {
        return Err(ApiError::forbidden("import token cannot access backup endpoints"));
    }
    Ok(())
}

/// Validate an upload-only token for staged-import storage.
pub fn check_stage_token(token: &str, project_id: &str) -> Result<(), ApiError> {
    let entry = token_for_project(token, project_id)?;
    if !entry.allow_stage || entry.allow_import || entry.allow_replace {
        return Err(ApiError::forbidden("token is not valid for staged uploads"));
    }
    Ok(())
}

/// Validate a direct-import token and its project scope.
pub fn check_import_token(token: &str, project_id: &str) -> Result<(), ApiError> {
    let entry = token_for_project(token, project_id)?;
    if !entry.allow_import {
        return Err(ApiError::forbidden("backup token cannot access import endpoints"));
    }
    Ok(())
}

/// Validate an import token that may replace an existing project.
pub fn check_restore_token(token: &str, project_id: &str) -> Result<(), ApiError> {
    let entry = token_for_project(token, project_id)?;
    if !entry.allow_replace {
        return Err(ApiError::forbidden("import token cannot replace an existing project"));
    }
    Ok(())
}

/// POST /__l8b_backup/jobs — start an async Rustic backup for a scoped project.
pub async fn start_backup_job(
    State(state): State<AgentState>,
    headers: HeaderMap,
    Json(req): Json<BackupJobRequest>,
) -> Result<Json<BackupJobStartResponse>, ApiError> {
    let token = read_header(&headers, BACKUP_TOKEN_HEADER)?;
    check_backup_token(token, req.project_id.trim())?;
    validate_job_request(&req)?;
    let now = chrono::Utc::now().timestamp();
    prune_expired(now);

    if ACTIVE_BACKUPS.insert(req.project_id.clone(), ()).is_some() {
        return Err(ApiError::conflict(format!("backup already running for project '{}'", req.project_id)));
    }
    let active_guard = ActiveBackupGuard(req.project_id.clone());

    let job_id = hex::encode(rand::random::<[u8; 16]>());
    let status_token = hex::encode(rand::random::<[u8; 32]>());
    JOBS.insert(
        job_id.clone(),
        BackupJobEntry {
            job: BackupJobStatus {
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

    let mut tags = vec![format!("litebin:project={}", req.project_id), "litebin:node=agent".to_string()];
    for tag in req.tags {
        let tag = tag.trim();
        if !tag.is_empty() && tag.len() <= 200 && tag.chars().all(|c| c.is_ascii_alphanumeric() || ":._-/".contains(c))
        {
            tags.push(tag.to_string());
        }
    }
    let repository = req.repository.trim().to_string();
    let password = req.password.clone();
    let image_refs = validate_image_refs(&req.image_refs).map_err(|e| ApiError::bad_request(e.to_string()))?;
    let spec = RusticBackupSpec {
        project_id: req.project_id.clone(),
        named_volumes: req.named_volumes.clone(),
        repository: repository.clone(),
        password: password.clone(),
        tags,
        initialize_repo: req.initialize_repo,
        include_env: req.include_env,
    };
    let docker = state.docker.clone();
    let job_id_task = job_id.clone();
    tokio::spawn(async move {
        let _active_guard = active_guard;
        let outcome = async {
            let project = docker.rustic_backup_project(&spec).await?;
            let images = if image_refs.is_empty() {
                litebin_common::docker::remove_project_image_cache(&spec.project_id);
                None
            } else {
                Some(
                    docker
                        .rustic_backup_images(&RusticBackupImagesSpec {
                            parent_snapshot_id: project.snapshot_id.clone(),
                            project_id: spec.project_id.clone(),
                            image_refs,
                            repository,
                            password,
                        })
                        .await?,
                )
            };
            Ok::<_, anyhow::Error>((project, images))
        }
        .await;
        let finished = chrono::Utc::now().timestamp();
        if let Some(mut entry) = JOBS.get_mut(&job_id_task) {
            entry.job.updated_at = finished;
            entry.finished_at = Some(finished);
            match outcome {
                Ok((project, images)) => {
                    entry.job.status = "success".to_string();
                    entry.job.snapshot_id = Some(project.snapshot_id);
                    entry.job.data_added_packed = project.data_added_packed;
                    if let Some(images) = images {
                        entry.job.images_snapshot_id = Some(images.images_snapshot_id);
                        entry.job.captured_images = images.captured_images;
                        entry.job.captured_new = Some(images.captured_new);
                        entry.job.cached_reused = Some(images.cached_reused);
                        tracing::info!(
                            new = images.captured_new,
                            reused = images.cached_reused,
                            "image backup: captured new and reused cached uploaded images"
                        );
                    }
                }
                Err(error) => {
                    entry.job.status = "failed".to_string();
                    entry.job.error = Some(error.to_string());
                }
            }
        }
    });

    Ok(Json(BackupJobStartResponse { job_id, status_token }))
}

/// GET /__l8b_backup/jobs/{job_id} — poll job state with the returned status token.
pub async fn backup_job_status(
    Path(job_id): Path<String>,
    headers: HeaderMap,
) -> Result<Json<BackupJobStatus>, ApiError> {
    let token = read_header(&headers, JOB_TOKEN_HEADER)?;
    prune_expired(chrono::Utc::now().timestamp());
    let entry = JOBS.get(&job_id).ok_or_else(|| ApiError::not_found("backup job not found"))?;
    if entry.status_token != token {
        return Err(ApiError::unauthorized("invalid backup job token"));
    }
    Ok(Json(entry.job.clone()))
}

/// GET /internal/backup-cache — report disk usage of LiteBin-managed backup caches.
pub async fn get_backup_cache_usage() -> Result<Json<litebin_common::agent_api::BackupCacheUsage>, ApiError> {
    let usage = tokio::task::spawn_blocking(litebin_common::docker::backup_cache_usage)
        .await
        .map_err(|e| ApiError::internal(format!("cache usage task failed: {e}")))?;
    Ok(Json(usage))
}

/// POST /internal/backup-cache/clean — remove selected LiteBin-managed backup caches.
pub async fn clean_backup_cache(
    Json(req): Json<litebin_common::agent_api::BackupCacheCleanRequest>,
) -> Result<Json<litebin_common::agent_api::BackupCacheCleanResponse>, ApiError> {
    if !ACTIVE_BACKUPS.is_empty() {
        return Err(ApiError::conflict("a backup job is currently running on this node; try again when it finishes"));
    }
    let result = tokio::task::spawn_blocking(move || litebin_common::docker::clean_backup_caches(&req))
        .await
        .map_err(|e| ApiError::internal(format!("cache clean task failed: {e}")))?;
    Ok(Json(result))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn import_tokens_are_scoped_to_imports() {
        let now = chrono::Utc::now().timestamp();
        let token = format!("test-import-token-{}", rand::random::<u64>());
        TOKENS.insert(
            token.clone(),
            BackupToken {
                project_ids: ["app".to_string()].into_iter().collect(),
                expires_at: now + 60,
                allow_import: true,
                allow_replace: false,
                allow_stage: false,
            },
        );
        assert!(check_import_token(&token, "app").is_ok());
        assert!(check_import_token(&token, "other").is_err());
        assert!(check_backup_token(&token, "app").is_err());
        TOKENS.remove(&token);
    }

    #[test]
    fn restore_tokens_require_allow_replace() {
        let now = chrono::Utc::now().timestamp();
        let import_token = format!("test-import-token-{}", rand::random::<u64>());
        let restore_token = format!("test-restore-token-{}", rand::random::<u64>());
        TOKENS.insert(
            import_token.clone(),
            BackupToken {
                project_ids: ["app".to_string()].into_iter().collect(),
                expires_at: now + 60,
                allow_import: true,
                allow_replace: false,
                allow_stage: false,
            },
        );
        TOKENS.insert(
            restore_token.clone(),
            BackupToken {
                project_ids: ["app".to_string()].into_iter().collect(),
                expires_at: now + 60,
                allow_import: true,
                allow_replace: true,
                allow_stage: false,
            },
        );
        assert!(check_restore_token(&import_token, "app").is_err());
        assert!(check_restore_token(&restore_token, "app").is_ok());
        assert!(check_backup_token(&restore_token, "app").is_err());
        TOKENS.remove(&import_token);
        TOKENS.remove(&restore_token);
    }
}
