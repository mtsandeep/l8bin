use std::collections::HashSet;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{LazyLock, Mutex};
use std::task::{Context, Poll};

use axum::{
    Extension, Json,
    extract::{Path, State},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
};
use axum_login::AuthSession;
use bytes::Bytes;
use flate2::{Compression, write::GzEncoder};
use futures_util::{Stream, StreamExt};
use serde::{Deserialize, Serialize};

use crate::AppState;
use crate::auth::backend::PasswordBackend;
use crate::auth::guard::TokenContext;
use litebin_common::agent_api::{ImageRefRepoint, MintBackupTokenRequest, StopProjectRequest};
use litebin_common::docker::{RusticBackupImagesSpec, RusticCapturedImage, TransferKind, validate_image_refs};
use litebin_common::error::ApiError;
use litebin_common::export::restore::{RestoreOptions, restore_existing_project};
use litebin_common::timeouts::{AGENT_IMAGE_WORK as IMAGE_STREAM_TIMEOUT, AGENT_LIFECYCLE as LIFECYCLE_TIMEOUT};
use litebin_common::types::{DeployType, Project, ProjectStatus};
use serde_json::json;
use tokio_util::io::ReaderStream;

use crate::copy_engine::{self, NodeRef, oci};
use crate::routes::manage::handlers::start_project;
use crate::status::{self, ProjectUpdateFields};
use litebin_common::export::bundle;
use litebin_common::export::manifest::{
    ExportManifest, ExportSource, MANIFEST_FORMAT, MANIFEST_VERSION, build_from_db,
};

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct BackupSource {
    pub kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct BackupProject {
    pub id: String,
    pub name: Option<String>,
    pub node_id: String,
    /// `local`, `agent`, or `legacy` (no direct Rustic backup runner).
    pub runner: String,
    pub sources: Vec<BackupSource>,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct RestoreStatusResponse {
    pub project_id: String,
    pub state: String,
    pub project_status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct BackupProjectsResponse {
    pub projects: Vec<BackupProject>,
}

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct BackupNodesResponse {
    pub nodes: Vec<BackupNode>,
}

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct BackupNode {
    pub id: String,
    pub name: String,
    pub status: String,
    pub architecture: Option<String>,
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct AgentTokenRequest {
    pub project_ids: Vec<String>,
    pub ttl_seconds: Option<u64>,
    #[serde(default)]
    pub allow_import: bool,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct AgentTokenResponse {
    pub token: String,
    pub expires_at: i64,
    /// Base URL the external tool calls with the token (agent Caddy `/__l8b_backup`).
    pub endpoint: String,
    /// PEM of the CA that signed the agent certificate.
    pub ca_cert_pem: String,
    /// True when the agent confirmed the token is import-scoped.
    #[serde(default)]
    pub allow_import: bool,
    /// True when the agent confirmed the token may replace an existing project.
    #[serde(default)]
    pub allow_replace: bool,
    /// True when the agent confirmed staged-upload-only access.
    #[serde(default)]
    pub allow_stage: bool,
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct DirectImportPrepareRequest {
    pub manifest: ExportManifest,
    pub target_node_id: String,
    pub new_id: Option<String>,
    pub name: Option<String>,
    pub description: Option<String>,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct DirectImportPrepareResponse {
    pub project_id: String,
    pub old_project_id: String,
    pub target_node_id: String,
    pub warnings: Vec<String>,
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct DirectImportAgentTokenRequest {
    pub ttl_seconds: Option<u64>,
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct DirectImportFinalizeRequest {
    #[serde(default = "default_true")]
    pub start_after: bool,
    #[serde(default)]
    pub image_repoints: Vec<ImageRefRepoint>,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct DirectImportFinalizeResponse {
    pub project_id: String,
    pub status: String,
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct DirectImportFailRequest {
    pub error: String,
}

#[derive(Debug, Clone, Deserialize, utoipa::ToSchema)]
pub struct ExistingRestoreRequest {
    pub file: String,
    #[serde(default = "default_true")]
    pub include_files: bool,
    #[serde(default = "default_true")]
    pub include_env: bool,
    #[serde(default = "default_true")]
    pub include_volumes: bool,
    #[serde(default = "default_true")]
    pub include_images: bool,
    #[serde(default)]
    pub include_config: bool,
    #[serde(default = "default_true")]
    pub start_after: bool,
    #[serde(default)]
    pub delete_after_restore: bool,
    #[serde(default)]
    pub allow_project_mismatch: bool,
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct ExistingRestorePrepareRequest {
    pub manifest: ExportManifest,
    #[serde(default = "default_true")]
    pub include_files: bool,
    #[serde(default = "default_true")]
    pub include_env: bool,
    #[serde(default = "default_true")]
    pub include_volumes: bool,
    #[serde(default = "default_true")]
    pub include_images: bool,
    #[serde(default)]
    pub include_config: bool,
    #[serde(default)]
    pub allow_project_mismatch: bool,
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct ExistingRestoreAgentTokenRequest {
    pub ttl_seconds: Option<u64>,
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct ExistingRestoreFinalizeRequest {
    #[serde(default = "default_true")]
    pub start_after: bool,
    #[serde(default)]
    pub image_repoints: Vec<ImageRefRepoint>,
    /// Restore the bundle's project configuration (routes/services/settings/compose) into the target.
    #[serde(default)]
    pub include_config: bool,
    /// Bundle manifest; required when `include_config` is true.
    #[serde(default)]
    pub manifest: Option<ExportManifest>,
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct ExistingRestoreFailRequest {
    pub error: String,
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct StagedRestoreCreateRequest {
    /// `replace_existing`; other modes are not staged yet.
    pub mode: String,
    pub manifest: ExportManifest,
    pub manifest_sha256: String,
    #[serde(default = "default_true")]
    pub include_files: bool,
    #[serde(default = "default_true")]
    pub include_env: bool,
    #[serde(default = "default_true")]
    pub include_volumes: bool,
    #[serde(default = "default_true")]
    pub include_images: bool,
    #[serde(default)]
    pub include_config: bool,
    #[serde(default)]
    pub allow_project_mismatch: bool,
    #[serde(default = "default_true")]
    pub start_after: bool,
    pub bundle_size: u64,
    pub bundle_sha256: String,
    pub ttl_seconds: Option<u64>,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct StagedRestoreUpload {
    pub token: String,
    pub endpoint: String,
    pub ca_cert_pem: String,
    pub expires_at: i64,
    pub allow_stage: bool,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct StagedRestoreSessionResponse {
    pub session_id: String,
    pub state: String,
    pub project_id: String,
    pub project_status: String,
    pub target_node_id: String,
    pub warnings: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub upload: Option<StagedRestoreUpload>,
    pub created_at: i64,
    pub updated_at: i64,
    pub expires_at: i64,
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct StagedRestoreUploadCompleteRequest {
    pub stage_job_id: String,
    pub stage_status_token: String,
    pub bundle_sha256: String,
    pub size_bytes: u64,
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct LocalBackupRequest {
    pub project_id: String,
    pub repository: String,
    pub password: String,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub initialize_repo: bool,
    /// Include top-level project `.env*` files (default true).
    #[serde(default = "default_true")]
    pub include_env: bool,
    /// Uploaded (`sha256:`) images to capture into a companion snapshot.
    #[serde(default)]
    pub image_refs: Vec<String>,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct LocalBackupResponse {
    pub snapshot_id: String,
    pub data_added_packed: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub images_snapshot_id: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub captured_images: Vec<RusticCapturedImage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub captured_new: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cached_reused: Option<usize>,
}

async fn caller_user_id(
    auth_session: &AuthSession<PasswordBackend>,
    token: Option<Extension<TokenContext>>,
) -> Result<String, ApiError> {
    if let Some(user) = auth_session.user().await {
        return Ok(user.id);
    }
    match token {
        Some(Extension(ctx)) => Ok(ctx.user_id),
        None => Err(ApiError::unauthorized("authentication required")),
    }
}

fn project_sources(volumes: Vec<String>) -> Vec<BackupSource> {
    let mut sources = vec![BackupSource { kind: "project_dir".into(), name: None }];
    let mut seen: HashSet<String> = HashSet::new();
    for volume in volumes {
        if volume.is_empty() || volume.starts_with('/') || volume.starts_with("projects/") {
            continue;
        }
        if seen.insert(volume.clone()) {
            sources.push(BackupSource { kind: "volume".into(), name: Some(volume) });
        }
    }
    sources
}

#[utoipa::path(
    get,
    path = "/project-backup/projects",
    description = "List projects with backup source descriptors and runner capability.",
    responses((status = 200, body = BackupProjectsResponse)),
    tag = "project-backup",
    security(("session_auth" = []), ("backup_token" = []))
)]
pub async fn list_backup_projects(
    State(state): State<AppState>,
    auth_session: AuthSession<PasswordBackend>,
    token: Option<Extension<TokenContext>>,
) -> Result<Json<BackupProjectsResponse>, ApiError> {
    let user_id = caller_user_id(&auth_session, token).await?;
    let projects: Vec<Project> = sqlx::query_as("SELECT * FROM projects WHERE user_id = ? ORDER BY id")
        .bind(&user_id)
        .fetch_all(&state.db)
        .await?;
    let node_rows: Vec<(String, i64)> =
        sqlx::query_as("SELECT id, backup_capable FROM nodes").fetch_all(&state.db).await?;
    let capable: HashSet<String> = node_rows.into_iter().filter(|(_, ok)| *ok != 0).map(|(id, _)| id).collect();
    let mut out = Vec::with_capacity(projects.len());
    for project in projects {
        let node_id = project.node_id.clone().unwrap_or_else(|| "local".into());
        let runner = if node_id == "local" {
            "local"
        } else if capable.contains(&node_id) {
            "agent"
        } else {
            "legacy"
        };
        let volumes: Vec<String> =
            sqlx::query_scalar("SELECT volume_name FROM project_volumes WHERE project_id = ? ORDER BY rowid")
                .bind(&project.id)
                .fetch_all(&state.db)
                .await?;
        out.push(BackupProject {
            id: project.id,
            name: project.name,
            node_id,
            runner: runner.into(),
            sources: project_sources(volumes),
        });
    }
    Ok(Json(BackupProjectsResponse { projects: out }))
}

#[utoipa::path(
    get,
    path = "/project-backup/nodes",
    description = "List nodes available as backup and import targets.",
    responses((status = 200, body = BackupNodesResponse)),
    tag = "project-backup",
    security(("session_auth" = []), ("backup_token" = []))
)]
pub async fn list_backup_nodes(
    State(state): State<AppState>,
    auth_session: AuthSession<PasswordBackend>,
    token: Option<Extension<TokenContext>>,
) -> Result<Json<BackupNodesResponse>, ApiError> {
    let _user_id = caller_user_id(&auth_session, token).await?;
    let nodes: Vec<litebin_common::types::Node> = sqlx::query_as(
        "SELECT * FROM nodes WHERE status != 'decommissioned' \
         ORDER BY CASE WHEN id = 'local' THEN 0 ELSE 1 END, name, id",
    )
    .fetch_all(&state.db)
    .await?;
    let nodes = nodes
        .into_iter()
        .map(|node| BackupNode {
            id: node.id,
            name: node.name,
            status: node.status.to_string(),
            architecture: node.architecture,
        })
        .collect();
    Ok(Json(BackupNodesResponse { nodes }))
}

async fn mint_agent_token_raw(
    state: &AppState,
    node_id: &str,
    project_ids: Vec<String>,
    ttl: u64,
    allow_import: bool,
    allow_replace: bool,
    allow_stage: bool,
) -> Result<AgentTokenResponse, ApiError> {
    let node_host: Option<(String,)> =
        sqlx::query_as("SELECT host FROM nodes WHERE id = ?").bind(node_id).fetch_optional(&state.db).await?;
    let Some((host,)) = node_host else {
        return Err(ApiError::not_found(format!("node '{node_id}' not found")));
    };
    let agent = crate::nodes::client::AgentClient::resolve(state, node_id)
        .await
        .map_err(|e| ApiError::internal(format!("agent unavailable: {e}")))?;
    let minted = agent
        .mint_backup_token(&MintBackupTokenRequest {
            project_ids,
            ttl_seconds: ttl,
            allow_import,
            allow_replace,
            allow_stage,
        })
        .await
        .map_err(|e| ApiError::internal(format!("agent backup token mint failed: {e}")))?;
    let _ = sqlx::query("UPDATE nodes SET backup_capable = 1 WHERE id = ?").bind(node_id).execute(&state.db).await;
    let ca_cert_pem = if state.config.ca_cert_path.is_empty() {
        String::new()
    } else {
        std::fs::read_to_string(&state.config.ca_cert_path).unwrap_or_default()
    };
    let endpoint = format!("https://{}/__l8b_backup", host.trim().trim_end_matches('/'));
    Ok(AgentTokenResponse {
        token: minted.token,
        expires_at: minted.expires_at,
        endpoint,
        ca_cert_pem,
        allow_import: minted.allow_import,
        allow_replace: minted.allow_replace,
        allow_stage: minted.allow_stage,
    })
}

#[utoipa::path(
    post,
    path = "/project-backup/nodes/{node_id}/agent-token",
    request_body = AgentTokenRequest,
    description = "Mint a short-lived backup-only token on a remote agent for selected projects.",
    params(("node_id" = String, Path, description = "Node ID")),
    responses((status = 200, body = AgentTokenResponse)),
    tag = "project-backup",
    security(("session_auth" = []), ("backup_token" = []))
)]
pub async fn mint_agent_token(
    State(state): State<AppState>,
    Path(node_id): Path<String>,
    auth_session: AuthSession<PasswordBackend>,
    token: Option<Extension<TokenContext>>,
    Json(payload): Json<AgentTokenRequest>,
) -> Result<Json<AgentTokenResponse>, ApiError> {
    let user_id = caller_user_id(&auth_session, token).await?;
    if node_id == "local" {
        return Err(ApiError::bad_request("local node does not use agent tokens"));
    }
    let mut project_ids: Vec<String> = Vec::new();
    for id in payload.project_ids {
        let id = id.trim().to_string();
        if id.is_empty() || project_ids.contains(&id) {
            continue;
        }
        project_ids.push(id);
    }
    if project_ids.is_empty() {
        return Err(ApiError::bad_request("project_ids must contain at least one project"));
    }
    for id in &project_ids {
        let row: Option<(Option<String>,)> =
            sqlx::query_as("SELECT node_id FROM projects WHERE id = ? AND user_id = ?")
                .bind(id)
                .bind(&user_id)
                .fetch_optional(&state.db)
                .await?;
        let Some((project_node,)) = row else {
            return Err(ApiError::not_found(format!("project '{id}' not found")));
        };
        if project_node.as_deref().unwrap_or("local") != node_id {
            return Err(ApiError::bad_request(format!("project '{id}' is not on node '{node_id}'")));
        }
    }
    let ttl = payload.ttl_seconds.unwrap_or(900).clamp(60, 3600);
    let response = mint_agent_token_raw(&state, &node_id, project_ids, ttl, payload.allow_import, false, false).await?;
    Ok(Json(response))
}

/// POST /project-backup/imports/prepare — create a pending imported project.
#[utoipa::path(
    post,
    path = "/project-backup/imports/prepare",
    request_body = DirectImportPrepareRequest,
    description = "Validate an archive manifest and create a pending imported project for direct agent restore.",
    responses((status = 200, body = DirectImportPrepareResponse), (status = 400, body = serde_json::Value)),
    tag = "project-backup",
    security(("session_auth" = []), ("backup_token" = []))
)]
pub async fn direct_import_prepare(
    State(state): State<AppState>,
    auth_session: AuthSession<PasswordBackend>,
    token: Option<Extension<TokenContext>>,
    Json(payload): Json<DirectImportPrepareRequest>,
) -> Result<Json<DirectImportPrepareResponse>, ApiError> {
    let _user_id = caller_user_id(&auth_session, token).await?;
    let manifest = payload.manifest;
    let name = payload.name.or_else(|| manifest.project.name.clone());
    let description = payload.description.or_else(|| manifest.project.description.clone());
    if manifest.format != MANIFEST_FORMAT {
        return Err(ApiError::bad_request("unsupported archive format"));
    }
    if manifest.version != MANIFEST_VERSION {
        return Err(ApiError::bad_request(format!(
            "unsupported archive manifest v{} (expected v{MANIFEST_VERSION})",
            manifest.version
        )));
    }
    if payload.target_node_id == "local" {
        return Err(ApiError::bad_request("direct import requires a remote agent target"));
    }
    let mut warnings =
        crate::routes::imports::validate_import_target(&state, &manifest, &payload.target_node_id).await?;
    let new_id = crate::routes::imports::allocate_and_insert_import(
        &state,
        &manifest,
        payload.new_id.as_deref(),
        name.as_deref(),
        description.as_deref(),
        &payload.target_node_id,
        &mut warnings,
    )
    .await?;
    Ok(Json(DirectImportPrepareResponse {
        project_id: new_id,
        old_project_id: manifest.project.id,
        target_node_id: payload.target_node_id,
        warnings,
    }))
}

async fn cleanup_pending_import(state: &AppState, project_id: &str) -> Result<(), ApiError> {
    let mut tx = state.db.begin().await?;
    for sql in [
        "DELETE FROM project_services WHERE project_id = ?",
        "DELETE FROM project_routes WHERE project_id = ?",
        "DELETE FROM project_volumes WHERE project_id = ?",
        "DELETE FROM project_capabilities WHERE project_id = ?",
    ] {
        sqlx::query(sql).bind(project_id).execute(&mut *tx).await?;
    }
    sqlx::query("DELETE FROM projects WHERE id = ? AND status = ?")
        .bind(project_id)
        .bind(ProjectStatus::Importing)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(())
}

/// POST /project-backup/imports/{project_id}/agent-token — mint an import-scoped token.
#[utoipa::path(
    post,
    path = "/project-backup/imports/{project_id}/agent-token",
    request_body = DirectImportAgentTokenRequest,
    description = "Mint an import-scoped agent token for a pending direct import.",
    params(("project_id" = String, Path, description = "New project ID")),
    responses((status = 200, body = AgentTokenResponse), (status = 501, body = serde_json::Value)),
    tag = "project-backup",
    security(("session_auth" = []), ("backup_token" = []))
)]
pub async fn direct_import_agent_token(
    State(state): State<AppState>,
    Path(project_id): Path<String>,
    auth_session: AuthSession<PasswordBackend>,
    token: Option<Extension<TokenContext>>,
    Json(payload): Json<DirectImportAgentTokenRequest>,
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
        return Err(ApiError::bad_request("direct import requires a remote agent target"));
    }
    if status != ProjectStatus::Importing {
        return Err(ApiError::conflict("project is not pending import"));
    }
    let ttl = payload.ttl_seconds.unwrap_or(900).clamp(60, 3600);
    let response = mint_agent_token_raw(&state, &node_id, vec![project_id.clone()], ttl, true, false, false).await?;
    if !response.allow_import {
        if let Err(error) = cleanup_pending_import(&state, &project_id).await {
            tracing::warn!(project = %project_id, error = %error, "failed to clean pending direct import");
        }
        return Err(ApiError::new(StatusCode::NOT_IMPLEMENTED, "target agent does not support direct import"));
    }
    Ok(Json(response))
}

/// POST /project-backup/imports/{project_id}/finalize — finish a direct import.
#[utoipa::path(
    post,
    path = "/project-backup/imports/{project_id}/finalize",
    request_body = DirectImportFinalizeRequest,
    description = "Finalize a direct agent import: apply image refs, fetch compose metadata, and optionally start.",
    params(("project_id" = String, Path, description = "Imported project ID")),
    responses((status = 200, body = DirectImportFinalizeResponse), (status = 400, body = serde_json::Value)),
    tag = "project-backup",
    security(("session_auth" = []), ("backup_token" = []))
)]
pub async fn direct_import_finalize(
    State(state): State<AppState>,
    Path(project_id): Path<String>,
    auth_session: AuthSession<PasswordBackend>,
    token: Option<Extension<TokenContext>>,
    Json(payload): Json<DirectImportFinalizeRequest>,
) -> Result<Json<DirectImportFinalizeResponse>, ApiError> {
    let user_id = caller_user_id(&auth_session, token).await?;
    let project = sqlx::query_as::<_, Project>("SELECT * FROM projects WHERE id = ? AND user_id = ?")
        .bind(&project_id)
        .bind(&user_id)
        .fetch_optional(&state.db)
        .await?
        .ok_or_else(|| ApiError::not_found(format!("project '{project_id}' not found")))?;
    let node_id = project.node_id.clone().unwrap_or_else(|| "local".to_string());
    if node_id == "local" {
        return Err(ApiError::bad_request("direct import requires a remote agent target"));
    }
    if project.status != ProjectStatus::Importing {
        return Err(ApiError::conflict("project is not pending import"));
    }
    for repoint in &payload.image_repoints {
        if repoint.from.trim().is_empty() || repoint.to.trim().is_empty() {
            return Err(ApiError::bad_request("image repoint refs must be non-empty"));
        }
        sqlx::query("UPDATE projects SET image = ? WHERE id = ? AND image = ?")
            .bind(&repoint.to)
            .bind(&project_id)
            .bind(&repoint.from)
            .execute(&state.db)
            .await?;
        sqlx::query("UPDATE project_services SET image = ? WHERE project_id = ? AND image = ?")
            .bind(&repoint.to)
            .bind(&project_id)
            .bind(&repoint.from)
            .execute(&state.db)
            .await?;
    }
    if project.deploy_type == Some(DeployType::Compose) {
        crate::routes::manage::helpers::remote_compose_yaml(&state, &node_id, &project_id).await?;
    }
    let logs = crate::routes::deploy::logs::push_deploy_log;
    let missing_caps = crate::capabilities::missing_for_start(&state.db, &project_id).await.unwrap_or_default();
    if !missing_caps.is_empty() {
        status::transition(&state.db, &project_id, ProjectStatus::Unconfigured, &ProjectUpdateFields::default(), None)
            .await?;
        let names: Vec<&str> = missing_caps.iter().map(|m| m.info.id.as_str()).collect();
        logs(
            &state,
            &project_id,
            &format!("import staged — grant {} in Settings → Capabilities, then start the project", names.join(", ")),
        );
        logs(&state, &project_id, "import complete");
        return Ok(Json(DirectImportFinalizeResponse { project_id, status: "unconfigured".to_string() }));
    }
    status::transition(&state.db, &project_id, ProjectStatus::Stopped, &ProjectUpdateFields::default(), None).await?;
    if payload.start_after {
        logs(&state, &project_id, "starting");
        match crate::routes::manage::handlers::start_project(
            axum::extract::State(state.clone()),
            axum::extract::Path(project_id.clone()),
        )
        .await
        {
            Ok(_) => logs(&state, &project_id, "started"),
            Err(e) if e.status() == StatusCode::FORBIDDEN => {
                status::transition(
                    &state.db,
                    &project_id,
                    ProjectStatus::Unconfigured,
                    &ProjectUpdateFields::default(),
                    None,
                )
                .await?;
                logs(&state, &project_id, e.message());
                return Ok(Json(DirectImportFinalizeResponse { project_id, status: "unconfigured".to_string() }));
            }
            Err(e) => {
                logs(&state, &project_id, &format!("start failed ({}): {}", e.status(), e.message()));
                let _ = status::transition(
                    &state.db,
                    &project_id,
                    ProjectStatus::Error,
                    &ProjectUpdateFields::default(),
                    None,
                )
                .await;
                return Err(ApiError::internal(format!("start failed ({}): {}", e.status(), e.message())));
            }
        }
    }
    crate::cloudflare_router::push_project_meta_to_agent(&node_id, &state.db, &state.node_clients, &state.config).await;
    let _ = state.route_sync_tx.send(());
    logs(&state, &project_id, "import complete");
    let status_label = if payload.start_after { "started" } else { "stopped" };
    Ok(Json(DirectImportFinalizeResponse { project_id, status: status_label.to_string() }))
}

/// POST /project-backup/imports/{project_id}/fail — mark a pending direct import failed.
#[utoipa::path(
    post,
    path = "/project-backup/imports/{project_id}/fail",
    request_body = DirectImportFailRequest,
    description = "Mark a pending direct import failed and record the error in project logs.",
    params(("project_id" = String, Path, description = "Imported project ID")),
    responses((status = 200, body = serde_json::Value)),
    tag = "project-backup",
    security(("session_auth" = []), ("backup_token" = []))
)]
pub async fn direct_import_fail(
    State(state): State<AppState>,
    Path(project_id): Path<String>,
    auth_session: AuthSession<PasswordBackend>,
    token: Option<Extension<TokenContext>>,
    Json(payload): Json<DirectImportFailRequest>,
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
    let error = if message.is_empty() { "direct import failed" } else { message };
    crate::routes::deploy::logs::push_deploy_log(&state, &project_id, &format!("import failed: {error}"));
    status::transition(&state.db, &project_id, ProjectStatus::Error, &ProjectUpdateFields::default(), None).await?;
    Ok(Json(json!({ "project_id": project_id, "status": "error" })))
}

fn restore_status_allowed(status: &ProjectStatus) -> bool {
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

fn restore_options(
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

async fn validate_restore_manifest(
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

async fn stop_project_for_restore(state: &AppState, project_id: &str, node_id: &str) -> Result<(), ApiError> {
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
struct AgentImportStart {
    #[serde(alias = "stage_job_id")]
    job_id: String,
    #[serde(alias = "stage_status_token")]
    status_token: String,
}
#[derive(Debug, Deserialize)]
struct AgentImportStatus {
    status: String,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    image_repoints: Vec<ImageRefRepoint>,
}
#[derive(Debug, Deserialize)]
struct AgentStagedStatus {
    state: String,
    session_id: String,
    project_id: String,
    old_project_id: String,
    manifest_sha256: String,
    bundle_sha256: String,
    size_bytes: u64,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    rolled_back: Option<bool>,
    #[serde(default)]
    image_repoints: Vec<ImageRefRepoint>,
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

pub async fn backup_project_manifest(
    State(state): State<AppState>,
    Path(project_id): Path<String>,
    auth_session: AuthSession<PasswordBackend>,
    token: Option<Extension<TokenContext>>,
) -> Result<Json<ExportManifest>, ApiError> {
    let user_id = caller_user_id(&auth_session, token).await?;
    let project = sqlx::query_as::<_, Project>("SELECT * FROM projects WHERE id = ? AND user_id = ?")
        .bind(&project_id)
        .bind(&user_id)
        .fetch_optional(&state.db)
        .await?
        .ok_or_else(|| ApiError::not_found(format!("project '{project_id}' not found")))?;
    let node_id = project.node_id.clone().unwrap_or_else(|| "local".to_string());
    let architecture: Option<String> = sqlx::query_scalar("SELECT architecture FROM nodes WHERE id = ?")
        .bind(&node_id)
        .fetch_optional(&state.db)
        .await
        .ok()
        .flatten();
    let source = ExportSource { master_version: env!("CARGO_PKG_VERSION").to_string(), node_id, architecture };
    let manifest = build_from_db(&state.db, &project, source, true, true, true)
        .await
        .map_err(|e| ApiError::internal(format!("building backup manifest failed: {e}")))?;
    Ok(Json(manifest))
}

struct CleanupStream {
    inner: Option<tokio_util::io::ReaderStream<tokio::fs::File>>,
    dir: PathBuf,
}

impl Stream for CleanupStream {
    type Item = Result<Bytes, std::io::Error>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        match self.inner.as_mut() {
            Some(inner) => Pin::new(inner).poll_next(cx),
            None => Poll::Ready(None),
        }
    }
}

impl Drop for CleanupStream {
    fn drop(&mut self) {
        self.inner.take();
        let dir = std::mem::take(&mut self.dir);
        if dir.as_os_str().is_empty() {
            return;
        }
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn_blocking(move || {
                let _ = std::fs::remove_dir_all(&dir);
            });
        } else {
            let _ = std::fs::remove_dir_all(&dir);
        }
    }
}

/// Capture uploaded (`sha256:`) images as a tar with `images.meta.json` plus
/// the `images/` OCI layout tree; registry refs are skipped.
pub async fn backup_project_images(
    State(state): State<AppState>,
    Path(project_id): Path<String>,
    auth_session: AuthSession<PasswordBackend>,
    token: Option<Extension<TokenContext>>,
) -> Result<Response, ApiError> {
    let user_id = caller_user_id(&auth_session, token).await?;
    let project = sqlx::query_as::<_, Project>("SELECT * FROM projects WHERE id = ? AND user_id = ?")
        .bind(&project_id)
        .bind(&user_id)
        .fetch_optional(&state.db)
        .await?
        .ok_or_else(|| ApiError::not_found(format!("project '{project_id}' not found")))?;
    let mut seen_refs = HashSet::new();
    let refs: Vec<String> = litebin_common::export::manifest::project_image_refs(&state.db, &project)
        .await
        .into_iter()
        .filter(|r| r.starts_with("sha256:") && seen_refs.insert(r.clone()))
        .collect();
    if refs.is_empty() {
        return Ok(StatusCode::NO_CONTENT.into_response());
    }
    let source = match project.node_id.as_deref() {
        Some(n) if n != "local" => NodeRef::Agent(n.to_string()),
        _ => NodeRef::Local,
    };
    let tmp_root = copy_engine::spool_dir(&state).join(format!("backup-images-{:x}", rand::random::<u64>()));
    let images_root = tmp_root.join("images");
    if let Err(error) = tokio::fs::create_dir_all(&images_root).await {
        let _ = tokio::fs::remove_dir_all(&tmp_root).await;
        return Err(ApiError::internal(format!("creating image spool failed: {error}")));
    }
    let tar_path = tmp_root.join("images.tar.gz");
    let result = async {
        let mut captured = Vec::new();
        for image_ref in &refs {
            let stream = source
                .transfer_out(&state, &TransferKind::Image(image_ref.clone()))
                .await
                .map_err(|e| ApiError::internal(format!("exporting image {image_ref} failed: {e}")))?;
            let spool = tmp_root.join(format!("image-{:x}.tar", rand::random::<u64>()));
            let mut reader = tokio_util::io::StreamReader::new(stream.map(std::io::Result::Ok));
            let mut file = tokio::fs::File::create(&spool)
                .await
                .map_err(|e| ApiError::internal(format!("image spool create failed: {e}")))?;
            tokio::io::copy(&mut reader, &mut file)
                .await
                .map_err(|e| ApiError::internal(format!("image spool write failed: {e}")))?;
            drop(file);
            let (spool_c, image_ref_c, images_root_c) = (spool.clone(), image_ref.clone(), images_root.clone());
            let cap =
                tokio::task::spawn_blocking(move || oci::capture_image_sync(&spool_c, &image_ref_c, &images_root_c))
                    .await
                    .map_err(|e| ApiError::internal(format!("image capture task failed: {e}")))?
                    .map_err(|e| ApiError::internal(format!("capturing image {image_ref} failed: {e}")))?;
            let _ = tokio::fs::remove_file(&spool).await;
            captured.push(serde_json::json!({
                "image_ref": cap.image_ref,
                "manifest_digest": cap.manifest_digest,
                "layers": cap.layers,
                "manifest_size": cap.manifest_size,
            }));
        }
        let meta = serde_json::to_vec(&serde_json::json!({ "images": captured }))
            .map_err(|e| ApiError::internal(format!("encoding image metadata failed: {e}")))?;
        let tar_path_c = tar_path.clone();
        let images_root_c = images_root.clone();
        tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
            let file = std::fs::File::create(&tar_path_c)?;
            let encoder = GzEncoder::new(file, Compression::fast());
            let mut builder = tar::Builder::new(encoder);
            builder.sparse(false);
            let mut header = tar::Header::new_gnu();
            header.set_size(meta.len() as u64);
            header.set_mode(0o600);
            header.set_cksum();
            builder.append_data(&mut header, "images.meta.json", meta.as_slice())?;
            builder.append_dir_all("images", &images_root_c)?;
            let encoder = builder.into_inner()?;
            encoder.finish()?;
            Ok(())
        })
        .await
        .map_err(|e| ApiError::internal(format!("image tar task failed: {e}")))?
        .map_err(|e| ApiError::internal(format!("packing image tar failed: {e}")))?;
        let meta = tokio::fs::metadata(&tar_path)
            .await
            .map_err(|e| ApiError::internal(format!("reading image tar failed: {e}")))?;
        Ok(meta.len())
    }
    .await;
    let size = match result {
        Ok(size) => size,
        Err(error) => {
            let _ = tokio::fs::remove_dir_all(&tmp_root).await;
            return Err(error);
        }
    };
    let file = match tokio::fs::File::open(&tar_path).await {
        Ok(file) => file,
        Err(error) => {
            let _ = tokio::fs::remove_dir_all(&tmp_root).await;
            return Err(ApiError::internal(format!("opening image tar failed: {error}")));
        }
    };
    let stream =
        CleanupStream { inner: Some(tokio_util::io::ReaderStream::with_capacity(file, 1024 * 1024)), dir: tmp_root };
    let body = axum::body::Body::from_stream(stream);
    let headers = [(header::CONTENT_TYPE, "application/gzip".to_string()), (header::CONTENT_LENGTH, size.to_string())];
    Ok((StatusCode::OK, headers, body).into_response())
}

fn default_true() -> bool {
    true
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
