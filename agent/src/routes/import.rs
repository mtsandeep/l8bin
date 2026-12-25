//! Direct agent import jobs: accept a flat-v4 bundle and restore it locally.

use std::path::PathBuf;
use std::sync::LazyLock;

use axum::{
    Json,
    body::Body,
    extract::{Path, Query, State},
    http::HeaderMap,
};
use dashmap::DashMap;
use futures_util::StreamExt;
use litebin_common::agent_api::{BACKUP_TOKEN_HEADER, ImageRefRepoint};
use litebin_common::docker::TransferKind;
use litebin_common::error::ApiError;
use litebin_common::export::manifest::{ExportManifest, MANIFEST_VERSION};
use litebin_common::export::restore::{RestoreOptions, restore_existing_project};
use litebin_common::export::{bundle, stream, tree};
use litebin_common::image_layout::write_image_bundle_tar;
use litebin_common::types::rescope_volume;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;

use crate::AgentState;
use crate::routes::backup::{
    JOB_TOKEN_HEADER, check_import_token, check_restore_token, check_stage_token, read_header, safe_project_id,
};

const JOB_RETENTION_SECONDS: i64 = 24 * 60 * 60;

#[derive(Debug, Clone, Deserialize)]
pub struct ImportQuery {
    pub project_id: String,
    pub old_project_id: String,
    #[serde(default = "default_true")]
    pub include_env: bool,
    #[serde(default = "default_true")]
    pub include_volumes: bool,
    #[serde(default)]
    pub replace_existing: bool,
    #[serde(default = "default_true")]
    pub include_files: bool,
    #[serde(default = "default_true")]
    pub include_images: bool,
    #[serde(default)]
    pub allow_project_mismatch: bool,
    #[serde(default)]
    pub include_config: bool,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize)]
pub struct ImportJobStartResponse {
    pub job_id: String,
    pub status_token: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct ImportJobStatus {
    pub job_id: String,
    pub status: String,
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub image_repoints: Vec<ImageRefRepoint>,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone)]
struct ImportJobEntry {
    job: ImportJobStatus,
    status_token: String,
}

static IMPORT_JOBS: LazyLock<DashMap<String, ImportJobEntry>> = LazyLock::new(DashMap::new);

fn prune_expired(now: i64) {
    IMPORT_JOBS.retain(|_, entry| entry.job.updated_at + JOB_RETENTION_SECONDS > now || entry.job.status == "running");
}

/// POST /__l8b_backup/imports — stream a flat-v4 bundle and start restore.
pub async fn start_import_job(
    State(state): State<AgentState>,
    Query(q): Query<ImportQuery>,
    headers: HeaderMap,
    body: Body,
) -> Result<Json<ImportJobStartResponse>, ApiError> {
    let token = read_header(&headers, BACKUP_TOKEN_HEADER)?;
    if q.replace_existing {
        check_restore_token(token, q.project_id.trim())?;
    } else {
        check_import_token(token, q.project_id.trim())?;
    }
    if !safe_project_id(&q.project_id) {
        return Err(ApiError::bad_request("invalid project_id"));
    }
    if !safe_project_id(&q.old_project_id) {
        return Err(ApiError::bad_request("invalid old_project_id"));
    }
    let restore_options = RestoreOptions {
        include_files: q.include_files,
        include_env: q.include_env,
        include_volumes: q.include_volumes,
        include_images: q.include_images,
        include_config: q.include_config,
    };
    if q.replace_existing {
        restore_options.validate().map_err(|error| ApiError::bad_request(error.to_string()))?;
    }

    let now = chrono::Utc::now().timestamp();
    prune_expired(now);
    let job_id = hex::encode(rand::random::<[u8; 16]>());
    let status_token = hex::encode(rand::random::<[u8; 32]>());
    let work_dir = litebin_common::types::projects_dir().join(format!(".l8b-import-{job_id}"));
    let archive_path = work_dir.join("bundle.l8b.tar.gz");
    tokio::fs::create_dir_all(&work_dir)
        .await
        .map_err(|e| ApiError::internal(format!("creating import work dir failed: {e}")))?;

    let uploaded = async {
        let mut file = tokio::fs::File::create(&archive_path)
            .await
            .map_err(|e| anyhow::anyhow!("creating import bundle file failed: {e}"))?;
        let mut chunks = body.into_data_stream();
        while let Some(chunk) = chunks.next().await {
            let bytes = chunk.map_err(|e| anyhow::anyhow!("reading import bundle failed: {e}"))?;
            file.write_all(&bytes).await.map_err(|e| anyhow::anyhow!("writing import bundle failed: {e}"))?;
        }
        file.flush().await.map_err(|e| anyhow::anyhow!("flushing import bundle failed: {e}"))?;
        anyhow::Ok(())
    }
    .await;
    if let Err(error) = uploaded {
        let _ = tokio::fs::remove_dir_all(&work_dir).await;
        return Err(ApiError::internal(format!("import upload failed: {error}")));
    }

    let manifest = match bundle::read_manifest(&archive_path).await {
        Ok(manifest) => manifest,
        Err(error) => {
            let _ = tokio::fs::remove_dir_all(&work_dir).await;
            return Err(ApiError::bad_request(format!("invalid import bundle: {error}")));
        }
    };
    if manifest.format != litebin_common::export::manifest::MANIFEST_FORMAT {
        let _ = tokio::fs::remove_dir_all(&work_dir).await;
        return Err(ApiError::bad_request("unsupported import bundle format"));
    }
    if manifest.version != MANIFEST_VERSION {
        let _ = tokio::fs::remove_dir_all(&work_dir).await;
        return Err(ApiError::bad_request(format!(
            "unsupported archive manifest v{} (expected v{MANIFEST_VERSION})",
            manifest.version
        )));
    }
    if q.replace_existing {
        if manifest.project.id != q.project_id && !q.allow_project_mismatch {
            let _ = tokio::fs::remove_dir_all(&work_dir).await;
            return Err(ApiError::bad_request("bundle project id does not match restore target"));
        }
    } else if manifest.project.id != q.old_project_id {
        let _ = tokio::fs::remove_dir_all(&work_dir).await;
        return Err(ApiError::bad_request("bundle project id does not match old_project_id"));
    }

    IMPORT_JOBS.insert(
        job_id.clone(),
        ImportJobEntry {
            job: ImportJobStatus {
                job_id: job_id.clone(),
                status: "running".to_string(),
                error: None,
                image_repoints: Vec::new(),
                created_at: now,
                updated_at: now,
            },
            status_token: status_token.clone(),
        },
    );

    let docker = state.docker.clone();
    let job_id_task = job_id.clone();
    let new_id = q.project_id.clone();
    let old_id = q.old_project_id.clone();
    let include_env = q.include_env;
    let include_volumes = q.include_volumes;
    let include_config = q.include_config;
    let replace_existing = q.replace_existing;
    tokio::spawn(async move {
        let outcome = if replace_existing {
            run_replace_job(
                &docker,
                &work_dir,
                &archive_path,
                &new_id,
                RestoreOptions {
                    include_files: q.include_files,
                    include_env: q.include_env,
                    include_volumes: q.include_volumes,
                    include_images: q.include_images,
                    include_config,
                },
            )
            .await
        } else {
            run_import_job(&docker, &work_dir, &archive_path, &old_id, &new_id, include_env, include_volumes).await
        };
        let _ = tokio::fs::remove_dir_all(&work_dir).await;
        let finished = chrono::Utc::now().timestamp();
        if let Some(mut entry) = IMPORT_JOBS.get_mut(&job_id_task) {
            entry.job.updated_at = finished;
            match outcome {
                Ok(repoints) => {
                    entry.job.status = "success".to_string();
                    entry.job.image_repoints = repoints;
                }
                Err(error) => {
                    entry.job.status = "failed".to_string();
                    entry.job.error = Some(error.to_string());
                }
            }
        }
    });

    Ok(Json(ImportJobStartResponse { job_id, status_token }))
}

/// GET /__l8b_backup/imports/{job_id} — poll import job state.
pub async fn import_job_status(
    Path(job_id): Path<String>,
    headers: HeaderMap,
) -> Result<Json<ImportJobStatus>, ApiError> {
    let token = read_header(&headers, JOB_TOKEN_HEADER)?;
    prune_expired(chrono::Utc::now().timestamp());
    let entry = IMPORT_JOBS.get(&job_id).ok_or_else(|| ApiError::not_found("import job not found"))?;
    if entry.status_token != token {
        return Err(ApiError::unauthorized("invalid import job token"));
    }
    Ok(Json(entry.job.clone()))
}

/// DELETE /__l8b_backup/imports/{job_id} — drop a completed import job.
pub async fn delete_import_job(
    Path(job_id): Path<String>,
    headers: HeaderMap,
) -> Result<Json<serde_json::Value>, ApiError> {
    let token = read_header(&headers, JOB_TOKEN_HEADER)?;
    let entry = IMPORT_JOBS
        .get(&job_id)
        .map(|entry| entry.clone())
        .ok_or_else(|| ApiError::not_found("import job not found"))?;
    if entry.status_token != token {
        return Err(ApiError::unauthorized("invalid import job token"));
    }
    if entry.job.status == "running" {
        return Err(ApiError::conflict("import job is still running"));
    }
    IMPORT_JOBS.remove(&job_id);
    Ok(Json(serde_json::json!({ "deleted": job_id })))
}

async fn run_replace_job(
    docker: &litebin_common::docker::DockerManager,
    work_dir: &std::path::Path,
    archive_path: &std::path::Path,
    project_id: &str,
    options: RestoreOptions,
) -> anyhow::Result<Vec<ImageRefRepoint>> {
    let extract_root = work_dir.join("extract");
    let spool_root = work_dir.join("spool");
    tokio::fs::create_dir_all(&spool_root).await?;
    let (manifest, footer) = bundle::extract_flat_bundle(archive_path, &extract_root).await?;
    if manifest.version != MANIFEST_VERSION {
        anyhow::bail!("unsupported archive manifest v{} (expected v{MANIFEST_VERSION})", manifest.version);
    }
    restore_existing_project(docker, &extract_root, &spool_root, &manifest, &footer, project_id, options).await
}

async fn run_import_job(
    docker: &litebin_common::docker::DockerManager,
    work_dir: &std::path::Path,
    archive_path: &std::path::Path,
    old_id: &str,
    new_id: &str,
    include_env: bool,
    include_volumes: bool,
) -> anyhow::Result<Vec<ImageRefRepoint>> {
    let extract_root = work_dir.join("extract");
    let spool_root = work_dir.join("spool");
    tokio::fs::create_dir_all(&spool_root).await?;
    let (manifest, footer) = bundle::extract_flat_bundle(archive_path, &extract_root).await?;
    if manifest.version != MANIFEST_VERSION {
        anyhow::bail!("unsupported archive manifest v{} (expected v{MANIFEST_VERSION})", manifest.version);
    }
    if manifest.project.id != old_id {
        anyhow::bail!("bundle project id does not match import target");
    }

    let project_dir = extract_root.join(litebin_common::export::staging::PROJECT_DIR);
    filter_project_env(&project_dir, include_env)?;
    let project_spool = spool_root.join("project.tar");
    tree::pack_tree_tar(&project_dir, new_id, &project_spool)?;
    {
        let stream = stream::file_stream(project_spool.clone()).map(|chunk| chunk.unwrap_or_default());
        docker
            .transfer_import(&TransferKind::ProjectDir(new_id.to_string()), docker.projects_host_dir(), stream)
            .await?;
    }
    let _ = tokio::fs::remove_file(&project_spool).await;

    if include_volumes {
        for payload in footer.payloads.iter().filter(|payload| payload.kind == "volume") {
            let Some(scoped) = payload.name.strip_prefix("volumes/") else {
                anyhow::bail!("invalid volume payload name '{}'", payload.name);
            };
            let dir_rel = payload.dir.as_deref().unwrap_or_default();
            let source = extract_root.join(dir_rel);
            let spool = spool_root.join(format!("volume-{}.tar", rand::random::<u64>()));
            tree::pack_tree_tar(&source, "volume", &spool)?;
            let to = rescope_volume(scoped, old_id, new_id);
            {
                let stream = stream::file_stream(spool.clone()).map(|chunk| chunk.unwrap_or_default());
                docker.transfer_import(&TransferKind::Volume(to), docker.projects_host_dir(), stream).await?;
            }
            let _ = tokio::fs::remove_file(&spool).await;
        }
    }

    let mut repoints = Vec::new();
    if let Some(images_root) = manifest_images_root(&extract_root, &manifest) {
        for image in manifest.images.iter().filter(|image| image.included) {
            let Some(digest) = image.manifest_digest.as_deref() else {
                anyhow::bail!("included image {} has no manifest digest", image.r#ref);
            };
            let spool = spool_root.join(format!("image-{}.tar", rand::random::<u64>()));
            write_image_bundle_tar(&images_root, digest, &spool)?;
            let loaded = docker.load_image(stream::file_stream(spool.clone()).boxed()).await?;
            let effective = match docker.inspect_image_id(&image.r#ref).await {
                Ok(id) => id,
                Err(_) => loaded
                    .first()
                    .cloned()
                    .ok_or_else(|| anyhow::anyhow!("image load reported no reference for {}", image.r#ref))?,
            };
            if effective != image.r#ref {
                repoints.push(ImageRefRepoint { from: image.r#ref.clone(), to: effective });
            }
            let _ = tokio::fs::remove_file(&spool).await;
        }
    }
    Ok(repoints)
}

fn filter_project_env(project_dir: &std::path::Path, include_env: bool) -> anyhow::Result<()> {
    let Ok(entries) = std::fs::read_dir(project_dir) else { return Ok(()) };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name == ".env.l8bin" || (!include_env && name.starts_with(".env")) {
            let path = entry.path();
            let meta = std::fs::symlink_metadata(&path)?;
            if meta.is_dir() {
                std::fs::remove_dir_all(&path)?;
            } else {
                std::fs::remove_file(&path)?;
            }
        }
    }
    Ok(())
}

fn manifest_images_root(extract_root: &std::path::Path, manifest: &ExportManifest) -> Option<std::path::PathBuf> {
    let root = extract_root.join(litebin_common::export::staging::IMAGES_DIR);
    (manifest.images.iter().any(|image| image.included) && root.is_dir()).then_some(root)
}

#[derive(Debug, Clone, Deserialize)]
pub struct StageImportQuery {
    pub project_id: String,
    pub old_project_id: String,
    pub session_id: String,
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
    pub bundle_size: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct StageImportStartResponse {
    pub stage_job_id: String,
    pub stage_status_token: String,
    pub manifest_sha256: String,
    pub bundle_sha256: String,
    pub size_bytes: u64,
    pub state: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct StageImportStatus {
    pub stage_job_id: String,
    pub session_id: String,
    pub project_id: String,
    pub old_project_id: String,
    pub state: String,
    pub manifest_sha256: String,
    pub bundle_sha256: String,
    pub size_bytes: u64,
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rolled_back: Option<bool>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub image_repoints: Vec<ImageRefRepoint>,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone)]
struct StageJobEntry {
    job: StageImportStatus,
    status_token: String,
    work_dir: PathBuf,
    archive_path: PathBuf,
    options: RestoreOptions,
    allow_project_mismatch: bool,
}

static STAGE_JOBS: LazyLock<DashMap<String, StageJobEntry>> = LazyLock::new(DashMap::new);

fn prune_stage_jobs(now: i64) {
    STAGE_JOBS.retain(|_, entry| {
        if matches!(entry.job.state.as_str(), "applying" | "running") {
            return true;
        }
        entry.job.updated_at + JOB_RETENTION_SECONDS > now
    });
}

async fn free_space_bytes(path: &std::path::Path) -> anyhow::Result<u64> {
    let path = path.to_path_buf();
    let output = tokio::task::spawn_blocking(move || std::process::Command::new("df").arg("-Pk").arg(&path).output())
        .await
        .map_err(|e| anyhow::anyhow!("space preflight task failed: {e}"))??;
    if !output.status.success() {
        anyhow::bail!("space preflight failed: {}", String::from_utf8_lossy(&output.stderr).trim());
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let available = text
        .lines()
        .nth(1)
        .and_then(|line| line.split_whitespace().nth(3))
        .and_then(|value| value.parse::<u64>().ok())
        .ok_or_else(|| anyhow::anyhow!("space preflight produced no size"))?;
    Ok(available.saturating_mul(1024))
}

/// POST /__l8b_backup/imports/stage — upload a replace bundle without applying it.
pub async fn stage_import_job(
    State(_state): State<AgentState>,
    Query(q): Query<StageImportQuery>,
    headers: HeaderMap,
    body: Body,
) -> Result<Json<StageImportStartResponse>, ApiError> {
    let token = read_header(&headers, BACKUP_TOKEN_HEADER)?;
    check_stage_token(token, q.project_id.trim())?;
    for id in [&q.project_id, &q.old_project_id, &q.session_id] {
        if !safe_project_id(id) {
            return Err(ApiError::bad_request("invalid staged import identifier"));
        }
    }
    if q.bundle_size == 0 {
        return Err(ApiError::bad_request("bundle_size is required"));
    }
    let projects_root = litebin_common::types::projects_dir();
    let available = free_space_bytes(&projects_root).await.map_err(|e| ApiError::bad_request(e.to_string()))?;
    let required = q.bundle_size.saturating_add(q.bundle_size / 10).max(256 * 1024 * 1024);
    if available < required {
        return Err(ApiError::bad_request(format!(
            "insufficient agent staging space: need {}, free {}",
            required, available
        )));
    }

    let now = chrono::Utc::now().timestamp();
    prune_stage_jobs(now);
    let stage_job_id = hex::encode(rand::random::<[u8; 16]>());
    let status_token = hex::encode(rand::random::<[u8; 32]>());
    let work_dir = projects_root.join(format!(".l8b-staging-{stage_job_id}"));
    let archive_path = work_dir.join("bundle.l8b.tar.gz");
    tokio::fs::create_dir_all(&work_dir)
        .await
        .map_err(|e| ApiError::internal(format!("creating staging dir failed: {e}")))?;

    let uploaded = async {
        let mut file = tokio::fs::File::create(&archive_path)
            .await
            .map_err(|e| anyhow::anyhow!("creating staged bundle failed: {e}"))?;
        let mut hasher = Sha256::new();
        let mut size = 0u64;
        let mut chunks = body.into_data_stream();
        while let Some(chunk) = chunks.next().await {
            let bytes = chunk.map_err(|e| anyhow::anyhow!("reading staged bundle failed: {e}"))?;
            hasher.update(&bytes);
            size = size.saturating_add(bytes.len() as u64);
            file.write_all(&bytes).await.map_err(|e| anyhow::anyhow!("writing staged bundle failed: {e}"))?;
        }
        file.flush().await.map_err(|e| anyhow::anyhow!("flushing staged bundle failed: {e}"))?;
        anyhow::Ok((hasher.finalize().to_vec(), size))
    }
    .await;
    let (bundle_hash, size_bytes) = match uploaded {
        Ok(value) if value.1 == q.bundle_size => value,
        Ok((_hash, size)) => {
            let _ = tokio::fs::remove_dir_all(&work_dir).await;
            return Err(ApiError::bad_request(format!(
                "staged bundle size mismatch (got {size}, expected {})",
                q.bundle_size
            )));
        }
        Err(error) => {
            let _ = tokio::fs::remove_dir_all(&work_dir).await;
            return Err(ApiError::internal(format!("staged upload failed: {error}")));
        }
    };
    let bundle_sha256 = hex::encode(bundle_hash);
    let (manifest, manifest_bytes) = match bundle::read_manifest_with_bytes(&archive_path).await {
        Ok(value) => value,
        Err(error) => {
            let _ = tokio::fs::remove_dir_all(&work_dir).await;
            return Err(ApiError::bad_request(format!("invalid staged bundle: {error}")));
        }
    };
    let manifest_sha256 = hex::encode(Sha256::digest(&manifest_bytes));
    let options = RestoreOptions {
        include_files: q.include_files,
        include_env: q.include_env,
        include_volumes: q.include_volumes,
        include_images: q.include_images,
        include_config: q.include_config,
    };
    if options.validate().is_err() {
        let _ = tokio::fs::remove_dir_all(&work_dir).await;
        return Err(ApiError::bad_request("invalid staged restore options"));
    }
    if manifest.project.id != q.old_project_id && !q.allow_project_mismatch {
        let _ = tokio::fs::remove_dir_all(&work_dir).await;
        return Err(ApiError::bad_request("bundle project id does not match restore target"));
    }

    let job = StageImportStatus {
        stage_job_id: stage_job_id.clone(),
        session_id: q.session_id.clone(),
        project_id: q.project_id.clone(),
        old_project_id: q.old_project_id.clone(),
        state: "staged".to_string(),
        manifest_sha256,
        bundle_sha256,
        size_bytes,
        error: None,
        rolled_back: None,
        image_repoints: Vec::new(),
        created_at: now,
        updated_at: now,
    };
    STAGE_JOBS.insert(
        stage_job_id.clone(),
        StageJobEntry {
            job,
            status_token: status_token.clone(),
            work_dir,
            archive_path,
            options,
            allow_project_mismatch: q.allow_project_mismatch,
        },
    );
    let metadata = STAGE_JOBS.get(&stage_job_id).map(|entry| entry.job.clone()).ok_or_else(|| {
        let _ = STAGE_JOBS.remove(&stage_job_id);
        ApiError::internal("staged job registration failed")
    })?;
    Ok(Json(StageImportStartResponse {
        stage_job_id,
        stage_status_token: status_token,
        manifest_sha256: metadata.manifest_sha256,
        bundle_sha256: metadata.bundle_sha256,
        size_bytes: metadata.size_bytes,
        state: metadata.state,
    }))
}

/// GET /__l8b_backup/imports/stage/{stage_job_id} — poll staged/apply state.
pub async fn stage_import_status(
    Path(stage_job_id): Path<String>,
    headers: HeaderMap,
) -> Result<Json<StageImportStatus>, ApiError> {
    let token = read_header(&headers, JOB_TOKEN_HEADER)?;
    prune_stage_jobs(chrono::Utc::now().timestamp());
    let entry = STAGE_JOBS.get(&stage_job_id).ok_or_else(|| ApiError::not_found("staged job not found"))?;
    if entry.status_token != token {
        return Err(ApiError::unauthorized("invalid staged job token"));
    }
    Ok(Json(entry.job.clone()))
}

/// POST /__l8b_backup/imports/stage/{stage_job_id}/apply — start the staged replace.
pub async fn apply_staged_import(
    State(state): State<AgentState>,
    Path(stage_job_id): Path<String>,
    Query(q): Query<StageImportQuery>,
    headers: HeaderMap,
) -> Result<Json<StageImportStartResponse>, ApiError> {
    let _ = state;
    let token = read_header(&headers, BACKUP_TOKEN_HEADER)?;
    check_restore_token(token, q.project_id.trim())?;
    let job_token = read_header(&headers, JOB_TOKEN_HEADER)?;
    let Some(mut entry) = STAGE_JOBS.get_mut(&stage_job_id) else {
        return Err(ApiError::not_found("staged job not found"));
    };
    if entry.status_token != job_token {
        return Err(ApiError::unauthorized("invalid staged job token"));
    }
    if entry.job.state != "staged"
        || entry.job.session_id != q.session_id
        || entry.job.project_id != q.project_id
        || entry.job.old_project_id != q.old_project_id
    {
        return Err(ApiError::conflict("staged job is not ready for this restore session"));
    }
    let options = RestoreOptions {
        include_files: q.include_files,
        include_env: q.include_env,
        include_volumes: q.include_volumes,
        include_images: q.include_images,
        include_config: q.include_config,
    };
    if options != entry.options {
        return Err(ApiError::bad_request("apply options differ from staged options"));
    }
    entry.job.state = "applying".to_string();
    entry.job.error = None;
    entry.job.rolled_back = None;
    entry.job.image_repoints.clear();
    entry.job.updated_at = chrono::Utc::now().timestamp();

    let job = entry.job.clone();
    let status_token = entry.status_token.clone();
    let work_dir = entry.work_dir.clone();
    let archive_path = entry.archive_path.clone();
    let allow_project_mismatch = entry.allow_project_mismatch;
    let project_id = q.project_id.clone();
    let old_project_id = q.old_project_id.clone();
    drop(entry);

    if manifest_project_id(&archive_path).await.as_deref() != Some(old_project_id.as_str()) && !allow_project_mismatch {
        let _ = tokio::fs::remove_dir_all(&work_dir).await;
        STAGE_JOBS.remove(&stage_job_id);
        return Err(ApiError::bad_request("bundle project id does not match restore target"));
    }

    let docker = state.docker.clone();
    let job_id_task = stage_job_id.clone();
    tokio::spawn(async move {
        let outcome = run_replace_job(&docker, &work_dir, &archive_path, &project_id, options).await;
        let _ = tokio::fs::remove_dir_all(&work_dir).await;
        let finished = chrono::Utc::now().timestamp();
        if let Some(mut entry) = STAGE_JOBS.get_mut(&job_id_task) {
            entry.job.updated_at = finished;
            match outcome {
                Ok(repoints) => {
                    entry.job.state = "completed".to_string();
                    entry.job.image_repoints = repoints;
                }
                Err(error) => {
                    let text = error.to_string();
                    entry.job.state = "failed".to_string();
                    entry.job.error = Some(text.clone());
                    entry.job.rolled_back = Some(!text.contains("rollback issues"));
                }
            }
        }
    });

    Ok(Json(StageImportStartResponse {
        stage_job_id,
        stage_status_token: status_token,
        manifest_sha256: job.manifest_sha256,
        bundle_sha256: job.bundle_sha256,
        size_bytes: job.size_bytes,
        state: "applying".to_string(),
    }))
}

/// DELETE /__l8b_backup/imports/stage/{stage_job_id} — delete staged files.
pub async fn delete_staged_import(
    Path(stage_job_id): Path<String>,
    headers: HeaderMap,
) -> Result<Json<serde_json::Value>, ApiError> {
    let token = read_header(&headers, JOB_TOKEN_HEADER)?;
    let entry = STAGE_JOBS
        .get(&stage_job_id)
        .map(|entry| entry.clone())
        .ok_or_else(|| ApiError::not_found("staged job not found"))?;
    if entry.status_token != token {
        return Err(ApiError::unauthorized("invalid staged job token"));
    }
    if entry.job.state == "applying" {
        return Err(ApiError::conflict("staged job is applying"));
    }
    let _ = tokio::fs::remove_dir_all(&entry.work_dir).await;
    STAGE_JOBS.remove(&stage_job_id);
    Ok(Json(serde_json::json!({ "deleted": stage_job_id })))
}

async fn manifest_project_id(path: &std::path::Path) -> Option<String> {
    bundle::read_manifest(path).await.ok().map(|manifest| manifest.project.id)
}
