//! Project export — build a stable export directory (manifest, project tree, volume
//! trees, OCI image layout) and, when requested, a `.l8b.tar.gz` bundle packed from it.
//! The source stops briefly for the file/volume snapshot and restarts before the
//! (stop-free) image capture. Doubles as a full (cold) project backup.

use std::path::{Path, PathBuf};

use axum::{
    Json,
    extract::{Path as AxumPath, State},
    http::StatusCode,
};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::AppState;
use crate::copy_engine::{self, NodeRef, export_dir, manifest, oci, tree};
use crate::routes::exports::ExportJob;
use crate::status::{self, ProjectUpdateFields};
use litebin_common::docker::TransferKind;
use litebin_common::error::ApiError;
use litebin_common::types::{Project, ProjectStatus};

use super::stop_start::start_project;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum ExportLayout {
    /// `.l8b.tar.gz` bundle only (default).
    #[default]
    Tar,
    /// Stable export directory only.
    Dir,
    /// Export directory plus the bundle packed from it.
    Both,
}

impl ExportLayout {
    fn keeps_dir(self) -> bool {
        matches!(self, Self::Dir | Self::Both)
    }

    fn packs_tar(self) -> bool {
        matches!(self, Self::Tar | Self::Both)
    }
}

#[derive(Deserialize, utoipa::ToSchema)]
pub struct ExportRequest {
    /// Include `.env` secrets in the export (default true).
    #[serde(default = "default_true")]
    pub include_env: bool,
    /// Include volume data (default true).
    #[serde(default = "default_true")]
    pub include_volumes: bool,
    /// Capture uploaded (sha256) images; off = the target node must already have them.
    #[serde(default = "default_true")]
    pub include_images: bool,
    /// `tar` (default), `dir`, or `both`.
    #[serde(default)]
    pub layout: ExportLayout,
}

fn default_true() -> bool {
    true
}

#[utoipa::path(
    post,
    path = "/projects/{id}/export",
    request_body = ExportRequest,
    description = "Export a project: stop briefly for a consistent snapshot, write a directory (manifest, project files, volume trees, OCI image layout) and/or a .l8b.tar.gz bundle packed from it, restart. The bundle imports on any LiteBin master (POST /imports).",
    params(("id" = String, Path, description = "Project ID")),
    responses(
        (status = 202, description = "Export started in background", body = serde_json::Value),
        (status = 404, description = "Project not found"),
        (status = 409, description = "Project is mid-deploy/migrate/export"),
    ),
    tag = "manage",
    security(("session_auth" = []))
)]
pub async fn export_project(
    State(state): State<AppState>,
    AxumPath(project_id): AxumPath<String>,
    Json(payload): Json<ExportRequest>,
) -> Result<(StatusCode, Json<serde_json::Value>), ApiError> {
    let project = sqlx::query_as::<_, Project>("SELECT * FROM projects WHERE id = ?")
        .bind(&project_id)
        .fetch_optional(&state.db)
        .await?
        .ok_or_else(|| ApiError::not_found(format!("project '{project_id}' not found")))?;

    if matches!(
        project.status,
        ProjectStatus::Deploying
            | ProjectStatus::Migrating
            | ProjectStatus::Exporting
            | ProjectStatus::Stopping
            | ProjectStatus::Importing
    ) {
        return Err(ApiError::conflict(format!("project is {} — wait for it to settle", project.status)));
    }

    let was_running = matches!(project.status, ProjectStatus::Running | ProjectStatus::Degraded);

    let mut warnings = Vec::new();
    let anon_mounts = super::anonymous_mount_count(&state.db, &project.id).await;
    if anon_mounts > 0 {
        warnings.push(super::anonymous_volume_warning(anon_mounts));
    }
    let abs_binds = super::absolute_bind_count(&state.db, &project.id).await;
    if abs_binds > 0 {
        warnings.push(super::absolute_bind_warning(abs_binds));
    }
    if project.allow_raw_ports {
        warnings.push("raw ports permission is included in the bundle".into());
    }
    let include_images = payload.include_images;
    if !include_images
        && copy_engine::project_image_refs(&state.db, &project).await.iter().any(|r| r.starts_with("sha256:"))
    {
        warnings.push("uploaded images are not carried — the target node must already have them".into());
    }

    let job_id = uuid::Uuid::new_v4().to_string();
    let now = chrono::Utc::now().timestamp();
    state.export_jobs.insert(
        job_id.clone(),
        ExportJob {
            id: job_id.clone(),
            project_id: project.id.clone(),
            status: "running".into(),
            error: None,
            artifact: None,
            directory: None,
            size_bytes: None,
            created_at: now,
            finished_at: None,
        },
    );

    if let Err(e) =
        status::transition(&state.db, &project.id, ProjectStatus::Exporting, &ProjectUpdateFields::default(), None)
            .await
    {
        state.export_jobs.remove(&job_id);
        return Err(e.into());
    }

    let state_bg = state.clone();
    let opts = ExportOptions {
        include_env: payload.include_env,
        include_volumes: payload.include_volumes,
        include_images: payload.include_images,
        layout: payload.layout,
    };
    let pid = project.id.clone();
    let job_id_bg = job_id.clone();
    tokio::spawn(async move {
        if let Err(e) = run_export(&state_bg, &pid, was_running, opts, &job_id_bg).await {
            tracing::error!(project = %pid, error = %e, "export failed");
            crate::routes::deploy::logs::push_deploy_log(&state_bg, &pid, &format!("export failed: {e}"));
            if let Some(mut job) = state_bg.export_jobs.get_mut(&job_id_bg) {
                job.status = "failed".into();
                job.error = Some(e.to_string());
                job.finished_at = Some(chrono::Utc::now().timestamp());
            }
            // The source was stopped for the snapshot — bring it back if it
            // was running, otherwise settle on stopped.
            if was_running {
                let _ = start_project(axum::extract::State(state_bg.clone()), axum::extract::Path(pid.clone())).await;
            } else {
                let _ = status::transition(
                    &state_bg.db,
                    &pid,
                    ProjectStatus::Stopped,
                    &ProjectUpdateFields::default(),
                    None,
                )
                .await;
            }
        }
    });

    Ok((
        StatusCode::ACCEPTED,
        Json(json!({
            "job_id": job_id,
            "project_id": project.id,
            "status": "exporting",
            "layout": opts.layout,
            "warnings": warnings,
        })),
    ))
}

#[derive(Clone, Copy)]
struct ExportOptions {
    include_env: bool,
    include_volumes: bool,
    include_images: bool,
    layout: ExportLayout,
}

async fn run_export(
    state: &AppState,
    project_id: &str,
    was_running: bool,
    opts: ExportOptions,
    job_id: &str,
) -> anyhow::Result<()> {
    let stage = export_dir::stage_dir(&copy_engine::exports_dir(), project_id);
    let result = run_export_inner(state, project_id, was_running, opts, job_id, &stage).await;
    if result.is_err() {
        let _ = tokio::fs::remove_dir_all(&stage).await;
    }
    result
}

async fn run_export_inner(
    state: &AppState,
    project_id: &str,
    was_running: bool,
    opts: ExportOptions,
    job_id: &str,
    stage: &Path,
) -> anyhow::Result<()> {
    let logs = crate::routes::deploy::logs::push_deploy_log;
    let project = sqlx::query_as::<_, Project>("SELECT * FROM projects WHERE id = ?")
        .bind(project_id)
        .fetch_one(&state.db)
        .await?;
    let source = match project.node_id.as_deref() {
        Some(n) if n != "local" => NodeRef::Agent(n.to_string()),
        _ => NodeRef::Local,
    };
    let tmp = copy_engine::spool_dir(state);
    tokio::fs::create_dir_all(&tmp).await?;
    let exports = copy_engine::exports_dir();
    tokio::fs::create_dir_all(&exports).await?;

    let export_source = manifest::ExportSource {
        master_version: env!("CARGO_PKG_VERSION").to_string(),
        node_id: source.node_id().to_string(),
        architecture: source.architecture(state).await,
    };
    let mut m = manifest::build_from_db(
        &state.db,
        &project,
        export_source,
        opts.include_env,
        opts.include_volumes,
        opts.include_images,
    )
    .await?;

    // Stop for a consistent snapshot; the hold lasts until files and volumes are captured.
    logs(state, project_id, "stopping for export snapshot");
    let source_hold = copy_engine::stop_on_source(state, project_id, &source).await?;
    let stopped_any = source_hold.stopped_any;

    // Project tree.
    logs(state, project_id, "capturing project files");
    let project_dest = stage.join(export_dir::PROJECT_DIR);
    tokio::fs::create_dir_all(&project_dest).await?;
    let raw = source.transfer_out(state, &TransferKind::ProjectDir(project_id.to_string())).await?;
    let spool = spool_stream(raw, &tmp, "project").await?;
    let (spool_c, dest_c, pid) = (spool.clone(), project_dest, project_id.to_string());
    let include_env = opts.include_env;
    let unpack_res = tokio::task::spawn_blocking(move || -> anyhow::Result<(String, u64)> {
        tree::unpack_tar_file(&spool_c, &dest_c, &pid, Some(include_env))?;
        tree::tree_hash(&dest_c)
    })
    .await;
    let _ = tokio::fs::remove_file(&spool).await;
    let (project_hash, project_size) = unpack_res??;

    let mut payloads = vec![manifest::ExportPayload {
        name: "project.tar".to_string(),
        kind: "project".to_string(),
        dir: Some(export_dir::PROJECT_DIR.to_string()),
        sha256: project_hash,
        size_bytes: project_size,
    }];

    // Volume trees.
    if opts.include_volumes {
        for volume in super::volume_list(&state.db, &project).await {
            let dir_rel = format!("{}/{}", export_dir::VOLUMES_DIR, tree::slug(&volume));
            let dest = stage.join(&dir_rel);
            tokio::fs::create_dir_all(&dest).await?;
            let raw = source.transfer_out(state, &TransferKind::Volume(volume.clone())).await?;
            let spool = spool_stream(raw, &tmp, "volume").await?;
            let (spool_c, dest_c) = (spool.clone(), dest.clone());
            let unpack_res = tokio::task::spawn_blocking(move || -> anyhow::Result<(String, u64)> {
                tree::unpack_tar_file(&spool_c, &dest_c, "volume", None)?;
                tree::tree_hash(&dest_c)
            })
            .await;
            let _ = tokio::fs::remove_file(&spool).await;
            let (hash, size) = unpack_res??;
            payloads.push(manifest::ExportPayload {
                name: format!("volumes/{volume}.tar"),
                kind: "volume".to_string(),
                dir: Some(dir_rel),
                sha256: hash,
                size_bytes: size,
            });
        }
    }

    // Release the snapshot hold and bring the source back before the stop-free image capture.
    drop(source_hold);
    if was_running || stopped_any {
        logs(state, project_id, "restarting source");
        let _ = start_project(axum::extract::State(state.clone()), axum::extract::Path(project_id.to_string()))
            .await
            .map_err(|e| anyhow::anyhow!("restart after export failed ({}): {}", e.status(), e.message()))?;
    } else {
        status::transition(&state.db, project_id, ProjectStatus::Stopped, &ProjectUpdateFields::default(), None)
            .await?;
    }

    // Images: layer-addressed capture into the export's OCI layout (no stop needed).
    let mut captured_images: Vec<oci::CapturedImage> = Vec::new();
    if opts.include_images {
        let refs: Vec<String> = copy_engine::project_image_refs(&state.db, &project)
            .await
            .into_iter()
            .filter(|r| r.starts_with("sha256:"))
            .collect();
        if !refs.is_empty() {
            logs(state, project_id, &format!("capturing {} uploaded image(s)", refs.len()));
            let images_root = stage.join(export_dir::IMAGES_DIR);
            for image_ref in &refs {
                let raw = source.transfer_out(state, &TransferKind::Image(image_ref.clone())).await?;
                let spool = spool_stream(raw, &tmp, "image").await?;
                let (spool_c, root_c, ref_c) = (spool.clone(), images_root.clone(), image_ref.clone());
                let captured =
                    tokio::task::spawn_blocking(move || oci::capture_image_sync(&spool_c, &ref_c, &root_c)).await??;
                let _ = tokio::fs::remove_file(&spool).await;
                captured_images.push(captured);
            }
        }
    }
    for img in m.images.iter_mut() {
        if let Some(cap) = captured_images.iter().find(|c| c.image_ref == img.r#ref) {
            img.layers = cap.layers.clone();
            img.manifest_digest = Some(cap.manifest_digest.clone());
        }
    }
    m.payloads = payloads;
    let manifest_json = serde_json::to_vec(&m)?;

    export_dir::write_manifest_files(stage, &manifest_json)?;
    export_dir::write_last_ok(stage)?;

    // Pack the bundle from the directory, then publish the directory itself.
    let tar_out = if opts.layout.packs_tar() {
        let out = exports.join(format!("{}-{}.l8b.tar.gz", project_id, chrono::Utc::now().format("%Y%m%d-%H%M%S")));
        logs(state, project_id, "packing bundle from export directory");
        export_dir::pack_bundle_from_dir(stage, &m, &manifest_json, &out, &tmp).await?;
        Some(out)
    } else {
        None
    };
    let final_dir = exports.join(project_id);
    if opts.layout.keeps_dir() {
        if let Err(e) = export_dir::commit_dir(stage, &final_dir).await {
            if let Some(out) = &tar_out {
                let _ = tokio::fs::remove_file(out).await;
            }
            return Err(e);
        }
    } else {
        let _ = tokio::fs::remove_dir_all(stage).await;
    }

    // Publish the job result: pollers must see it completed once the project is settled.
    let artifact = tar_out.as_ref().and_then(|p| p.file_name()).map(|n| n.to_string_lossy().into_owned());
    let directory = opts.layout.keeps_dir().then(|| project_id.to_string());
    let size = match &tar_out {
        Some(out) => std::fs::metadata(out).map(|meta| meta.len()).ok(),
        None => Some(tree::dir_size(&final_dir)),
    };
    let summary = artifact.clone().or_else(|| directory.clone()).unwrap_or_default();
    logs(state, project_id, &format!("export complete: {summary}"));
    if let Some(mut job) = state.export_jobs.get_mut(job_id) {
        job.status = "completed".into();
        job.artifact = artifact;
        job.directory = directory;
        job.size_bytes = size;
        job.finished_at = Some(chrono::Utc::now().timestamp());
    }

    if source != NodeRef::Local {
        crate::cloudflare_router::push_project_meta_to_agent(
            source.node_id(),
            &state.db,
            &state.node_clients,
            &state.config,
        )
        .await;
    }

    Ok(())
}

/// Spool a transfer stream to a temp file (payload entries need sizes up front).
async fn spool_stream(
    stream: std::pin::Pin<Box<dyn futures_util::Stream<Item = bytes::Bytes> + Send>>,
    tmp_dir: &std::path::Path,
    stem: &str,
) -> anyhow::Result<PathBuf> {
    use futures_util::StreamExt;
    use tokio_util::io::StreamReader;

    let path = tmp_dir.join(format!("{}-{}.tar", stem, uuid::Uuid::new_v4().simple()));
    let mut reader = StreamReader::new(stream.map(std::io::Result::Ok));
    let mut file = tokio::fs::File::create(&path).await?;
    tokio::io::copy(&mut reader, &mut file).await?;
    file.sync_all().await?;
    Ok(path)
}
