use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

use bollard::models::{ContainerCreateBody, HostConfig};
use bollard::query_parameters::{CreateContainerOptions, LogsOptions, RemoveContainerOptions, StartContainerOptions};
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::DockerManager;
use crate::image_layout::{ImageManifest, capture_image_stream_sync};

const BACKUP_TIMEOUT: Duration = Duration::from_secs(6 * 60 * 60);
const INIT_TIMEOUT: Duration = Duration::from_secs(120);
const HELPER_PREFIX: &str = "l8b-rustic-";
const COPY_HELPER_PREFIX: &str = "l8b-backup-copy-";
const BUSYBOX_IMAGE: &str = "busybox:1.36";
const STAGE_BUFFER_MIN: u64 = 256 * 1024 * 1024;

/// Persistent per-node OCI image cache, under the projects dir, per project.
/// Unchanged images skip the docker export; rustic's parent-snapshot walk
/// reuses their (stable-mtime) files instead of re-hashing them.
const IMAGE_CACHE_DIR: &str = ".l8b-image-cache";
/// Persistent per-node Rustic metadata/index cache, under the projects dir.
/// Avoids re-downloading repository indexes on every ephemeral helper run.
const RUSTIC_CACHE_DIR: &str = ".l8b-rustic-cache";

fn image_cache_meta_path(cache_root: &Path, image_ref: &str) -> PathBuf {
    let hex = image_ref.strip_prefix("sha256:").unwrap_or(image_ref);
    cache_root.join("meta").join(format!("{hex}.json"))
}

/// Return the cached capture for `image_ref` only if its meta and every blob the
/// OCI manifest references are still present — otherwise treat as a cache miss.
fn read_cached_image(cache_root: &Path, image_ref: &str) -> Option<RusticCapturedImage> {
    let meta_path = image_cache_meta_path(cache_root, image_ref);
    let raw = std::fs::read(meta_path).ok()?;
    let meta: RusticCapturedImage = serde_json::from_slice(&raw).ok()?;
    let manifest_hex = meta.manifest_digest.strip_prefix("sha256:")?;
    let blob = |hex: &str| cache_root.join("blobs").join("sha256").join(hex);
    let manifest_bytes = std::fs::read(blob(manifest_hex)).ok()?;
    let manifest: ImageManifest = serde_json::from_slice(&manifest_bytes).ok()?;
    for desc in std::iter::once(&manifest.config).chain(manifest.layers.iter()) {
        let hex = desc.digest.strip_prefix("sha256:")?;
        if !blob(hex).is_file() {
            return None;
        }
    }
    Some(meta)
}

fn write_cached_image_meta(cache_root: &Path, captured: &RusticCapturedImage) -> anyhow::Result<()> {
    let path = image_cache_meta_path(cache_root, &captured.image_ref);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(&path, serde_json::to_vec(captured)?)?;
    Ok(())
}

fn collect_referenced_blobs(cache_root: &Path, images: &[RusticCapturedImage]) -> HashSet<String> {
    let mut keep_blobs: HashSet<String> = HashSet::new();
    let blobs_dir = cache_root.join("blobs").join("sha256");
    for img in images {
        if let Some(manifest_hex) = img.manifest_digest.strip_prefix("sha256:") {
            keep_blobs.insert(manifest_hex.to_string());
            if let Ok(bytes) = std::fs::read(blobs_dir.join(manifest_hex))
                && let Ok(manifest) = serde_json::from_slice::<ImageManifest>(&bytes)
            {
                if let Some(hex) = manifest.config.digest.strip_prefix("sha256:") {
                    keep_blobs.insert(hex.to_string());
                }
                for layer in &manifest.layers {
                    if let Some(hex) = layer.digest.strip_prefix("sha256:") {
                        keep_blobs.insert(hex.to_string());
                    }
                }
            }
        }
    }
    keep_blobs
}

/// Total size of blobs in this project's cache directory that are not referenced
/// by `keep_hits` (and will therefore be pruned after capturing pending images).
fn reclaimable_cache_bytes(cache_root: &Path, keep_hits: &[RusticCapturedImage]) -> u64 {
    let keep_blobs = collect_referenced_blobs(cache_root, keep_hits);
    let blobs_dir = cache_root.join("blobs").join("sha256");
    let Ok(entries) = std::fs::read_dir(&blobs_dir) else { return 0 };
    let mut total = 0u64;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if keep_blobs.contains(name_str.as_ref()) {
            continue;
        }
        if let Ok(meta) = entry.metadata()
            && meta.is_file()
        {
            total = total.saturating_add(meta.len());
        }
    }
    total
}

/// Remove cached image metadata, orphaned OCI blobs, stale `.tmp-*` files,
/// and stale `index.json` descriptors not referenced by `keep`.
fn prune_image_cache(cache_root: &Path, keep: &[RusticCapturedImage]) {
    let keep_refs: HashSet<&str> = keep.iter().map(|img| img.image_ref.as_str()).collect();
    let keep_manifests: HashSet<&str> = keep.iter().map(|img| img.manifest_digest.as_str()).collect();
    let keep_blobs = collect_referenced_blobs(cache_root, keep);
    let blobs_dir = cache_root.join("blobs").join("sha256");
    if let Ok(entries) = std::fs::read_dir(cache_root.join("meta")) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name_str = name.to_string_lossy();
            let Some(hex) = name_str.strip_suffix(".json") else { continue };
            let image_ref = format!("sha256:{hex}");
            if !keep_refs.contains(image_ref.as_str()) {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }
    if let Ok(entries) = std::fs::read_dir(&blobs_dir) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name_str = name.to_string_lossy();
            if name_str.starts_with(".tmp-") || !keep_blobs.contains(name_str.as_ref()) {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }
    let index_path = cache_root.join(crate::image_layout::OCI_INDEX_FILE);
    if index_path.is_file() {
        let mut index = crate::image_layout::read_index(cache_root);
        let before = index.manifests.len();
        index.manifests.retain(|desc| keep_manifests.contains(desc.digest.as_str()));
        if index.manifests.len() != before
            && let Err(error) = crate::image_layout::write_index(cache_root, &index)
        {
            tracing::warn!(cache = %cache_root.display(), error = %error, "failed to rewrite pruned OCI index.json");
        }
    }
}

/// Remove the persistent uploaded-image cache directory for a project.
/// Safe to call when the project no longer has uploaded images or is deleted.
pub fn remove_project_image_cache(project_id: &str) {
    let cache_path = crate::types::projects_dir().join(IMAGE_CACHE_DIR).join(crate::export::tree::slug(project_id));
    if cache_path.exists()
        && let Err(error) = std::fs::remove_dir_all(&cache_path)
    {
        tracing::warn!(project = %project_id, cache = %cache_path.display(), error = %error, "failed to remove project image cache");
    }
}

fn dir_size_bytes(path: &Path) -> u64 {
    let Ok(meta) = std::fs::symlink_metadata(path) else { return 0 };
    if meta.is_file() {
        return meta.len();
    }
    if !meta.is_dir() {
        return 0;
    }
    let Ok(entries) = std::fs::read_dir(path) else { return 0 };
    let mut total = 0u64;
    for entry in entries.flatten() {
        total = total.saturating_add(dir_size_bytes(&entry.path()));
    }
    total
}

/// Measure disk usage of LiteBin-managed backup caches on this node.
pub fn backup_cache_usage() -> crate::agent_api::BackupCacheUsage {
    let root = crate::types::projects_dir();
    crate::agent_api::BackupCacheUsage {
        image_cache_bytes: dir_size_bytes(&root.join(IMAGE_CACHE_DIR)),
        rustic_cache_bytes: dir_size_bytes(&root.join(RUSTIC_CACHE_DIR)),
    }
}

/// Remove selected LiteBin-managed backup caches on this node and return reclaimed bytes.
pub fn clean_backup_caches(
    req: &crate::agent_api::BackupCacheCleanRequest,
) -> crate::agent_api::BackupCacheCleanResponse {
    let root = crate::types::projects_dir();
    let mut reclaimed = 0u64;
    if req.image_cache {
        let dir = root.join(IMAGE_CACHE_DIR);
        if dir.exists() {
            let size = dir_size_bytes(&dir);
            match std::fs::remove_dir_all(&dir) {
                Ok(()) => reclaimed = reclaimed.saturating_add(size),
                Err(error) => tracing::warn!(cache = %dir.display(), error = %error, "failed to clear image cache"),
            }
        }
    }
    if req.rustic_cache {
        let dir = root.join(RUSTIC_CACHE_DIR);
        if dir.exists() {
            let size = dir_size_bytes(&dir);
            match std::fs::remove_dir_all(&dir) {
                Ok(()) => reclaimed = reclaimed.saturating_add(size),
                Err(error) => tracing::warn!(cache = %dir.display(), error = %error, "failed to clear rustic cache"),
            }
        }
    }
    let remaining = backup_cache_usage();
    crate::agent_api::BackupCacheCleanResponse {
        bytes_reclaimed: reclaimed,
        image_cache_bytes: remaining.image_cache_bytes,
        rustic_cache_bytes: remaining.rustic_cache_bytes,
    }
}

#[derive(Debug, Clone)]
pub struct RusticBackupSpec {
    pub project_id: String,
    pub named_volumes: Vec<String>,
    pub repository: String,
    pub password: String,
    pub tags: Vec<String>,
    pub initialize_repo: bool,
    /// Include top-level project `.env*` files (`.env.l8bin` is always excluded).
    pub include_env: bool,
}

#[derive(Debug, Clone)]
pub struct RusticBackupResult {
    pub snapshot_id: String,
    pub data_added_packed: Option<u64>,
}

#[derive(Debug, Clone)]
pub struct RusticBackupImagesSpec {
    pub parent_snapshot_id: String,
    pub project_id: String,
    pub image_refs: Vec<String>,
    pub repository: String,
    pub password: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema, PartialEq, Eq)]
pub struct RusticCapturedImage {
    pub image_ref: String,
    pub manifest_digest: String,
    pub layers: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct RusticImagesBackupResult {
    pub images_snapshot_id: String,
    pub captured_images: Vec<RusticCapturedImage>,
    pub captured_new: usize,
    pub cached_reused: usize,
}

#[derive(Debug, Clone)]
pub struct ExportStage {
    pub name: String,
    pub host_dir: String,
    pub container_dir: PathBuf,
}

/// Validate, trim and dedupe uploaded image refs (`sha256:<64 hex>`).
pub fn validate_image_refs(image_refs: &[String]) -> anyhow::Result<Vec<String>> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for raw in image_refs {
        let value = raw.trim();
        let Some(hex) = value.strip_prefix("sha256:") else {
            anyhow::bail!("image ref must use sha256:<digest>");
        };
        if hex.len() != 64 || !hex.chars().all(|c| c.is_ascii_hexdigit()) {
            anyhow::bail!("invalid sha256 image ref");
        }
        if seen.insert(value.to_string()) {
            out.push(value.to_string());
        }
    }
    Ok(out)
}

/// Remove local backup stage dirs left by a killed process.
pub fn cleanup_stale_backup_stages() {
    let dir = crate::types::projects_dir();
    let Ok(entries) = std::fs::read_dir(&dir) else { return };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if !name.starts_with(".l8b-backup-stage-")
            && !name.starts_with(".l8b-backup-images-")
            && !name.starts_with(".l8b-export-")
            && !name.starts_with(".l8b-import-")
            && !name.starts_with(".l8b-staging-")
            && !name.starts_with(".l8b-restore-old-")
            && !name.starts_with(".l8b-restore-config-")
        {
            continue;
        }
        let path = entry.path();
        let result = if entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
            std::fs::remove_dir_all(&path)
        } else {
            std::fs::remove_file(&path)
        };
        match result {
            Ok(()) => tracing::info!(stage = %path.display(), "removed stale backup stage"),
            Err(error) => {
                tracing::warn!(stage = %path.display(), error = %error, "failed to remove stale backup stage")
            }
        }
    }
}

impl DockerManager {
    /// Image that carries the rustic binary (the running platform container).
    pub async fn backup_helper_image(&self) -> anyhow::Result<String> {
        if let Ok(value) = std::env::var("LITEBIN_BACKUP_HELPER_IMAGE")
            && !value.trim().is_empty()
        {
            return Ok(value.trim().to_string());
        }
        let hostname = std::env::var("HOSTNAME").unwrap_or_default();
        if !hostname.is_empty()
            && let Ok(info) = self.docker.inspect_container(&hostname, None).await
            && let Some(image) = info.config.and_then(|config| config.image)
            && !image.is_empty()
        {
            return Ok(image);
        }
        anyhow::bail!("could not determine backup helper image; set LITEBIN_BACKUP_HELPER_IMAGE")
    }

    /// Initialize a rustic repository; an already-initialized repository is a no-op.
    pub async fn rustic_init_repository(&self, repository: &str, password: &str) -> anyhow::Result<()> {
        let script = self.rustic_script(repository, password);
        let (exit_code, output) = self
            .run_rustic_container(vec!["init".to_string()], Vec::new(), script, INIT_TIMEOUT, "rustic init")
            .await?;
        if exit_code == 0 || output.to_lowercase().contains("already exists") {
            return Ok(());
        }
        anyhow::bail!("rustic init failed (exit {exit_code}): {}", output.trim())
    }

    /// Capture uploaded images locally and back them up as `/images` in the same repository.
    pub async fn rustic_backup_images(
        &self,
        spec: &RusticBackupImagesSpec,
    ) -> anyhow::Result<RusticImagesBackupResult> {
        let image_refs = validate_image_refs(&spec.image_refs)?;
        if image_refs.is_empty() {
            anyhow::bail!("image_refs must contain at least one image");
        }
        let host_projects_dir = self
            .projects_host_dir()
            .ok_or_else(|| anyhow::anyhow!("projects host directory unknown on this node"))?
            .to_string();
        let host_projects_root = host_projects_dir.trim_end_matches('/').to_string();
        // Persistent per-project OCI layout: unchanged images skip the docker export
        // entirely and rustic's parent-snapshot walk reuses their (stable-mtime) files.
        let cache_rel = format!("{}/{}", IMAGE_CACHE_DIR, crate::export::tree::slug(&spec.project_id));
        let cache_path = crate::types::projects_dir().join(&cache_rel);
        let cache_host = format!("{host_projects_root}/{cache_rel}");
        tokio::fs::create_dir_all(&cache_path)
            .await
            .map_err(|e| anyhow::anyhow!("creating image cache failed: {e}"))?;

        // Partition refs: cache hits (meta + all blobs intact) skip the export.
        let mut slots: Vec<Option<RusticCapturedImage>> = vec![None; image_refs.len()];
        let mut pending: Vec<(usize, String)> = Vec::new();
        let mut cached = 0usize;
        for (index, image_ref) in image_refs.iter().enumerate() {
            if let Some(meta) = read_cached_image(&cache_path, image_ref) {
                slots[index] = Some(meta);
                cached += 1;
            } else {
                pending.push((index, image_ref.clone()));
            }
        }
        if !pending.is_empty() {
            let pending_refs: Vec<String> = pending.iter().map(|(_, r)| r.clone()).collect();
            let keep_hits: Vec<RusticCapturedImage> = slots.iter().flatten().cloned().collect();
            let reclaimable = reclaimable_cache_bytes(&cache_path, &keep_hits);
            self.preflight_image_spool(&pending_refs, &cache_host, reclaimable).await?;
        }
        for (index, image_ref) in &pending {
            let captured = self.stream_capture_image(image_ref, &cache_path, Some(STAGE_BUFFER_MIN)).await?;
            write_cached_image_meta(&cache_path, &captured)?;
            slots[*index] = Some(captured);
        }
        let captured_images: Vec<RusticCapturedImage> = slots.into_iter().flatten().collect();
        prune_image_cache(&cache_path, &captured_images);

        let args = vec![
            "backup".to_string(),
            "--as-path".to_string(),
            "/images".to_string(),
            "--host".to_string(),
            "litebin".to_string(),
            "--tag".to_string(),
            format!("litebin:images-for={}", spec.parent_snapshot_id),
            "--json".to_string(),
            "/images".to_string(),
        ];
        let binds = vec![format!("{cache_host}:/images:ro")];
        let script = self.rustic_script(&spec.repository, &spec.password);
        let (exit_code, output) =
            self.run_rustic_container(args, binds, script, BACKUP_TIMEOUT, "rustic image backup").await?;
        if exit_code != 0 {
            anyhow::bail!("rustic image backup failed (exit {exit_code}): {}", output.trim());
        }
        let result = parse_rustic_json(&output)?;
        Ok(RusticImagesBackupResult {
            images_snapshot_id: result.snapshot_id,
            captured_new: image_refs.len() - cached,
            cached_reused: cached,
            captured_images,
        })
    }

    async fn stream_capture_image(
        &self,
        image_ref: &str,
        images_root: &Path,
        min_free_bytes: Option<u64>,
    ) -> anyhow::Result<RusticCapturedImage> {
        let (tx, rx) = tokio::sync::mpsc::channel::<Result<bytes::Bytes, String>>(8);
        let root = images_root.to_path_buf();
        let reference = image_ref.to_string();
        let capture_task = tokio::task::spawn_blocking(move || {
            let reader = ChannelReader { rx, current: bytes::Bytes::new(), pos: 0 };
            capture_image_stream_sync(reader, &reference, &root, min_free_bytes)
        });

        let mut stream = self.docker.export_image(image_ref);
        let mut send_err: Option<anyhow::Error> = None;
        while let Some(chunk) = stream.next().await {
            let bytes = match chunk {
                Ok(b) => b,
                Err(e) => {
                    let msg = format!("exporting image {image_ref} failed: {e}");
                    let _ = tx.send(Err(msg.clone())).await;
                    send_err = Some(anyhow::anyhow!(msg));
                    break;
                }
            };
            if tx.send(Ok(bytes)).await.is_err() {
                break;
            }
        }
        drop(tx);

        let captured = capture_task
            .await
            .map_err(|e| anyhow::anyhow!("image capture task failed: {e}"))?
            .map_err(|e| anyhow::anyhow!("capturing image {image_ref} failed: {e}"))?;
        if let Some(err) = send_err {
            return Err(err);
        }
        Ok(RusticCapturedImage {
            image_ref: captured.image_ref,
            manifest_digest: captured.manifest_digest,
            layers: captured.layers,
        })
    }

    /// Capture uploaded images into an OCI layout under `images_root`.
    pub async fn capture_images_to_dir(
        &self,
        image_refs: &[String],
        images_root: &Path,
        _spool_dir: &Path,
    ) -> anyhow::Result<Vec<RusticCapturedImage>> {
        let image_refs = validate_image_refs(image_refs)?;
        tokio::fs::create_dir_all(images_root)
            .await
            .map_err(|e| anyhow::anyhow!("creating image layout failed: {e}"))?;
        let mut captured_images = Vec::with_capacity(image_refs.len());
        for image_ref in &image_refs {
            captured_images.push(self.stream_capture_image(image_ref, images_root, Some(STAGE_BUFFER_MIN)).await?);
        }
        Ok(captured_images)
    }

    /// Check free space for capturing uploaded images into `host_dir`.
    pub async fn preflight_images(&self, image_refs: &[String], host_dir: &str) -> anyhow::Result<()> {
        let image_refs = validate_image_refs(image_refs)?;
        if image_refs.is_empty() {
            return Ok(());
        }
        self.preflight_image_spool(&image_refs, host_dir, 0).await
    }

    async fn preflight_image_spool(
        &self,
        image_refs: &[String],
        target_host: &str,
        reclaimable_bytes: u64,
    ) -> anyhow::Result<()> {
        let mut data_bytes = 0u64;
        for image_ref in image_refs {
            let info = self
                .docker
                .inspect_image(image_ref)
                .await
                .map_err(|e| anyhow::anyhow!("image inspect failed for {image_ref}: {e}"))?;
            if let Some(size) = info.size
                && size > 0
            {
                data_bytes = data_bytes.saturating_add(size as u64);
            }
        }
        if data_bytes == 0 {
            return Ok(());
        }
        let net_bytes = data_bytes.saturating_sub(reclaimable_bytes);
        let required = net_bytes.saturating_add(STAGE_BUFFER_MIN);
        let (code, output) = self
            .run_busybox(
                vec![format!("{target_host}:/spool:rw")],
                "df -Pk /spool | tail -1 | awk '{print $4}'",
                "image backup preflight",
            )
            .await?;
        if code != 0 {
            anyhow::bail!("image backup preflight failed (exit {code}): {}", output.trim());
        }
        let free_kb: u64 =
            output.lines().map(str::trim).rfind(|line| !line.is_empty()).and_then(|v| v.parse().ok()).unwrap_or(0);
        let free_bytes = free_kb.saturating_mul(1024);
        if free_bytes < required {
            if reclaimable_bytes > 0 {
                anyhow::bail!(
                    "insufficient image backup space: need {} ({} images - {} existing cache + {} buffer), free {}",
                    human_bytes(required),
                    human_bytes(data_bytes),
                    human_bytes(reclaimable_bytes),
                    human_bytes(STAGE_BUFFER_MIN),
                    human_bytes(free_bytes)
                );
            }
            anyhow::bail!(
                "insufficient image backup space: need {} ({} images + {} buffer), free {}",
                human_bytes(required),
                human_bytes(data_bytes),
                human_bytes(STAGE_BUFFER_MIN),
                human_bytes(free_bytes)
            );
        }
        Ok(())
    }

    /// Stop briefly, copy project files and named volumes into an export stage.
    pub async fn stage_project_for_export(
        &self,
        project_id: &str,
        named_volumes: &[String],
        include_env: bool,
    ) -> anyhow::Result<ExportStage> {
        let host_projects_dir = self
            .projects_host_dir()
            .ok_or_else(|| anyhow::anyhow!("projects host directory unknown on this node"))?
            .to_string();
        let host_projects_root = host_projects_dir.trim_end_matches('/').to_string();
        let project_host_dir = format!("{host_projects_root}/{project_id}/");
        if !crate::types::projects_dir().join(project_id).is_dir() {
            anyhow::bail!("project directory not found: {project_id}");
        }
        let volume_specs = stage_volume_specs(named_volumes);
        let source_binds = source_binds(&project_host_dir, &volume_specs);
        let preflight = self
            .run_busybox(
                source_binds.clone(),
                "du -sk /source | cut -f1; df -Pk /source/project | tail -1 | awk '{print $4}'",
                "export preflight",
            )
            .await?;
        if preflight.0 != 0 {
            anyhow::bail!("export stage preflight failed (exit {}): {}", preflight.0, preflight.1.trim());
        }
        let mut lines = preflight.1.lines().map(str::trim).filter(|line| !line.is_empty());
        let data_kb: u64 = lines.next().and_then(|value| value.parse().ok()).unwrap_or(0);
        let free_kb: u64 = lines.next().and_then(|value| value.parse().ok()).unwrap_or(0);
        let data_bytes = data_kb.saturating_mul(1024);
        let free_bytes = free_kb.saturating_mul(1024);
        let buffer = (data_bytes / 10).max(STAGE_BUFFER_MIN);
        let required = data_bytes.saturating_add(buffer);
        if data_bytes == 0 || free_bytes < required {
            anyhow::bail!(
                "insufficient export stage space: need {} ({} data + {} buffer), free {}",
                human_bytes(required),
                human_bytes(data_bytes),
                human_bytes(buffer),
                human_bytes(free_bytes)
            );
        }

        let stage_name = format!(".l8b-export-{:x}{:x}", rand::random::<u64>(), rand::random::<u32>());
        let stage_host_dir = format!("{host_projects_root}/{stage_name}");
        let mut running: Vec<String> = Vec::new();
        let workload_ids = self.list_project_workload_containers(project_id).await?;
        for id in &workload_ids {
            let is_running = self
                .docker
                .inspect_container(id, None)
                .await
                .ok()
                .and_then(|info| info.state)
                .and_then(|state| state.running)
                .unwrap_or(false);
            if is_running {
                if let Err(error) = self.stop_container(id).await {
                    for stopped_id in &running {
                        let _ = self.docker.start_container(stopped_id, None::<StartContainerOptions>).await;
                    }
                    return Err(anyhow::anyhow!("stopping project container failed: {error}"));
                }
                running.push(id.clone());
            }
        }

        let mut copy_binds = source_binds;
        copy_binds.push(format!("{stage_host_dir}:/stage:rw"));
        let include_env_flag = if include_env { "1" } else { "0" };
        let copy_script = format!(
            "set -eu\n             mkdir -p /stage/project /stage/volumes\n             cp -a /source/project/. /stage/project/\n             if [ -d /source/volumes ]; then for v in /source/volumes/*; do [ -e \"$v\" ] || continue; n=${{v##*/}}; mkdir -p \"/stage/volumes/$n\"; cp -a \"$v/.\" \"/stage/volumes/$n/\"; done; fi\n             rm -f /stage/project/.env.l8bin\n             if [ \"{include_env_flag}\" = 0 ]; then for f in /stage/project/.env*; do [ -e \"$f\" ] || continue; rm -rf \"$f\"; done; fi\n"
        );
        let copy_result = self.run_busybox(copy_binds, &copy_script, "export stage copy").await;
        for id in &running {
            if let Err(error) = self.docker.start_container(id, None::<StartContainerOptions>).await {
                tracing::warn!(container_id = %id, error = %error, "failed to restart project container after export stage copy");
            }
        }
        match copy_result {
            Ok((0, _)) => {
                let container_dir = crate::types::projects_dir().join(&stage_name);
                Ok(ExportStage { name: stage_name, host_dir: stage_host_dir, container_dir })
            }
            Ok((code, output)) => {
                let _ = self.cleanup_export_stage(&stage_name).await;
                Err(anyhow::anyhow!("export stage copy failed (exit {code}): {}", output.trim()))
            }
            Err(error) => {
                let _ = self.cleanup_export_stage(&stage_name).await;
                Err(error)
            }
        }
    }

    /// Remove an export stage directory and its contents.
    pub async fn cleanup_export_stage(&self, stage_name: &str) -> anyhow::Result<()> {
        if !stage_name.starts_with(".l8b-export-") || stage_name.contains('/') || stage_name.contains("..") {
            anyhow::bail!("invalid export stage name");
        }
        let host_projects_dir = self
            .projects_host_dir()
            .ok_or_else(|| anyhow::anyhow!("projects host directory unknown on this node"))?
            .to_string();
        let host_projects_root = host_projects_dir.trim_end_matches('/').to_string();
        let cleanup_binds = vec![format!("{host_projects_root}:/host-projects:rw")];
        let cleanup = format!("rm -rf \"/host-projects/{stage_name}\"");
        let (code, output) = self.run_busybox(cleanup_binds, &cleanup, "export stage cleanup").await?;
        if code != 0 {
            anyhow::bail!("export stage cleanup failed (exit {code}): {}", output.trim());
        }
        Ok(())
    }

    /// Frozen local stage: preflight disk, stop briefly, copy project + volumes,
    /// restart, then run rustic against the stage while the project runs.
    pub async fn rustic_backup_project(&self, spec: &RusticBackupSpec) -> anyhow::Result<RusticBackupResult> {
        let host_projects_dir = self
            .projects_host_dir()
            .ok_or_else(|| anyhow::anyhow!("projects host directory unknown on this node"))?
            .to_string();
        let host_projects_root = host_projects_dir.trim_end_matches('/').to_string();
        let project_host_dir = format!("{host_projects_root}/{}/", spec.project_id);
        if !crate::types::projects_dir().join(&spec.project_id).is_dir() {
            anyhow::bail!("project directory not found: {}", spec.project_id);
        }
        let volume_specs = stage_volume_specs(&spec.named_volumes);
        let source_binds = source_binds(&project_host_dir, &volume_specs);

        // Preflight free space before stopping anything: stage size == data + buffer.
        let preflight = self
            .run_busybox(
                source_binds.clone(),
                "du -sk /source | cut -f1; df -Pk /source/project | tail -1 | awk '{print $4}'",
                "backup preflight",
            )
            .await?;
        if preflight.0 != 0 {
            anyhow::bail!("backup stage preflight failed (exit {}): {}", preflight.0, preflight.1.trim());
        }
        let mut lines = preflight.1.lines().map(str::trim).filter(|l| !l.is_empty());
        let data_kb: u64 = lines.next().and_then(|v| v.parse().ok()).unwrap_or(0);
        let free_kb: u64 = lines.next().and_then(|v| v.parse().ok()).unwrap_or(0);
        let data_bytes = data_kb.saturating_mul(1024);
        let free_bytes = free_kb.saturating_mul(1024);
        let buffer = (data_bytes / 10).max(STAGE_BUFFER_MIN);
        let required = data_bytes.saturating_add(buffer);
        if data_bytes == 0 || free_bytes < required {
            anyhow::bail!(
                "insufficient local stage space: need {} ({} data + {} buffer), free {}",
                human_bytes(required),
                human_bytes(data_bytes),
                human_bytes(buffer),
                human_bytes(free_bytes)
            );
        }

        if spec.initialize_repo {
            self.rustic_init_repository(&spec.repository, &spec.password).await?;
        }

        let stage_name = format!(".l8b-backup-stage-{:x}{:x}", rand::random::<u64>(), rand::random::<u32>());
        let stage_host_dir = format!("{host_projects_root}/{stage_name}");
        let mut running: Vec<String> = Vec::new();
        let workload_ids = self.list_project_workload_containers(&spec.project_id).await?;
        for id in &workload_ids {
            let is_running = self
                .docker
                .inspect_container(id, None)
                .await
                .ok()
                .and_then(|info| info.state)
                .and_then(|state| state.running)
                .unwrap_or(false);
            if is_running {
                if let Err(error) = self.stop_container(id).await {
                    for stopped_id in &running {
                        let _ = self.docker.start_container(stopped_id, None::<StartContainerOptions>).await;
                    }
                    return Err(anyhow::anyhow!("stopping project container failed: {error}"));
                }
                running.push(id.clone());
            }
        }

        let mut copy_binds = source_binds;
        copy_binds.push(format!("{stage_host_dir}:/stage:rw"));
        let include_env_flag = if spec.include_env { "1" } else { "0" };
        let copy_script = format!(
            "set -eu\n             mkdir -p /stage/project /stage/volumes\n             cp -a /source/project/. /stage/project/\n             if [ -d /source/volumes ]; then for v in /source/volumes/*; do [ -e \"$v\" ] || continue; n=${{v##*/}}; mkdir -p \"/stage/volumes/$n\"; cp -a \"$v/.\" \"/stage/volumes/$n/\"; done; fi\n             rm -f /stage/project/.env.l8bin\n             if [ \"{include_env_flag}\" = 0 ]; then for f in /stage/project/.env*; do [ -e \"$f\" ] || continue; rm -rf \"$f\"; done; fi\n"
        );
        let copy_result = self.run_busybox(copy_binds, &copy_script, "backup stage copy").await;

        for id in &running {
            if let Err(error) = self.docker.start_container(id, None::<StartContainerOptions>).await {
                tracing::warn!(container_id = %id, error = %error, "failed to restart project container after stage copy");
            }
        }

        let result = match copy_result {
            Ok((0, _)) => self.run_rustic_backup_helper(spec, Some(&stage_host_dir)).await,
            Ok((code, output)) => {
                Err(anyhow::anyhow!("local backup stage copy failed (exit {code}): {}", output.trim()))
            }
            Err(error) => Err(error),
        };
        let cleanup_binds = vec![format!("{host_projects_root}:/host-projects:rw")];
        let cleanup = format!("rm -rf \"/host-projects/{stage_name}\"");
        match self.run_busybox(cleanup_binds, &cleanup, "backup stage cleanup").await {
            Ok((0, _)) => {}
            Ok((code, output)) => {
                tracing::warn!(stage = %stage_name, code, error = %output.trim(), "backup stage cleanup failed");
            }
            Err(error) => {
                tracing::warn!(stage = %stage_name, error = %error, "backup stage cleanup failed");
            }
        }
        result
    }

    fn rustic_script(&self, repository: &str, password: &str) -> Vec<String> {
        let cache_dir = if self.projects_host_dir().is_some() { "/rustic-cache" } else { "/tmp/rustic-cache" };
        vec![
            format!("RUSTIC_REPOSITORY={repository}"),
            format!("RUSTIC_PASSWORD={password}"),
            "HOME=/tmp".to_string(),
            format!("RUSTIC_CACHE_DIR={cache_dir}"),
            "RUSTIC_LOG_LEVEL=error".to_string(),
        ]
    }

    async fn run_rustic_backup_helper(
        &self,
        spec: &RusticBackupSpec,
        stage_host_dir: Option<&str>,
    ) -> anyhow::Result<RusticBackupResult> {
        let binds = match stage_host_dir {
            Some(stage) => vec![format!("{stage}:/sources:ro")],
            None => {
                let mut binds = Vec::new();
                for (index, volume) in stage_volume_specs(&spec.named_volumes) {
                    binds.push(format!("{volume}:/sources/volumes/v{index}:ro"));
                }
                binds
            }
        };
        let mut args = vec![
            "backup".to_string(),
            "/sources".to_string(),
            "--json".to_string(),
            "--host".to_string(),
            "litebin".to_string(),
            "--ignore-inode".to_string(),
        ];
        for tag in &spec.tags {
            args.push("--tag".to_string());
            args.push(tag.clone());
        }
        // Runtime `.env.l8bin` is generated at start and never backed up.
        args.push("--glob".to_string());
        args.push("!**/project/.env.l8bin".to_string());
        if !spec.include_env {
            args.push("--glob".to_string());
            args.push("!**/project/.env*".to_string());
        }
        let script = self.rustic_script(&spec.repository, &spec.password);
        let (exit_code, output) =
            self.run_rustic_container(args, binds, script, BACKUP_TIMEOUT, "rustic backup").await?;
        if exit_code != 0 {
            anyhow::bail!("rustic backup failed (exit {exit_code}): {}", output.trim());
        }
        parse_rustic_json(&output)
    }

    async fn run_busybox(&self, binds: Vec<String>, script: &str, label: &str) -> anyhow::Result<(i64, String)> {
        self.pull_image_with_opts(BUSYBOX_IMAGE, false).await?;
        let helper_name = format!("{COPY_HELPER_PREFIX}{:x}", rand::random::<u64>());
        let body = ContainerCreateBody {
            image: Some(BUSYBOX_IMAGE.to_string()),
            entrypoint: Some(vec!["sh".to_string(), "-c".to_string()]),
            cmd: Some(vec![script.to_string()]),
            labels: Some(HashMap::from([("litebin.backup".to_string(), "copy".to_string())])),
            host_config: Some(HostConfig {
                binds: Some(binds),
                network_mode: Some("none".to_string()),
                cap_drop: Some(vec!["ALL".to_string()]),
                // Read rootless project files; preserve/clean staged ownership.
                cap_add: Some(vec![
                    "DAC_OVERRIDE".to_string(),
                    "DAC_READ_SEARCH".to_string(),
                    "CHOWN".to_string(),
                    "FOWNER".to_string(),
                ]),
                security_opt: Some(vec!["no-new-privileges".to_string()]),
                memory: Some(512 * 1024 * 1024),
                nano_cpus: Some(1_000_000_000),
                ..Default::default()
            }),
            ..Default::default()
        };
        let created = self
            .docker
            .create_container(
                Some(CreateContainerOptions { name: Some(helper_name.clone()), platform: String::new() }),
                body,
            )
            .await?;
        let helper_id = created.id;
        let outcome = async {
            self.docker.start_container(&helper_id, None::<StartContainerOptions>).await?;
            let deadline = tokio::time::Instant::now() + BACKUP_TIMEOUT;
            loop {
                if tokio::time::Instant::now() >= deadline {
                    anyhow::bail!("{label} timed out");
                }
                tokio::time::sleep(Duration::from_millis(300)).await;
                let info = self.docker.inspect_container(&helper_id, None).await?;
                let running = info.state.as_ref().and_then(|state| state.running).unwrap_or(false);
                if !running {
                    break;
                }
            }
            let exit_code = self
                .docker
                .inspect_container(&helper_id, None)
                .await
                .ok()
                .and_then(|info| info.state)
                .and_then(|state| state.exit_code)
                .unwrap_or(-1);
            let output = self.helper_logs(&helper_id).await;
            Ok::<(i64, String), anyhow::Error>((exit_code, output))
        }
        .await;
        let _ = self
            .docker
            .remove_container(&helper_id, Some(RemoveContainerOptions { force: true, v: false, link: false }))
            .await;
        outcome
    }

    async fn run_rustic_container(
        &self,
        args: Vec<String>,
        mut binds: Vec<String>,
        env: Vec<String>,
        timeout: Duration,
        label: &str,
    ) -> anyhow::Result<(i64, String)> {
        let image = self.backup_helper_image().await?;
        if let Some(host_projects_dir) = self.projects_host_dir() {
            let cache_path = crate::types::projects_dir().join(RUSTIC_CACHE_DIR);
            if let Err(error) = tokio::fs::create_dir_all(&cache_path).await {
                tracing::warn!(cache = %cache_path.display(), error = %error, "failed to create persistent rustic cache dir");
            } else {
                let host_root = host_projects_dir.trim_end_matches('/');
                binds.push(format!("{host_root}/{RUSTIC_CACHE_DIR}:/rustic-cache:rw"));
            }
        }
        let helper_name = format!("{HELPER_PREFIX}{:x}", rand::random::<u64>());
        let network_mode = std::env::var("LITEBIN_BACKUP_HELPER_NETWORK").ok().filter(|value| !value.trim().is_empty());
        let body = ContainerCreateBody {
            image: Some(image),
            entrypoint: Some(vec!["/usr/local/bin/rustic".to_string()]),
            cmd: Some(args),
            env: Some(env),
            labels: Some(HashMap::from([("litebin.backup".to_string(), "rustic".to_string())])),
            host_config: Some(HostConfig {
                binds: Some(binds),
                network_mode,
                cap_drop: Some(vec!["ALL".to_string()]),
                // Stage keeps original ownership/modes on read-only mounts.
                cap_add: Some(vec!["DAC_READ_SEARCH".to_string()]),
                security_opt: Some(vec!["no-new-privileges".to_string()]),
                memory: Some(512 * 1024 * 1024),
                nano_cpus: Some(1_000_000_000),
                tmpfs: Some(HashMap::from([("/tmp".to_string(), "rw,noexec,nosuid,size=128m".to_string())])),
                ..Default::default()
            }),
            ..Default::default()
        };
        let created = self
            .docker
            .create_container(
                Some(CreateContainerOptions { name: Some(helper_name.clone()), platform: String::new() }),
                body,
            )
            .await?;
        let helper_id = created.id;
        let outcome = async {
            self.docker.start_container(&helper_id, None::<StartContainerOptions>).await?;
            let deadline = tokio::time::Instant::now() + timeout;
            loop {
                if tokio::time::Instant::now() >= deadline {
                    anyhow::bail!("{label} timed out");
                }
                tokio::time::sleep(Duration::from_millis(500)).await;
                let info = self.docker.inspect_container(&helper_id, None).await?;
                let running = info.state.as_ref().and_then(|state| state.running).unwrap_or(false);
                if !running {
                    break;
                }
            }
            let exit_code = self
                .docker
                .inspect_container(&helper_id, None)
                .await
                .ok()
                .and_then(|info| info.state)
                .and_then(|state| state.exit_code)
                .unwrap_or(-1);
            let output = self.helper_logs(&helper_id).await;
            Ok::<(i64, String), anyhow::Error>((exit_code, output))
        }
        .await;

        let _ = self
            .docker
            .remove_container(&helper_id, Some(RemoveContainerOptions { force: true, v: false, link: false }))
            .await;
        outcome
    }

    async fn helper_logs(&self, helper_id: &str) -> String {
        let options = LogsOptions {
            stdout: true,
            stderr: true,
            tail: "all".to_string(),
            timestamps: false,
            ..Default::default()
        };
        let mut stream = self.docker.logs(helper_id, Some(options));
        let mut out = String::new();
        while let Some(item) = stream.next().await {
            if let Ok(log) = item {
                out.push_str(&String::from_utf8_lossy(&log.into_bytes()));
            }
        }
        out
    }
}

struct ChannelReader {
    rx: tokio::sync::mpsc::Receiver<Result<bytes::Bytes, String>>,
    current: bytes::Bytes,
    pos: usize,
}

impl std::io::Read for ChannelReader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        loop {
            if self.pos < self.current.len() {
                let remaining = &self.current[self.pos..];
                let n = remaining.len().min(buf.len());
                buf[..n].copy_from_slice(&remaining[..n]);
                self.pos += n;
                return Ok(n);
            }
            match self.rx.blocking_recv() {
                Some(Ok(chunk)) => {
                    self.current = chunk;
                    self.pos = 0;
                }
                Some(Err(err)) => return Err(std::io::Error::other(err)),
                None => return Ok(0),
            }
        }
    }
}

fn stage_volume_specs(named_volumes: &[String]) -> Vec<(usize, String)> {
    named_volumes
        .iter()
        .enumerate()
        .filter(|(_, volume)| !volume.is_empty() && !volume.starts_with('/') && !volume.starts_with("projects/"))
        .map(|(index, volume)| (index, volume.clone()))
        .collect()
}

fn source_binds(project_host_dir: &str, volumes: &[(usize, String)]) -> Vec<String> {
    let mut binds = vec![format!("{project_host_dir}:/source/project:ro")];
    for (index, volume) in volumes {
        binds.push(format!("{volume}:/source/volumes/v{index}:ro"));
    }
    binds
}

fn human_bytes(bytes: u64) -> String {
    let units = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut value = bytes as f64;
    for unit in units {
        if value < 1024.0 || unit == "TiB" {
            return format!("{value:.1} {unit}");
        }
        value /= 1024.0;
    }
    format!("{bytes} B")
}

fn parse_rustic_json(output: &str) -> anyhow::Result<RusticBackupResult> {
    let start = output.find('{').ok_or_else(|| anyhow::anyhow!("rustic produced no JSON output"))?;
    let end = output.rfind('}').ok_or_else(|| anyhow::anyhow!("rustic produced incomplete JSON output"))?;
    let value: Value = serde_json::from_str(&output[start..=end])
        .map_err(|error| anyhow::anyhow!("invalid rustic JSON output: {error}"))?;
    let snapshot_id = value
        .get("id")
        .and_then(Value::as_str)
        .or_else(|| value.get("snapshot").and_then(|s| s.get("id")).and_then(Value::as_str))
        .ok_or_else(|| anyhow::anyhow!("rustic JSON missing snapshot id"))?
        .to_string();
    let data_added_packed = value
        .get("snapshot")
        .and_then(|s| s.get("data_added_packed"))
        .or_else(|| value.get("data_added_packed"))
        .and_then(Value::as_u64);
    Ok(RusticBackupResult { snapshot_id, data_added_packed })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_dedupes_and_trims_image_refs() {
        let digest = format!("sha256:{}", "a".repeat(64));
        let refs = validate_image_refs(&[format!(" {digest} "), digest.clone(), format!("sha256:{}", "b".repeat(64))])
            .unwrap();
        assert_eq!(refs, vec![digest, format!("sha256:{}", "b".repeat(64))]);
    }

    #[test]
    fn rejects_non_sha256_image_refs() {
        assert!(validate_image_refs(&["docker.io/library/nginx:latest".to_string()]).is_err());
        assert!(validate_image_refs(&["sha256:abc".to_string()]).is_err());
        assert!(validate_image_refs(&[]).unwrap().is_empty());
    }

    #[test]
    fn captured_image_json_shape() {
        let image = RusticCapturedImage {
            image_ref: format!("sha256:{}", "c".repeat(64)),
            manifest_digest: format!("sha256:{}", "d".repeat(64)),
            layers: vec![format!("sha256:{}", "e".repeat(64))],
        };
        let json = serde_json::to_value(&image).unwrap();
        assert_eq!(json["image_ref"], image.image_ref);
        assert_eq!(json["manifest_digest"], image.manifest_digest);
        assert_eq!(json["layers"][0], image.layers[0]);
    }

    #[test]
    fn image_cache_meta_roundtrip_and_integrity_check() {
        use crate::image_layout::{Descriptor, MEDIA_TYPE_MANIFEST, hex_sha256};

        let root =
            std::env::temp_dir().join(format!("l8b-cache-{:x}{:x}", rand::random::<u64>(), rand::random::<u32>()));
        std::fs::create_dir_all(root.join("blobs").join("sha256")).unwrap();
        let blob = |hex: &str| root.join("blobs").join("sha256").join(hex);
        let desc = |hex: String| Descriptor {
            media_type: "application/vnd.oci.image.layer.v1.tar".to_string(),
            digest: format!("sha256:{hex}"),
            size: 3,
            annotations: Default::default(),
        };
        let manifest = crate::image_layout::ImageManifest {
            schema_version: 2,
            media_type: MEDIA_TYPE_MANIFEST.to_string(),
            config: desc("c".repeat(64)),
            layers: vec![desc("l".repeat(64))],
        };
        let manifest_bytes = serde_json::to_vec(&manifest).unwrap();
        let manifest_hex = hex_sha256(&manifest_bytes);
        std::fs::write(blob(&manifest_hex), &manifest_bytes).unwrap();
        std::fs::write(blob(&"c".repeat(64)), b"cfg").unwrap();
        std::fs::write(blob(&"l".repeat(64)), b"layer").unwrap();
        let meta = RusticCapturedImage {
            image_ref: format!("sha256:{}", "a".repeat(64)),
            manifest_digest: format!("sha256:{manifest_hex}"),
            layers: vec![format!("sha256:{}", "d".repeat(64))],
        };
        write_cached_image_meta(&root, &meta).unwrap();
        assert!(read_cached_image(&root, &meta.image_ref).is_some());
        std::fs::remove_file(blob(&"l".repeat(64))).unwrap();
        assert!(read_cached_image(&root, &meta.image_ref).is_none());
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn prune_image_cache_rewrites_index_json() {
        use crate::image_layout::{Descriptor, ImageIndex, MEDIA_TYPE_MANIFEST, read_index, write_index};

        let root =
            std::env::temp_dir().join(format!("l8b-prune-{:x}{:x}", rand::random::<u64>(), rand::random::<u32>()));
        std::fs::create_dir_all(root.join("blobs").join("sha256")).unwrap();
        let make_desc = |hex: &str| Descriptor {
            media_type: MEDIA_TYPE_MANIFEST.to_string(),
            digest: format!("sha256:{hex}"),
            size: 10,
            annotations: Default::default(),
        };
        let keep_manifest = "1".repeat(64);
        let drop_manifest = "2".repeat(64);
        let mut index = ImageIndex::new();
        index.manifests = vec![make_desc(&keep_manifest), make_desc(&drop_manifest)];
        write_index(&root, &index).unwrap();
        std::fs::write(root.join("blobs/sha256").join(&keep_manifest), b"{}").unwrap();
        std::fs::write(root.join("blobs/sha256").join(&drop_manifest), b"{}").unwrap();
        let kept = RusticCapturedImage {
            image_ref: format!("sha256:{}", "a".repeat(64)),
            manifest_digest: format!("sha256:{keep_manifest}"),
            layers: Vec::new(),
        };
        write_cached_image_meta(&root, &kept).unwrap();

        prune_image_cache(&root, &[kept]);

        let pruned = read_index(&root);
        assert_eq!(pruned.manifests.len(), 1);
        assert_eq!(pruned.manifests[0].digest, format!("sha256:{keep_manifest}"));
        assert!(!root.join("blobs/sha256").join(&drop_manifest).exists());
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn reclaimable_cache_bytes_excludes_kept_hit_blobs() {
        use crate::image_layout::{Descriptor, MEDIA_TYPE_MANIFEST};

        let root =
            std::env::temp_dir().join(format!("l8b-reclaim-{:x}{:x}", rand::random::<u64>(), rand::random::<u32>()));
        let blobs = root.join("blobs/sha256");
        std::fs::create_dir_all(&blobs).unwrap();
        let kept_layer = "a".repeat(64);
        let old_layer = "b".repeat(64);
        let kept_cfg = "c".repeat(64);
        let desc = |hex: &str| Descriptor {
            media_type: "application/vnd.oci.image.layer.v1.tar".to_string(),
            digest: format!("sha256:{hex}"),
            size: 10,
            annotations: Default::default(),
        };
        let manifest = crate::image_layout::ImageManifest {
            schema_version: 2,
            media_type: MEDIA_TYPE_MANIFEST.to_string(),
            config: desc(&kept_cfg),
            layers: vec![desc(&kept_layer)],
        };
        let manifest_bytes = serde_json::to_vec(&manifest).unwrap();
        let manifest_hex = crate::image_layout::hex_sha256(&manifest_bytes);
        std::fs::write(blobs.join(&manifest_hex), &manifest_bytes).unwrap();
        std::fs::write(blobs.join(&kept_cfg), b"cfg").unwrap();
        std::fs::write(blobs.join(&kept_layer), b"0123456789").unwrap();
        std::fs::write(blobs.join(&old_layer), b"old-layer-bytes!!").unwrap(); // 17 bytes
        std::fs::write(blobs.join(".tmp-stale"), b"12345").unwrap(); // 5 bytes

        let hit = RusticCapturedImage {
            image_ref: format!("sha256:{}", "1".repeat(64)),
            manifest_digest: format!("sha256:{manifest_hex}"),
            layers: vec![format!("sha256:{kept_layer}")],
        };
        assert_eq!(reclaimable_cache_bytes(&root, &[hit]), 22);
        std::fs::remove_dir_all(&root).ok();
    }
}
