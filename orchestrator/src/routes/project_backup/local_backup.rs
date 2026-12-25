use std::collections::HashSet;
use std::sync::{LazyLock, Mutex};

use axum::{Extension, Json, extract::State};
use axum_login::AuthSession;

use crate::AppState;
use crate::auth::backend::PasswordBackend;
use crate::auth::guard::TokenContext;
use litebin_common::docker::{RusticBackupImagesSpec, validate_image_refs};
use litebin_common::error::ApiError;

use super::caller_user_id;
use super::staged_restore::ensure_project_not_staged;
use super::types::{LocalBackupRequest, LocalBackupResponse};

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
    let (repository, password) = validate_backup_target(&payload.repository, &payload.password)?;
    let row: Option<(String, Option<String>)> =
        sqlx::query_as("SELECT id, node_id FROM projects WHERE id = ? AND user_id = ?")
            .bind(&payload.project_id)
            .bind(&user_id)
            .fetch_optional(&state.db)
            .await?;
    let Some((project_id, node_id)) = row else {
        return Err(ApiError::not_found(format!("project '{}' not found", payload.project_id)));
    };
    if node_id.as_deref().unwrap_or("local") != "local" {
        return Err(ApiError::bad_request("project is not on the local node"));
    }
    ensure_project_not_staged(&state, &project_id).await?;
    let _active_guard = claim_local_backup(&project_id)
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
    let spec = litebin_common::docker::RusticBackupSpec {
        project_id: project_id.clone(),
        named_volumes: volumes,
        repository: repository.clone(),
        password: password.clone(),
        tags,
        initialize_repo: payload.initialize_repo,
        include_env: payload.include_env,
    };
    let result = state
        .docker
        .rustic_backup_project(&spec)
        .await
        .map_err(|error| ApiError::internal(format!("rustic backup failed: {error}")))?;
    let images = if image_refs.is_empty() {
        None
    } else {
        Some(
            state
                .docker
                .rustic_backup_images(&RusticBackupImagesSpec {
                    parent_snapshot_id: result.snapshot_id.clone(),
                    project_id: project_id.clone(),
                    image_refs,
                    repository,
                    password,
                })
                .await
                .map_err(|error| ApiError::internal(format!("rustic image backup failed: {error}")))?,
        )
    };
    let _ = sqlx::query("UPDATE nodes SET backup_capable = 1 WHERE id = 'local'").execute(&state.db).await;
    Ok(Json(LocalBackupResponse {
        snapshot_id: result.snapshot_id,
        data_added_packed: result.data_added_packed,
        images_snapshot_id: images.as_ref().map(|images| images.images_snapshot_id.clone()),
        captured_images: images.as_ref().map(|images| images.captured_images.clone()).unwrap_or_default(),
        captured_new: images.as_ref().map(|images| images.captured_new),
        cached_reused: images.as_ref().map(|images| images.cached_reused),
    }))
}
