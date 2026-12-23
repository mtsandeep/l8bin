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
use litebin_common::agent_api::MintBackupTokenRequest;
use litebin_common::docker::{RusticBackupImagesSpec, RusticCapturedImage, TransferKind, validate_image_refs};
use litebin_common::error::ApiError;
use litebin_common::types::Project;

use crate::copy_engine::{self, NodeRef, oci};
use litebin_common::export::manifest::{ExportManifest, ExportSource, build_from_db};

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
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct AgentTokenResponse {
    pub token: String,
    pub expires_at: i64,
    /// Base URL the manager calls with the token (agent Caddy `/__l8b_backup`).
    pub endpoint: String,
    /// PEM of the CA that signed the agent certificate.
    pub ca_cert_pem: String,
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
    let node_host: Option<(String,)> =
        sqlx::query_as("SELECT host FROM nodes WHERE id = ?").bind(&node_id).fetch_optional(&state.db).await?;
    let Some((host,)) = node_host else {
        return Err(ApiError::not_found(format!("node '{node_id}' not found")));
    };
    let ttl = payload.ttl_seconds.unwrap_or(900).clamp(60, 3600);
    let agent = crate::nodes::client::AgentClient::resolve(&state, &node_id)
        .await
        .map_err(|e| ApiError::internal(format!("agent unavailable: {e}")))?;
    let minted = agent
        .mint_backup_token(&MintBackupTokenRequest { project_ids: project_ids.clone(), ttl_seconds: ttl })
        .await
        .map_err(|e| ApiError::internal(format!("agent backup token mint failed: {e}")))?;
    let _ = sqlx::query("UPDATE nodes SET backup_capable = 1 WHERE id = ?").bind(&node_id).execute(&state.db).await;
    let ca_cert_pem = if state.config.ca_cert_path.is_empty() {
        String::new()
    } else {
        std::fs::read_to_string(&state.config.ca_cert_path).unwrap_or_default()
    };
    let endpoint = format!("https://{}/__l8b_backup", host.trim().trim_end_matches('/'));
    Ok(Json(AgentTokenResponse { token: minted.token, expires_at: minted.expires_at, endpoint, ca_cert_pem }))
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
