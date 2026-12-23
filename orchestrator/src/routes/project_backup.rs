use std::collections::HashSet;
use std::path::PathBuf;
use std::pin::Pin;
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
use litebin_common::agent_api::{ImageRefRepoint, MintBackupTokenRequest};
use litebin_common::docker::{RusticBackupImagesSpec, RusticCapturedImage, TransferKind, validate_image_refs};
use litebin_common::error::ApiError;
use litebin_common::types::{DeployType, Project, ProjectStatus};
use serde_json::json;

use crate::copy_engine::{self, NodeRef, oci};
use crate::status::{self, ProjectUpdateFields};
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
        .mint_backup_token(&MintBackupTokenRequest { project_ids, ttl_seconds: ttl, allow_import })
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
    let response = mint_agent_token_raw(&state, &node_id, project_ids, ttl, payload.allow_import).await?;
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
    let response = mint_agent_token_raw(&state, &node_id, vec![project_id.clone()], ttl, true).await?;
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
    if !(repository.starts_with("rest:") || repository.starts_with("sftp:") || repository.starts_with("local:")) {
        return Err(ApiError::bad_request("repository must use the rest:, sftp:, or local: backend"));
    }
    if password.is_empty() {
        return Err(ApiError::bad_request("password is required"));
    }
    Ok((repository, password.to_string()))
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
        captured_images: images.map(|images| images.captured_images).unwrap_or_default(),
    }))
}
