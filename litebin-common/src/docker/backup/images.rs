use std::collections::HashSet;
use std::path::Path;

use futures_util::StreamExt;

use super::cache::{
    IMAGE_CACHE_DIR, prune_image_cache, read_cached_image, reclaimable_cache_bytes, write_cached_image_meta,
};
use super::{
    BACKUP_TIMEOUT, DockerManager, RusticBackupImagesSpec, RusticCapturedImage, RusticImagesBackupResult,
    STAGE_BUFFER_MIN, human_bytes, parse_rustic_json,
};
use crate::image_layout::capture_image_stream_sync;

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

impl DockerManager {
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
}
