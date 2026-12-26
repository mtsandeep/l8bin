use std::collections::HashSet;
use std::path::{Path, PathBuf};

use super::RusticCapturedImage;
use crate::image_layout::ImageManifest;

/// Persistent per-node OCI image cache, under the projects dir, per project.
/// Unchanged images skip the docker export; rustic's parent-snapshot walk
/// reuses their (stable-mtime) files instead of re-hashing them.
pub(super) const IMAGE_CACHE_DIR: &str = ".l8b-image-cache";
/// Persistent per-node Rustic metadata/index cache, under the projects dir.
/// Avoids re-downloading repository indexes on every ephemeral helper run.
pub(super) const RUSTIC_CACHE_DIR: &str = ".l8b-rustic-cache";

fn image_cache_meta_path(cache_root: &Path, image_ref: &str) -> PathBuf {
    let hex = image_ref.strip_prefix("sha256:").unwrap_or(image_ref);
    cache_root.join("meta").join(format!("{hex}.json"))
}

/// Return the cached capture for `image_ref` only if its meta and every blob the
/// OCI manifest references are still present — otherwise treat as a cache miss.
pub(super) fn read_cached_image(cache_root: &Path, image_ref: &str) -> Option<RusticCapturedImage> {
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

pub(super) fn write_cached_image_meta(cache_root: &Path, captured: &RusticCapturedImage) -> anyhow::Result<()> {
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
pub(super) fn reclaimable_cache_bytes(cache_root: &Path, keep_hits: &[RusticCapturedImage]) -> u64 {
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
pub(super) fn prune_image_cache(cache_root: &Path, keep: &[RusticCapturedImage]) {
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
