//! Agent-side full export job: snapshot project files/volumes and uploaded images,
//! pack the flat v4 archive locally, and stream it to the caller.

use std::sync::LazyLock;

use axum::{
    Json,
    extract::{Path, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};
use dashmap::DashMap;
use litebin_common::agent_api::BACKUP_TOKEN_HEADER;
use litebin_common::docker::validate_image_refs;
use litebin_common::error::ApiError;
use litebin_common::export::bundle;
use litebin_common::export::manifest::{
    ExportFlags, ExportFooter, ExportManifest, ExportPayload, MANIFEST_FORMAT, MANIFEST_VERSION,
};
use litebin_common::export::stream::file_stream;
use litebin_common::export::tree::{slug, tree_hash};
use litebin_common::types::{VolumeKind, VolumeMount, classify_volume, scope_volume_source};
use serde::{Deserialize, Serialize};

use crate::AgentState;
use crate::routes::backup::{JOB_TOKEN_HEADER, check_backup_token, read_header, safe_project_id};

#[derive(Debug, Clone, Deserialize)]
pub struct ExportJobRequest {
    pub project_id: String,
    pub manifest: ExportManifest,
    #[serde(default = "default_true")]
    pub include_env: bool,
    #[serde(default = "default_true")]
    pub include_volumes: bool,
    #[serde(default = "default_true")]
    pub include_images: bool,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize)]
pub struct ExportJobStartResponse {
    pub job_id: String,
    pub status_token: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct ExportJobStatus {
    pub job_id: String,
    pub status: String,
    pub error: Option<String>,
    pub artifact_size: Option<u64>,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone)]
struct ExportJobEntry {
    job: ExportJobStatus,
    status_token: String,
    stage_name: Option<String>,
}

const EXPORT_JOB_RETENTION_SECONDS: i64 = 24 * 60 * 60;

static EXPORT_JOBS: LazyLock<DashMap<String, ExportJobEntry>> = LazyLock::new(DashMap::new);

fn prune_expired_export_jobs(docker: &litebin_common::docker::DockerManager, now: i64) {
    let mut expired_stages = Vec::new();
    EXPORT_JOBS.retain(|_, entry| {
        if entry.job.status == "running" || entry.job.updated_at + EXPORT_JOB_RETENTION_SECONDS > now {
            return true;
        }
        if let Some(stage_name) = &entry.stage_name {
            expired_stages.push(stage_name.clone());
        }
        false
    });
    for stage_name in expired_stages {
        let docker = docker.clone();
        tokio::spawn(async move {
            if let Err(error) = docker.cleanup_export_stage(&stage_name).await {
                tracing::warn!(stage = %stage_name, error = %error, "failed to remove expired export stage");
            }
        });
    }
}

fn named_volumes_for(manifest: &ExportManifest) -> Vec<String> {
    if manifest.project.deploy_type.as_deref() == Some("compose") {
        manifest
            .volumes
            .iter()
            .map(|volume| volume.scoped_name.clone())
            .filter(|volume| classify_volume(volume) == VolumeKind::DockerVolume)
            .collect()
    } else if let Some(raw) = manifest.project.volumes.as_deref() {
        serde_json::from_str::<Vec<VolumeMount>>(raw)
            .unwrap_or_default()
            .into_iter()
            .filter_map(|volume| {
                let name = volume.name.as_deref().unwrap_or(&manifest.project.id);
                if name.starts_with('/') { None } else { Some(scope_volume_source(name, &manifest.project.id)) }
            })
            .filter(|volume| classify_volume(volume) == VolumeKind::DockerVolume)
            .collect()
    } else {
        Vec::new()
    }
}

fn safe_volume_name(volume: &str) -> bool {
    !volume.is_empty()
        && volume.len() <= 255
        && volume != "."
        && volume != ".."
        && volume.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
}

/// POST /__l8b_backup/exports — start a full export job for a scoped project.
pub async fn start_export_job(
    State(state): State<AgentState>,
    headers: HeaderMap,
    Json(req): Json<ExportJobRequest>,
) -> Result<Json<ExportJobStartResponse>, ApiError> {
    let token = read_header(&headers, BACKUP_TOKEN_HEADER)?;
    check_backup_token(token, req.project_id.trim())?;
    if !safe_project_id(&req.project_id) {
        return Err(ApiError::bad_request("invalid project_id"));
    }
    if req.manifest.format != MANIFEST_FORMAT {
        return Err(ApiError::bad_request("unsupported export manifest format"));
    }
    if req.manifest.version != MANIFEST_VERSION {
        return Err(ApiError::bad_request("unsupported export manifest version"));
    }
    if req.manifest.project.id != req.project_id {
        return Err(ApiError::bad_request("manifest project does not match project_id"));
    }

    let mut manifest = req.manifest;
    manifest.payloads.clear();
    manifest.flags = ExportFlags {
        include_env: req.include_env,
        include_volumes: req.include_volumes,
        include_images: req.include_images,
    };
    let named_volumes = if req.include_volumes {
        let volumes = named_volumes_for(&manifest);
        if volumes.iter().any(|volume| !safe_volume_name(volume)) {
            return Err(ApiError::bad_request("invalid named volume in manifest"));
        }
        volumes
    } else {
        Vec::new()
    };
    let image_refs = if req.include_images {
        let refs: Vec<String> =
            manifest.images.iter().filter(|image| image.included).map(|image| image.r#ref.clone()).collect();
        validate_image_refs(&refs).map_err(|e| ApiError::bad_request(e.to_string()))?
    } else {
        for image in &mut manifest.images {
            image.included = false;
            image.layers.clear();
            image.manifest_digest = None;
        }
        Vec::new()
    };

    let now = chrono::Utc::now().timestamp();
    prune_expired_export_jobs(&state.docker, now);
    let job_id = hex::encode(rand::random::<[u8; 16]>());
    let status_token = hex::encode(rand::random::<[u8; 32]>());
    EXPORT_JOBS.insert(
        job_id.clone(),
        ExportJobEntry {
            job: ExportJobStatus {
                job_id: job_id.clone(),
                status: "running".to_string(),
                error: None,
                artifact_size: None,
                created_at: now,
                updated_at: now,
            },
            status_token: status_token.clone(),
            stage_name: None,
        },
    );

    let docker = state.docker.clone();
    let job_id_task = job_id.clone();
    let project_id = req.project_id.clone();
    tokio::spawn(async move {
        let outcome = async {
            let stage = docker.stage_project_for_export(&project_id, &named_volumes, req.include_env).await?;
            let result = async {
                if !image_refs.is_empty() {
                    docker.preflight_images(&image_refs, &stage.host_dir).await?;
                    let images_root = stage.container_dir.join("images");
                    let captured =
                        docker.capture_images_to_dir(&image_refs, &images_root, &stage.container_dir).await?;
                    for image in &mut manifest.images {
                        if let Some(captured) = captured.iter().find(|item| item.image_ref == image.r#ref) {
                            image.layers = captured.layers.clone();
                            image.manifest_digest = Some(captured.manifest_digest.clone());
                        }
                    }
                    if manifest.images.iter().any(|image| image.included && image.manifest_digest.is_none()) {
                        anyhow::bail!("uploaded image capture incomplete");
                    }
                }

                for (index, volume) in named_volumes.iter().enumerate() {
                    let volume_root = stage.container_dir.join("volumes");
                    let source = volume_root.join(format!("v{index}"));
                    let target = volume_root.join(slug(volume));
                    if source != target {
                        tokio::fs::rename(&source, &target)
                            .await
                            .map_err(|e| anyhow::anyhow!("preparing volume {volume} payload failed: {e}"))?;
                    }
                }
                let mut payloads = Vec::new();
                let project_dir = stage.container_dir.join("project");
                let (sha256, size_bytes) =
                    tree_hash(&project_dir).map_err(|e| anyhow::anyhow!("project payload hash failed: {e}"))?;
                payloads.push(ExportPayload {
                    name: "project".to_string(),
                    kind: "project".to_string(),
                    dir: Some("project".to_string()),
                    sha256,
                    size_bytes,
                });
                for volume in &named_volumes {
                    let dir_rel = format!("volumes/{}", slug(volume));
                    let source = stage.container_dir.join(&dir_rel);
                    let (sha256, size_bytes) =
                        tree_hash(&source).map_err(|e| anyhow::anyhow!("volume {volume} payload hash failed: {e}"))?;
                    payloads.push(ExportPayload {
                        name: format!("volumes/{volume}"),
                        kind: "volume".to_string(),
                        dir: Some(dir_rel),
                        sha256,
                        size_bytes,
                    });
                }
                if manifest.images.iter().any(|image| image.included && image.manifest_digest.is_some()) {
                    let images_root = stage.container_dir.join("images");
                    if !images_root.is_dir() {
                        anyhow::bail!("image payload missing");
                    }
                    let (sha256, size_bytes) =
                        tree_hash(&images_root).map_err(|e| anyhow::anyhow!("images payload hash failed: {e}"))?;
                    payloads.push(ExportPayload {
                        name: "images".to_string(),
                        kind: "images".to_string(),
                        dir: Some("images".to_string()),
                        sha256,
                        size_bytes,
                    });
                }
                manifest.payloads.clear();
                let manifest_json = serde_json::to_vec(&manifest)?;
                let footer = ExportFooter { format: MANIFEST_FORMAT.to_string(), version: MANIFEST_VERSION, payloads };
                let out = stage.container_dir.join("bundle.l8b.tar.gz");
                bundle::write_flat_bundle(&stage.container_dir, manifest_json, footer, &out).await?;
                let artifact_size = tokio::fs::metadata(&out).await?.len();
                Ok::<(String, u64), anyhow::Error>((stage.name.clone(), artifact_size))
            }
            .await;
            match result {
                Ok(value) => Ok(value),
                Err(error) => {
                    if let Err(cleanup_error) = docker.cleanup_export_stage(&stage.name).await {
                        tracing::warn!(stage = %stage.name, error = %cleanup_error, "failed to clean export stage");
                    }
                    Err(error)
                }
            }
        }
        .await;
        let finished = chrono::Utc::now().timestamp();
        if let Some(mut entry) = EXPORT_JOBS.get_mut(&job_id_task) {
            entry.job.updated_at = finished;
            match outcome {
                Ok((stage_name, artifact_size)) => {
                    entry.job.status = "success".to_string();
                    entry.job.artifact_size = Some(artifact_size);
                    entry.stage_name = Some(stage_name);
                }
                Err(error) => {
                    entry.job.status = "failed".to_string();
                    entry.job.error = Some(error.to_string());
                }
            }
        }
    });

    Ok(Json(ExportJobStartResponse { job_id, status_token }))
}

/// GET /__l8b_backup/exports/{job_id} — poll job state with the job token.
pub async fn export_job_status(
    Path(job_id): Path<String>,
    headers: HeaderMap,
) -> Result<Json<ExportJobStatus>, ApiError> {
    let token = read_header(&headers, JOB_TOKEN_HEADER)?;
    let entry = EXPORT_JOBS.get(&job_id).ok_or_else(|| ApiError::not_found("export job not found"))?;
    if entry.status_token != token {
        return Err(ApiError::unauthorized("invalid export job token"));
    }
    Ok(Json(entry.job.clone()))
}

/// GET /__l8b_backup/exports/{job_id}/archive — stream the packed archive.
pub async fn download_export_archive(Path(job_id): Path<String>, headers: HeaderMap) -> Result<Response, ApiError> {
    let token = read_header(&headers, JOB_TOKEN_HEADER)?;
    let entry = EXPORT_JOBS
        .get(&job_id)
        .map(|entry| entry.clone())
        .ok_or_else(|| ApiError::not_found("export job not found"))?;
    if entry.status_token != token {
        return Err(ApiError::unauthorized("invalid export job token"));
    }
    if entry.job.status != "success" {
        return Err(ApiError::conflict("export job is not complete"));
    }
    let stage_name = entry.stage_name.ok_or_else(|| ApiError::not_found("export archive is not available"))?;
    let path = litebin_common::types::projects_dir().join(&stage_name).join("bundle.l8b.tar.gz");
    let meta =
        tokio::fs::metadata(&path).await.map_err(|e| ApiError::not_found(format!("export archive not found: {e}")))?;
    let body = axum::body::Body::from_stream(file_stream(path));
    let headers =
        [(header::CONTENT_TYPE, "application/gzip".to_string()), (header::CONTENT_LENGTH, meta.len().to_string())];
    Ok((StatusCode::OK, headers, body).into_response())
}

/// DELETE /__l8b_backup/exports/{job_id} — remove the job and its staged files.
pub async fn delete_export_job(
    State(state): State<AgentState>,
    Path(job_id): Path<String>,
    headers: HeaderMap,
) -> Result<Json<serde_json::Value>, ApiError> {
    let token = read_header(&headers, JOB_TOKEN_HEADER)?;
    let entry = EXPORT_JOBS
        .get(&job_id)
        .map(|entry| entry.clone())
        .ok_or_else(|| ApiError::not_found("export job not found"))?;
    if entry.status_token != token {
        return Err(ApiError::unauthorized("invalid export job token"));
    }
    if entry.job.status == "running" {
        return Err(ApiError::conflict("export job is still running"));
    }
    if let Some(stage_name) = entry.stage_name.as_deref() {
        state
            .docker
            .cleanup_export_stage(stage_name)
            .await
            .map_err(|e| ApiError::internal(format!("export stage cleanup failed: {e}")))?;
    }
    EXPORT_JOBS.remove(&job_id);
    Ok(Json(serde_json::json!({ "deleted": job_id })))
}

#[cfg(test)]
mod tests {
    use super::*;
    use litebin_common::export::manifest::ExportProject;

    fn base_manifest(project_id: &str) -> ExportManifest {
        ExportManifest {
            format: MANIFEST_FORMAT.to_string(),
            version: MANIFEST_VERSION,
            created_at: 1,
            source: litebin_common::export::manifest::ExportSource {
                master_version: "test".to_string(),
                node_id: "local".to_string(),
                architecture: None,
            },
            project: ExportProject {
                id: project_id.to_string(),
                name: None,
                description: None,
                is_background: false,
                image: None,
                internal_port: None,
                cmd: None,
                memory_limit_mb: None,
                cpu_limit: None,
                auto_stop_enabled: true,
                auto_stop_timeout_mins: 15,
                auto_start_enabled: false,
                allow_raw_ports: false,
                allow_docker_access: false,
                volumes: Some(r#"[{"path":"/data","name":"data"}]"#.to_string()),
                deploy_type: Some("image".to_string()),
                custom_domain: None,
            },
            services: Vec::new(),
            volumes: Vec::new(),
            images: Vec::new(),
            routes: Vec::new(),
            capabilities: Vec::new(),
            payloads: Vec::new(),
            flags: ExportFlags { include_env: true, include_volumes: true, include_images: true },
        }
    }

    #[test]
    fn derives_named_volumes_for_compose_and_single_image() {
        let mut manifest = base_manifest("app");
        manifest.project.deploy_type = Some("compose".to_string());
        manifest.volumes = vec![
            litebin_common::export::manifest::ExportVolume {
                scoped_name: "litebin_app_data".to_string(),
                service_name: "app".to_string(),
                container_path: None,
            },
            litebin_common::export::manifest::ExportVolume {
                scoped_name: "/host/data".to_string(),
                service_name: "app".to_string(),
                container_path: None,
            },
            litebin_common::export::manifest::ExportVolume {
                scoped_name: "projects/app/data".to_string(),
                service_name: "app".to_string(),
                container_path: None,
            },
        ];
        assert_eq!(named_volumes_for(&manifest), vec!["litebin_app_data".to_string()]);

        let single = base_manifest("app");
        assert_eq!(named_volumes_for(&single), vec!["litebin_app_data".to_string()]);
    }
}
