use std::collections::{HashMap, HashSet};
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

use crate::AppState;
use crate::auth::backend::PasswordBackend;
use crate::auth::guard::TokenContext;
use crate::copy_engine::{self, NodeRef, oci};
use litebin_common::docker::TransferKind;
use litebin_common::error::ApiError;
use litebin_common::export::manifest::{ExportManifest, ExportSource, build_from_db};
use litebin_common::types::Project;

use super::caller_user_id;
use super::types::{BackupNode, BackupNodesResponse, BackupProject, BackupProjectsResponse, BackupSource};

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

    // One bulk volumes query instead of one per project.
    let mut volumes_by_project: HashMap<String, Vec<String>> = HashMap::new();
    if !projects.is_empty() {
        let ph = vec!["?"; projects.len()].join(",");
        let mut q = sqlx::query_as::<_, (String, String)>(sqlx::AssertSqlSafe(format!(
            "SELECT project_id, volume_name FROM project_volumes WHERE project_id IN ({ph}) ORDER BY rowid"
        )));
        for project in &projects {
            q = q.bind(&project.id);
        }
        for (project_id, volume_name) in q.fetch_all(&state.db).await? {
            volumes_by_project.entry(project_id).or_default().push(volume_name);
        }
    }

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
        let volumes = volumes_by_project.remove(&project.id).unwrap_or_default();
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
        .await?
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
