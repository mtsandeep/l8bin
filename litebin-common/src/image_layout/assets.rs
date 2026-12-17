use std::io::Read;
use std::path::{Path, PathBuf};

use super::{
    ImageManifest, MEDIA_TYPE_LAYER_TAR, MEDIA_TYPE_LAYER_TAR_GZIP, OCI_BLOBS_DIR, capture_image_sync, require_sha256,
    write_verified_blob,
};

/// Verified, gzip-normalized upload assets carved out of a built image.
#[derive(Debug, Clone)]
pub struct UploadAssets {
    /// Config digest — the image ID.
    pub image_id: String,
    pub manifest_digest: String,
    /// Ordered layer diffIDs, bottom → top.
    pub layers: Vec<String>,
    /// Raw config JSON blob (digest == `image_id`).
    pub config_path: PathBuf,
    /// Raw OCI manifest blob (digest == `manifest_digest`).
    pub manifest_path: PathBuf,
    /// diffID → gzip-compressed layer tar path.
    pub layer_gz: Vec<(String, PathBuf)>,
    /// Temp dir holding all the above; remove when done.
    pub dir: PathBuf,
}

impl UploadAssets {
    /// gzip file for a layer diffID, if known.
    pub fn layer_path(&self, diff_id: &str) -> Option<&PathBuf> {
        self.layer_gz.iter().find(|(d, _)| d == diff_id).map(|(_, p)| p)
    }

    /// Remove the temp dir holding the assets.
    pub fn cleanup(&self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Carve a `docker save` archive into per-artifact upload files:
/// config + OCI manifest blobs as raw JSON, each layer gzip-compressed.
/// Fails (→ caller falls back to the full-tar upload) for unsupported layer encodings.
pub fn prepare_upload_assets(save_tar: &Path, out_dir: &Path) -> anyhow::Result<UploadAssets> {
    let layout = out_dir.join("layout");
    let layers_dir = out_dir.join("layers");
    std::fs::create_dir_all(&layers_dir)?;
    let captured = capture_image_sync(save_tar, "upload", &layout)?;
    let blobs = layout.join(OCI_BLOBS_DIR);

    let manifest_hex = require_sha256(&captured.manifest_digest, "manifest")?;
    let config_hex = require_sha256(&captured.config_digest, "config")?;
    let manifest: ImageManifest = serde_json::from_slice(&std::fs::read(blobs.join(manifest_hex))?)?;
    if manifest.layers.len() != captured.layers.len() {
        anyhow::bail!("manifest layer count does not match config diffIDs");
    }

    let config_path = out_dir.join("config.json");
    let manifest_path = out_dir.join("manifest.json");
    std::fs::copy(blobs.join(config_hex), &config_path)?;
    std::fs::copy(blobs.join(manifest_hex), &manifest_path)?;

    let mut layer_gz = Vec::with_capacity(captured.layers.len());
    for (i, diff_id) in captured.layers.iter().enumerate() {
        let desc = &manifest.layers[i];
        let blob_hex = require_sha256(&desc.digest, "layer")?;
        let src = blobs.join(blob_hex);
        let hex = diff_id.strip_prefix("sha256:").unwrap_or(diff_id);
        let dest = layers_dir.join(format!("{hex}.tar.gz"));
        if desc.media_type == MEDIA_TYPE_LAYER_TAR && blob_hex == hex {
            gzip_file(&src, &dest)?;
        } else if desc.media_type == MEDIA_TYPE_LAYER_TAR_GZIP {
            std::fs::copy(&src, &dest)?;
        } else {
            anyhow::bail!("unsupported layer media type '{}'", desc.media_type);
        }
        layer_gz.push((diff_id.clone(), dest));
    }

    let _ = std::fs::remove_dir_all(&layout);
    Ok(UploadAssets {
        image_id: captured.config_digest,
        manifest_digest: captured.manifest_digest,
        layers: captured.layers,
        config_path,
        manifest_path,
        layer_gz,
        dir: out_dir.to_path_buf(),
    })
}

fn gzip_file(src: &Path, dest: &Path) -> anyhow::Result<()> {
    let mut input = std::fs::File::open(src)?;
    let out = std::fs::File::create(dest)?;
    let mut encoder = flate2::write::GzEncoder::new(out, flate2::Compression::default());
    std::io::copy(&mut input, &mut encoder)?;
    encoder.finish()?;
    Ok(())
}

/// Sequential reader over the chunk files of a staged upload (`{:08}` names).
struct ChunkReader {
    dir: PathBuf,
    index: u64,
    total: u64,
    current: Option<std::fs::File>,
}

impl Read for ChunkReader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        loop {
            if let Some(file) = &mut self.current {
                let n = file.read(buf)?;
                if n > 0 {
                    return Ok(n);
                }
                self.current = None;
                self.index += 1;
            }
            if self.index >= self.total {
                return Ok(0);
            }
            self.current = Some(std::fs::File::open(crate::upload::chunk_file(&self.dir, self.index))?);
        }
    }
}

/// Verify a staged artifact (chunk files `0..total` in `chunks_dir`) against `digest`
/// and store it in the blob store. `compressed` = the staged bytes are gzip; the digest
/// is over the decompressed bytes and the stored blob is decompressed.
pub fn verify_store_artifact_sync(
    chunks_dir: &Path,
    total: u64,
    digest: &str,
    compressed: bool,
    blobstore: &Path,
) -> anyhow::Result<()> {
    let expected = require_sha256(digest, "artifact")?;
    let reader = ChunkReader { dir: chunks_dir.to_path_buf(), index: 0, total, current: None };
    write_verified_blob(blobstore, expected, reader, compressed)
}
